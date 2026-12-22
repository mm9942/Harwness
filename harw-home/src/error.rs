//! Fehler-Enum für die Root-Space-Auflösung und das Scaffolding.
//!
//! Handgeschrieben nach Projektkonvention (kein `anyhow`/`thiserror`):
//! `Display` ist die einzige menschenlesbare Quelle, `Debug` delegiert an
//! `Display`, `std::error::Error::source` verlinkt die gewrappte Ursache, und
//! `From<std::io::Error>` erlaubt `?` an Dateisystem-Grenzen.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::project_registry::{IsolationRefusal, RegistryLimit};

/// Kurzalias für Ergebnisse dieser Crate.
pub type HomeResult<T> = Result<T, HomeError>;

/// Kurzalias für Ergebnisse der Projekt-Registry und des Projektgedächtnisses.
pub type ProjectMemoryResult<T> = Result<T, ProjectMemoryError>;

/// Alle Fehler, die beim Auflösen oder Anlegen des `~/.harw`-Root-Space
/// auftreten können.
pub enum HomeError {
    /// Weder `HARW_HOME` gesetzt noch ein Home-Verzeichnis auffindbar.
    NoHomeDirectory,
    /// `HARW_HOME` verweist auf einen Pfad, der existiert, aber kein
    /// Verzeichnis ist.
    HomeNotADirectory {
        /// Der aufgelöste, nicht-Verzeichnis-Pfad.
        path: PathBuf,
    },
    /// Ein Profilname enthält unzulässige Zeichen (nur `[A-Za-z0-9_-]+`).
    InvalidProfileName {
        /// Der abgelehnte Rohname.
        name: String,
    },
    /// Ein Sichtbarkeits-Indexname enthält unzulässige Zeichen (nur
    /// `[A-Za-z0-9_-]+`); insbesondere Pfadseparatoren und `..` sind
    /// verboten (Traversal-Schutz für [`crate::paths::visibility_index_dir`]).
    InvalidVisibilityName {
        /// Der abgelehnte Rohname.
        name: String,
    },
    /// Der Trust-Store (`<home>/trusted-projects.toml`) ist unlesbar,
    /// fehlerhaft oder nicht serialisierbar (Format, Version, Duplikate,
    /// nicht-UTF-8-Pfad). Die Datei wird in diesem Fall nie stillschweigend
    /// als leer behandelt.
    TrustStore {
        /// Pfad der Trust-Store-Datei.
        path: PathBuf,
        /// Menschenlesbare Ursache.
        reason: String,
    },
    /// Ein Projekt kann nicht vertraut werden, weil sein `.harw` keine
    /// eindeutige, symlinkfreie Grundlage für den Digest bietet (Symlink,
    /// Sondertyp, Größen-/Anzahl-/Tiefengrenze).
    UntrustableProject {
        /// Betroffener Pfad (Projekt-`.harw` oder Eintrag darin).
        path: PathBuf,
        /// Menschenlesbare Ursache.
        reason: String,
    },
    /// Ein Projekt-Schlüssel (`project_key`) enthält unzulässige Zeichen (nur
    /// `[A-Za-z0-9_-]+`), z. B. beim Auflösen von
    /// [`crate::project::project_settings_dir`].
    InvalidProjectKey {
        /// Der abgelehnte Rohschlüssel.
        key: String,
    },
    /// Ein Projekt-Home (`<root>/.harw`) wurde für einen nicht unterstützten
    /// Root abgelehnt: das Dateisystem-Root (`/`) darf kein Projekt-Home
    /// bekommen ([`crate::project::ProjectHome::ensure`]). Das Home-Verzeichnis
    /// des Benutzers ist erlaubt; dort dient `~/.harw` als Projekt-Home.
    UnsupportedProjectHomeRoot {
        /// Der abgelehnte, kanonische Root.
        root: PathBuf,
    },
    /// Ein Dateisystem-Zugriff schlug fehl; `path` benennt das Ziel.
    Io {
        /// Pfad, an dem der I/O-Fehler auftrat.
        path: PathBuf,
        /// Die gewrappte Ursache.
        source: std::io::Error,
    },
}

impl fmt::Display for HomeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHomeDirectory => write!(
                f,
                "could not resolve a home directory; set HARW_HOME to an existing directory"
            ),
            Self::HomeNotADirectory { path } => {
                write!(
                    f,
                    "HARW_HOME points at a non-directory path: {}",
                    path.display()
                )
            }
            Self::InvalidProfileName { name } => write!(
                f,
                "invalid profile name {name:?}; use only ASCII letters, digits, '-' or '_'"
            ),
            Self::InvalidVisibilityName { name } => write!(
                f,
                "invalid visibility name {name:?}; use only ASCII letters, digits, '-' or '_'"
            ),
            Self::TrustStore { path, reason } => {
                write!(f, "trust store {} is invalid: {reason}", path.display())
            }
            Self::UntrustableProject { path, reason } => write!(
                f,
                "project configuration at {} cannot be trusted: {reason}",
                path.display()
            ),
            Self::InvalidProjectKey { key } => write!(
                f,
                "invalid project key {key:?}; use only ASCII letters, digits, '-' or '_'"
            ),
            Self::UnsupportedProjectHomeRoot { root } => write!(
                f,
                "refusing to create a project home at {}: this is the filesystem root",
                root.display()
            ),
            Self::Io { path, source } => {
                write!(f, "filesystem error at {}: {source}", path.display())
            }
        }
    }
}

impl fmt::Debug for HomeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl std::error::Error for HomeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl HomeError {
    /// Hängt Pfadkontext an einen rohen `std::io::Error`, damit Aufrufer per
    /// `.map_err(|e| HomeError::io(path, e))?` propagieren können.
    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// Fehler der Projekt-Registry und der Auflösung des Projektgedächtnisses.
///
/// Eigener Typ neben [`HomeError`], weil Aufrufer jenen erschöpfend
/// auswerten. Texte dürfen Ordner nennen, aber nie `ProjectId`, `PartId`,
/// Principal oder Request-ID.
pub enum ProjectMemoryError {
    /// Fehler der Pfadauflösung, des Trust-Stores oder des Dateisystems.
    Home(HomeError),
    /// Die Registry ist unlesbar, unsicher oder widersprüchlich.
    RegistryDamaged {
        /// Pfad der Registry.
        path: PathBuf,
        /// Ursache ohne Dateiinhalt.
        reason: String,
    },
    /// Ein anderer Prozess hält die Registry-Sperre zu lange.
    RegistryBusy,
    /// Eine Kennung hat nicht die vorgeschriebene Form.
    InvalidId {
        /// Art der Kennung, nie ihr Wert.
        kind: &'static str,
    },
    /// Der Projektname ist leer, zu lang oder enthält Steuerzeichen.
    InvalidName,
    /// Die Identität der UIA ist ungültig.
    InvalidPrincipal,
    /// Die Schalter widersprechen sich.
    InvalidPolicy,
    /// Kein Projekt mit dieser Kennung.
    UnknownProject,
    /// Das Projekt wurde inzwischen geändert.
    RevisionConflict {
        /// Vom Aufrufer erwartete Revision.
        expected: u64,
        /// Gespeicherte Revision.
        actual: u64,
    },
    /// Dieselbe Anfrage kam mit anderen Werten.
    RequestConflict,
    /// Ein früherer Vorgang ist noch nicht abgeschlossen.
    OperationPending,
    /// Der genannte Vorgang ist nicht der offene.
    OperationMismatch,
    /// Das Projekt hat kein eigenes Gedächtnis.
    NotIsolated,
    /// Der Teil wird gelöscht, ist gelöscht oder bereits aktiv.
    PartNotActive,
    /// Der zur Bestätigung eingegebene Name stimmt nicht.
    NameMismatch,
    /// Quelle unbekannt, nicht freigegeben, fremd, alte Freigabe oder das
    /// eigene Projekt. Bewusst ununterscheidbar.
    SourceUnavailable,
    /// Eine Obergrenze ist erreicht.
    LimitReached {
        /// Welche Grenze.
        limit: RegistryLimit,
        /// Ihr Wert.
        max: usize,
    },
    /// Der Ordner ist kein neues Projekt oder nicht prüfbar.
    IsolationRefused(IsolationRefusal),
    /// Der Ordner ist für diesen Zweck unzulässig.
    FolderRefused {
        /// Betroffener Ordner.
        path: PathBuf,
        /// Feste Begründung.
        reason: &'static str,
    },
    /// Projekt-Settings widersprechen dem Schutz-Eintrag.
    SettingsConflict {
        /// Betroffene Datei oder betroffenes Verzeichnis.
        path: PathBuf,
    },
    /// Ordner, Bindung oder Rechte haben sich seit der Prüfung geändert.
    ContextChanged,
}

impl fmt::Display for ProjectMemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Home(error) => write!(f, "{error}"),
            Self::RegistryDamaged { path, reason } => {
                write!(
                    f,
                    "project registry {} is damaged: {reason}",
                    path.display()
                )
            }
            Self::RegistryBusy => {
                f.write_str("the project registry is in use by another process; try again")
            }
            Self::InvalidId { kind } => write!(f, "invalid {kind} ID"),
            Self::InvalidName => {
                f.write_str("a project name needs 1 to 256 bytes without control characters")
            }
            Self::InvalidPrincipal => f.write_str("the assistant identity is invalid"),
            Self::InvalidPolicy => f.write_str(
                "entries of unknown origin can only be included when general memory may be read",
            ),
            Self::UnknownProject => f.write_str("unknown project"),
            Self::RevisionConflict { expected, actual } => write!(
                f,
                "the project was changed in the meantime (expected revision {expected}, found {actual})"
            ),
            Self::RequestConflict => f.write_str("this request was already used with other values"),
            Self::OperationPending => {
                f.write_str("an earlier operation on this project is not finished")
            }
            Self::OperationMismatch => {
                f.write_str("this operation is not the open operation of the project")
            }
            Self::NotIsolated => f.write_str("this project has no isolated memory"),
            Self::PartNotActive => {
                f.write_str("the isolated memory is not in the state this change needs")
            }
            Self::NameMismatch => f.write_str("the entered name is not the name of the project"),
            Self::SourceUnavailable => f.write_str("this source is unavailable"),
            Self::LimitReached { limit, max } => {
                write!(f, "limit reached: at most {max} {limit}")
            }
            Self::IsolationRefused(refusal) => {
                write!(
                    f,
                    "isolated memory is not possible for this folder: {refusal}"
                )
            }
            Self::FolderRefused { path, reason } => {
                write!(f, "{} cannot be used: {reason}", path.display())
            }
            Self::SettingsConflict { path } => write!(
                f,
                "project settings at {} conflict with the isolation of this project",
                path.display()
            ),
            Self::ContextChanged => {
                f.write_str("the project folder or its memory settings changed; try again")
            }
        }
    }
}

impl fmt::Debug for ProjectMemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl std::error::Error for ProjectMemoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Home(error) => Some(error),
            _ => None,
        }
    }
}

impl From<HomeError> for ProjectMemoryError {
    fn from(error: HomeError) -> Self {
        Self::Home(error)
    }
}

impl ProjectMemoryError {
    /// Dateisystemfehler mit Pfadkontext, analog zu [`HomeError::io`].
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Home(HomeError::io(path, source))
    }

    /// Bildet den Fehler für Schnittstellen ab, die [`HomeError`] liefern.
    #[must_use]
    pub fn into_home_error(self, path: &Path) -> HomeError {
        match self {
            Self::Home(error) => error,
            other => HomeError::io(path, std::io::Error::other(other.to_string())),
        }
    }
}
