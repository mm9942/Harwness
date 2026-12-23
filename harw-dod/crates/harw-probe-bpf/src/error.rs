//! Fehlertyp der eBPF-Sonde `harw-probe-bpf`.
//!
//! # Verantwortungsbereich
//! [`ProbeError`] ist der eine Fehlertyp dieses Binaries. Er deckt sieben
//! Quellen ab:
//!
//! 1. das aktive DoD-Profil und seinen cgroup-Scope ([`crate::profile`]:
//!    ungültige oder nicht vertrauenswürdige Konfiguration, kein auflösbarer
//!    cgroup-Wurzelpfad, ungültiges `--cgroup-root`) — immer ein harter
//!    Startabbruch vor jedem Lade- oder Anheftschritt;
//! 2. die Integritätsprüfung der eBPF-Objekte gegen das SHA-256-Manifest
//!    des BPF-Builds ([`crate::bpf_manifest`],
//!    [`ProbeError::BpfObjectIntegrity`]) — ebenfalls immer ein harter
//!    Startabbruch vor Landlock und vor jedem Lade- oder Anheftschritt;
//! 3. die Landlock-Durchsetzung ([`crate::landlock`]);
//! 4. das Laden der eBPF-Objekte — den transaktionalen Produktionspfad
//!    `RealBpfLoader::load_contracts` ([`crate::real_loader::load_sensor`])
//!    ebenso wie einen gescheiterten `load()`-Aufruf auf einem echten oder
//!    Fixture-`harw_dod_bpf::BpfLoader` ([`crate::sensors`]);
//! 5. den Sendeweg zum Sentinel ([`crate::sink`]);
//! 6. Sensorfehler aus der Sammelschleife ([`crate::collect`], über
//!    `harw_dod_cap::SensorError`);
//! 7. den `completions`-Unterbefehl (über
//!    `harw_completions::CompletionError`).
//!
//! Ein fehlendes oder ungültiges eBPF-Objekt meldet die Objektauflösung
//! ([`crate::sensors::resolve_procmon_objects`],
//! [`crate::sensors::resolve_flow_objects`]) zunächst als
//! [`crate::sensors::ObjectUnavailable`]. Für einen gewählten Sensor wird
//! daraus produktiv [`ProbeError::BpfObjectIntegrity`] mit
//! [`crate::bpf_manifest::IntegrityFailure::ObjectUnresolved`]: ein Objekt
//! ohne prüfbare Bytes darf die Manifestprüfung nicht umgehen (Owner-Review
//! zu PR #168). Nur im Entwicklungsmodus `--dev-allow-missing-bpf` (nur
//! zusammen mit `--bpf-manifest`) wird der Sensor stattdessen als
//! [`crate::sensors::UnavailableSensor`] degradiert (`SensorDegraded` an den
//! Sentinel); die Manifestprüfung der aufgelösten Objekte gilt auch dort.
//! Ein Objekt, das vorhanden und gültig
//! ist, aber nicht zum Manifest passt, ist ebenfalls
//! [`ProbeError::BpfObjectIntegrity`]: ein Manipulationsverdacht, kein
//! Betriebsfall. Auch ein
//! [`ProbeError::BpfLoad`] ist deshalb nicht automatisch ein Startabbruch —
//! ob ein Ladefehler den Sensor nur degradiert oder den Prozess beendet,
//! entscheidet der Aufrufer in `main` anhand der inneren
//! `harw_dod_bpf::BpfError`-Variante.
//!
//! Kommandozeilenfehler gehören ebenfalls **nicht** hierher — `clap::Error`
//! behandelt `main` direkt, ohne Umweg über diesen Typ (Muster:
//! `harw-sentinel/src/main.rs`, `harw-probe-fs/src/main.rs`).
//!
//! # Warum kein `harw-macros`
//! `harw-probe-fs` (dasselbe Knotenmuster, dieselbe Aufgabenform) hat sich
//! bewusst gegen `harw-macros` entschieden, weil dessen ursprüngliche
//! Abhängigkeitsliste die Crate nicht enthielt und ein Knoten dieser
//! Aufgabenform keine zusätzliche Abhängigkeit einführen soll, die nicht
//! durch eine während des Knotens nachgewiesene Notwendigkeit gedeckt ist.
//! Dieselbe Abwägung gilt hier: `Display`, `Debug` (delegiert an `Display`)
//! und `std::error::Error` sind deshalb von Hand geschrieben statt über
//! `#[derive(harw_macros::HarwError)]` erzeugt — inhaltlich dieselbe Form wie
//! `harw_dod_cap::SensorError`, `harw_dod_bpf::BpfError` und
//! `harw-probe-fs::error::ProbeError`, nur ohne das Makro. Kein `anyhow`,
//! kein `thiserror`.
//!
//! Die Form bleibt trotzdem an der Makro-Konvention dieses Workspace
//! ausgerichtet: `#[from]`-artige Konvertierung gibt es nur für
//! Ein-Feld-Tupel-Varianten ([`ProbeError::BpfLoad`],
//! [`ProbeError::EventEncodeFailed`], [`ProbeError::Sensor`],
//! [`ProbeError::Completions`]), nie für ein
//! benanntes Feld — auf einem benannten Feld wäre ein `#[from]` des Makros
//! ohnehin inert (kompiliert, erzeugt aber still kein `From`). Diese Datei
//! schreibt die `From`-Impls für genau diese vier Varianten von Hand nach.
//!
//! # Inhaltsfreiheit
//! [`ProbeError::BpfLoad`] und [`ProbeError::Sensor`] sind inhaltsfrei
//! (delegieren an `harw_dod_bpf::BpfError` bzw. `harw_dod_cap::SensorError`,
//! die es selbst sind). Ein gescheiterter Lade- oder Anheftschritt nennt
//! dabei Programm (`exec`, `exit`, `tcp v4`, `tcp v6`), Schritt und
//! Systemfehlernummer, aber weder Pfad noch Verifier-Ausgabe. Die übrigen Varianten tragen genau so viel Kontext
//! wie `harw-probe-fs::error::ProbeError::SentinelConnectFailed` (den vom
//! Betreiber selbst konfigurierten Socket-Pfad) — kein Dateiinhalt, kein vom
//! Host gelesenes Geheimnis, kein Rohereignisbyte.
//! [`ProbeError::BpfObjectIntegrity`] trägt nur den Objektnamen und einen
//! festen Grund — weder Manifest- noch Objektpfad, keinen Digest; `main`
//! protokolliert die Meldung auf `error`.
//! [`ProbeError::Completions`] trägt höchstens Pfade der Shell-
//! Konfiguration des aufrufenden Nutzers (Completion-Datei, rc-Datei).
//! [`ProbeError::Config`] reicht die Meldung von `harw_dod_config::ConfigError`
//! durch; bei einem TOML-Parsefehler kann sie die betroffene Zeile der
//! Konfigurationsdatei zitieren — der eigenen, root-eigenen
//! Betreiberkonfiguration (Profilnamen, cgroup-Pfade, CIDRs; kein
//! Hostgeheimnis), genau so, wie `harw-sentinel` sie beim Start protokolliert.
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
pub enum ProbeError {
    /// The DoD configuration could not be loaded, is not trusted, or selects
    /// no (or an unknown) active profile. Always a hard start failure: this
    /// probe never falls back to built-in defaults or to the host scope.
    ///
    /// # Arguments
    /// - `source`: the configuration path that was read (`--config` or
    ///   `harw_dod_config::SYSTEM_CONFIG_PATH`), as configured by the
    ///   operator.
    /// - `error` (`harw_dod_config::ConfigError`): the underlying cause,
    ///   linked through `std::error::Error::source()`.
    Config {
        /// The configuration path that was read.
        source: String,
        /// The loader or resolver error.
        error: harw_dod_config::ConfigError,
    },

    /// A cgroup-scoped profile is active, but none of its configured roots
    /// resolved below `--cgroup-root`. The probe refuses to attach instead of
    /// widening the scope to the host.
    CgroupScopeUnresolved {
        /// The cgroup2 mount the roots were resolved against.
        cgroup_root: String,
        /// Number of configured roots, none of which resolved.
        configured: usize,
    },

    /// `--cgroup-root` is not usable for a cgroup-scoped profile: it must be
    /// absolute, must not be `/` and must not contain `..` (it becomes a
    /// Landlock root, see `crate::landlock`).
    CgroupRootInvalid {
        /// The rejected `--cgroup-root`, as configured by the operator.
        path: String,
    },

    /// The resolved cgroup ids do not form a valid BPF scope (e.g. more
    /// roots than `harw_dod_bpf::MAX_SCOPE_CGROUP_IDS`).
    ///
    /// # Arguments
    /// - `source` (`harw_dod_bpf::BpfError`): the content-free rejection,
    ///   linked through `std::error::Error::source()`.
    CgroupScopeRejected(harw_dod_bpf::BpfError),

    /// Ein eBPF-Objekt oder das SHA-256-Manifest des BPF-Builds hat die
    /// Integritätsprüfung vor dem Laden nicht bestanden
    /// ([`crate::bpf_manifest::verify_resolved_objects`],
    /// [`crate::bpf_manifest::ensure_objects_resolved`]): kein Manifest
    /// konfiguriert, Manifest nicht vertrauenswürdig, unlesbar oder
    /// ungültig, kein Eintrag für das Objekt, ein abweichender Digest oder
    /// (außerhalb von `--dev-allow-missing-bpf`) ein gewähltes Objekt, das
    /// sich nicht auflösen ließ.
    ///
    /// Immer ein harter Startabbruch vor Landlock und vor jedem Lade- oder
    /// Anheftschritt; `main::run` meldet vorher jeden gewählten Sensor einmal
    /// als `SensorDegraded`.
    ///
    /// # Arguments
    /// - `object`: das betroffene Objekt; `None`, wenn das Manifest selbst
    ///   scheitert.
    /// - `failure` ([`crate::bpf_manifest::IntegrityFailure`]): der
    ///   inhaltsfreie Grund.
    BpfObjectIntegrity {
        /// Das betroffene Objekt, `None` für einen Manifestfehler.
        object: Option<crate::sensors::BpfObjectKind>,
        /// Der Grund, ohne Pfad und ohne Digest.
        failure: crate::bpf_manifest::IntegrityFailure,
    },

    /// Landlock hat den Dateisystem-Ausschnitt dieser Sonde nicht vollständig
    /// durchgesetzt (jeder Ausgang außer `RulesetStatus::FullyEnforced`).
    ///
    /// Für dieses Binary immer ein harter Startfehler — siehe
    /// [`crate::landlock`]-Moduldoku, Abschnitt „Die Landlock-Asymmetrie".
    LandlockUnavailable,

    /// Das Laden eines eBPF-Objekts ist gescheitert — über
    /// `RealBpfLoader::load_contracts` ([`crate::real_loader::load_sensor`];
    /// bereits angeheftete Objekte desselben Aufrufs sind dann wieder
    /// entfernt) oder über `harw_dod_bpf::BpfLoader::load`
    /// ([`crate::sensors`]).
    ///
    /// # Arguments
    /// - `source` (`harw_dod_bpf::BpfError`): der zugrunde liegende,
    ///   inhaltsfreie Ladefehler (z. B. `AttachCapabilitiesUnavailable`/
    ///   `CapabilityUnavailable` auf einem Host ohne die nötigen Fähigkeiten,
    ///   `InvalidProgramContract` für einen nicht vertragsgemäßen Objektsatz,
    ///   `Io` für Lesefehler, `ProgramStepFailed` mit Programm, Schritt und
    ///   Systemfehlernummer für einen gescheiterten Lade-, Anheft- oder
    ///   Ringpuffer-Schritt). Über `std::error::Error::source()` verlinkt.
    BpfLoad(harw_dod_bpf::BpfError),

    /// Der Verbindungsaufbau zum Sentinel-Socket ist gescheitert.
    ///
    /// # Arguments
    /// - `path`: der konfigurierte Socket-Pfad, so wie der Betreiber ihn
    ///   über `--sentinel-socket` angegeben hat (kein Hostgeheimnis).
    SentinelConnectFailed {
        /// Der Pfad, unter dem der Verbindungsaufbau fehlschlug.
        path: String,
    },

    /// Das Senden eines Ereignisses an den Sentinel ist gescheitert.
    SentinelSendFailed,

    /// Ein geformtes Ereignis ließ sich nicht als JSON kodieren.
    ///
    /// # Arguments
    /// - `source` (`serde_json::Error`): die zugrunde liegende Serde-Ursache.
    ///   Über `std::error::Error::source()` verlinkt.
    EventEncodeFailed(serde_json::Error),

    /// Ein Sensorfehler aus der Sammelschleife.
    ///
    /// # Arguments
    /// - `source` (`harw_dod_cap::SensorError`): der zugrunde liegende,
    ///   inhaltsfreie Sensorfehler — entsteht bei `Sensor::poll` im
    ///   generischen Zweig der Sammelschleife (`crate::collect::run_once`). Über
    ///   `std::error::Error::source()` verlinkt.
    Sensor(harw_dod_cap::SensorError),

    /// Der `completions`-Unterbefehl ist gescheitert (Skriptausgabe,
    /// Installation oder Deinstallation).
    ///
    /// # Arguments
    /// - `source` (`harw_completions::CompletionError`): die zugrunde
    ///   liegende Ursache. Über `std::error::Error::source()` verlinkt.
    Completions(harw_completions::CompletionError),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config { source, error } => write!(
                f,
                "refusing to start: DoD configuration '{source}' is untrusted, invalid or selects no active profile: {error}"
            ),
            Self::CgroupScopeUnresolved {
                cgroup_root,
                configured,
            } => write!(
                f,
                "refusing to attach: none of the {configured} configured cgroup roots of the active DoD profile exists below '{cgroup_root}' (the scope is never widened to the host)"
            ),
            Self::CgroupRootInvalid { path } => write!(
                f,
                "refusing to start: --cgroup-root '{path}' must be an absolute directory other than '/' without '..' components"
            ),
            Self::CgroupScopeRejected(source) => {
                write!(
                    f,
                    "refusing to attach: the resolved cgroup scope is invalid: {source}"
                )
            }
            Self::BpfObjectIntegrity {
                object: Some(object),
                failure,
            } => write!(f, "refusing to load bpf object {object}: {failure}"),
            Self::BpfObjectIntegrity {
                object: None,
                failure,
            } => write!(f, "refusing to load bpf objects: {failure}"),
            Self::LandlockUnavailable => write!(
                f,
                "Landlock did not fully enforce the configured filesystem scope; refusing to start"
            ),
            Self::BpfLoad(source) => write!(f, "failed to load a bpf program: {source}"),
            Self::SentinelConnectFailed { path } => {
                write!(f, "failed to connect to sentinel socket at '{path}'")
            }
            Self::SentinelSendFailed => write!(f, "failed to send an event to the sentinel"),
            Self::EventEncodeFailed(source) => {
                write!(f, "failed to encode a security event as JSON: {source}")
            }
            Self::Sensor(source) => write!(f, "sensor error: {source}"),
            Self::Completions(source) => write!(f, "shell completions failed: {source}"),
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
            Self::Config { error, .. } => Some(error),
            Self::CgroupScopeRejected(source) => Some(source),
            Self::BpfLoad(source) => Some(source),
            Self::EventEncodeFailed(source) => Some(source),
            Self::Sensor(source) => Some(source),
            Self::Completions(source) => Some(source),
            _ => None,
        }
    }
}

impl From<harw_dod_bpf::BpfError> for ProbeError {
    fn from(err: harw_dod_bpf::BpfError) -> Self {
        Self::BpfLoad(err)
    }
}

impl From<harw_dod_cap::SensorError> for ProbeError {
    fn from(err: harw_dod_cap::SensorError) -> Self {
        Self::Sensor(err)
    }
}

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
mod tests {
    use super::ProbeError;
    use crate::test_support::{TestError, TestResult};

    #[test]
    fn test_landlock_unavailable_display_is_exact() {
        assert_eq!(
            ProbeError::LandlockUnavailable.to_string(),
            "Landlock did not fully enforce the configured filesystem scope; refusing to start"
        );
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
    fn test_from_bpf_error_wraps_into_bpf_load_variant() {
        let mapped: ProbeError = harw_dod_bpf::BpfError::CapabilityUnavailable.into();
        assert!(matches!(
            mapped,
            ProbeError::BpfLoad(harw_dod_bpf::BpfError::CapabilityUnavailable)
        ));
    }

    #[test]
    fn test_bpf_load_error_source_links_to_underlying_bpf_error() {
        let err = ProbeError::BpfLoad(harw_dod_bpf::BpfError::MalformedEvent);
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn test_bpf_load_names_the_failing_program_step_and_error_number() {
        let err = ProbeError::BpfLoad(harw_dod_bpf::BpfError::ProgramStepFailed(
            harw_dod_bpf::BpfStepFailure {
                program: harw_dod_bpf::BpfProgramLabel::Exec,
                step: harw_dod_bpf::BpfLoadStep::Attach,
                errno: Some(13),
            },
        ));
        assert_eq!(
            err.to_string(),
            "failed to load a bpf program: bpf program exec failed at step attach: system error number 13"
        );
        assert!(!err.to_string().contains('/'));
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
    fn test_sensor_error_source_links_to_underlying_sensor_error() {
        let err = ProbeError::Sensor(harw_dod_cap::SensorError::OutsideScope);
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn test_from_serde_json_error_wraps_into_event_encode_failed() -> TestResult {
        let Err(json_err) = serde_json::from_str::<serde_json::Value>("{not valid json") else {
            return Err(TestError::Unexpected(
                "deliberately malformed JSON must fail to parse".to_owned(),
            ));
        };
        let mapped: ProbeError = json_err.into();
        assert!(matches!(mapped, ProbeError::EventEncodeFailed(_)));
        assert!(std::error::Error::source(&mapped).is_some());
        Ok(())
    }

    #[test]
    fn test_config_error_names_the_source_and_links_the_cause() {
        let err = ProbeError::Config {
            source: "/etc/harw-dod/config.toml".to_owned(),
            error: harw_dod_config::ConfigError::MissingActiveProfile,
        };
        let text = err.to_string();
        assert!(
            text.starts_with("refusing to start: DoD configuration '/etc/harw-dod/config.toml'")
        );
        assert!(text.contains("no active_profile"));
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn test_cgroup_scope_errors_say_the_scope_is_not_widened() {
        let unresolved = ProbeError::CgroupScopeUnresolved {
            cgroup_root: "/sys/fs/cgroup".to_owned(),
            configured: 2,
        };
        assert!(unresolved.to_string().contains("never widened to the host"));
        assert!(std::error::Error::source(&unresolved).is_none());
        let rejected =
            ProbeError::CgroupScopeRejected(harw_dod_bpf::BpfError::InvalidProgramContract);
        assert!(std::error::Error::source(&rejected).is_some());
        let root = ProbeError::CgroupRootInvalid {
            path: "/".to_owned(),
        };
        assert!(root.to_string().contains("--cgroup-root '/'"));
    }

    #[test]
    fn test_landlock_unavailable_and_sentinel_send_failed_have_no_source() {
        assert!(std::error::Error::source(&ProbeError::LandlockUnavailable).is_none());
        assert!(std::error::Error::source(&ProbeError::SentinelSendFailed).is_none());
    }

    #[test]
    fn test_bpf_object_integrity_names_the_object_but_no_path_or_digest() {
        let err = ProbeError::BpfObjectIntegrity {
            object: Some(crate::sensors::BpfObjectKind::Exec),
            failure: crate::bpf_manifest::IntegrityFailure::DigestMismatch,
        };
        assert_eq!(
            err.to_string(),
            "refusing to load bpf object exec.bpf.o: the sha256 digest of the object does not match the manifest"
        );
        assert!(!err.to_string().contains('/'));
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn test_unresolved_selected_object_names_object_and_reason_but_no_path() {
        let err = ProbeError::BpfObjectIntegrity {
            object: Some(crate::sensors::BpfObjectKind::Exit),
            failure: crate::bpf_manifest::IntegrityFailure::ObjectUnresolved(
                crate::sensors::ObjectUnavailableReason::NotElf,
            ),
        };
        assert_eq!(
            err.to_string(),
            "refusing to load bpf object exit.bpf.o: the selected object could not be resolved: file is not an ELF object"
        );
        assert!(!err.to_string().contains('/'));
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn test_bpf_manifest_failure_without_object_is_path_free() {
        let err = ProbeError::BpfObjectIntegrity {
            object: None,
            failure: crate::bpf_manifest::IntegrityFailure::ManifestUntrusted,
        };
        let text = err.to_string();
        assert!(text.starts_with("refusing to load bpf objects: "));
        assert!(text.contains("not owned by root"));
        assert!(!text.contains('/'));
        assert!(std::error::Error::source(&err).is_none());
    }
}
