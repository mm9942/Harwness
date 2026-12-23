//! `harw project` — Projekte anlegen, Freigabe (Trust) und Projekt-Gedächtnis
//! verwalten.
//!
//! Spiegelt `<home>/trusted-projects.toml` (siehe [`harw_home::trust`]) auf
//! die Aktionen `trust`, `untrust` und `status` aus
//! [`crate::cli::ProjectAction`]; `new` und `memory` übernimmt
//! [`memory_cmd`] auf der Projekt-Registry. Der Root-Space wird wie überall in
//! `harw-cli` über [`crate::home::resolve_home`] aufgelöst (`--home` vor
//! `HARW_HOME`); das Projekt-Verzeichnis ist das gegebene `DIR` oder, ohne
//! Angabe, das aktuelle Arbeitsverzeichnis. Kanonisierung und Digest-Vergleich
//! übernimmt vollständig `harw_home::trust` — dieses Modul formatiert dafür
//! nur die Nutzerausgabe.
//!
//! # Nebenläufigkeit
//! Zustandslos; jeder Aufruf lädt/schreibt den Trust-Store einmal über
//! `harw_home::trust`. Keine eigene Synchronisation gegen konkurrente
//! `harw project`-Prozesse. Änderungen am Projekt-Gedächtnis sichert die
//! Registry selbst über Sperre und Revision.
//!
//! # Fehler
//! Alle Fehler werden als `String` mit Kontext (Pfad, Ursache) zurückgegeben
//! — konsistent mit den übrigen `harw-cli`-Subcommand-Läufern
//! (z. B. [`crate::chat::run_chat`]).
//!
//! # Examples
//! ```ignore
//! // `harw-cli` is a binary crate, so this internal module is not
//! // importable as a library path; `run` is wired from `main.rs`'s
//! // dispatch for `Command::Project`.
//! project_trust::run(home_override, action)?;
//! ```

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use harw_home::{ProjectId, ProjectRegistry, RegistryState, TrustRecord, TrustStatus, TrustStore};

use crate::cli::ProjectAction;

mod memory_cmd;
pub(crate) use memory_cmd::{
    all_session_roots, hosted_part_bases, hosted_session_roots, project_chat_open, stop_part_jobs,
    unknown_origin_entries,
};

const NOT_REVIEWABLE: &str = "Projekt nicht registriert, in Bearbeitung oder Ordner geändert. Mit harw project status prüfen.";

/// Führt `harw project <action>` aus und druckt das Ergebnis auf `stdout`.
///
/// # Arguments
/// - `home_override` (`Option<PathBuf>`): expliziter `--home`-Wert; siehe
///   [`crate::home::resolve_home`].
/// - `action` ([`ProjectAction`]): die auszuführende Aktion.
///
/// # Errors
/// `String` mit Kontext, wenn die Home-Auflösung, das Lesen/Schreiben des
/// Trust-Stores, die Digest-Berechnung oder eine Aktion am Projekt-Gedächtnis
/// scheitert, abgelehnt oder nicht bestätigt wird.
pub(crate) fn run(home_override: Option<PathBuf>, action: ProjectAction) -> Result<(), String> {
    let home = crate::home::resolve_home(home_override)?;
    let output = execute(&home, action)?;
    println!("{output}");
    Ok(())
}

/// Testbarer Kern von [`run`]: liefert die Ausgabezeile statt sie zu drucken.
///
/// # Arguments
/// - `home` (`&Path`): bereits aufgelöster Root-Space.
/// - `action` ([`ProjectAction`]): auszuführende Aktion.
///
/// # Returns
/// Die für den Nutzer bestimmte Ergebniszeile:
/// - Trust: `trusted: <root> (digest <digest>)`
/// - Untrust: `removed: <root>` bzw. `not trusted: <root>`
/// - Status: `Trusted: <root>` / `Untrusted: <root>` / `Changed: <root>`
/// - New und Memory: deutscher Text aus [`memory_cmd`]; nötige Rückfragen
///   gehen an das Terminal
///
/// # Errors
/// - Kanonisierungsfehler des Projekt-Roots (z. B. Verzeichnis existiert
///   nicht) als `String`.
/// - Jeder [`harw_home::HomeError`] aus `trust_project`/`untrust_project`/
///   `project_trust_status`, in Kontext gesetzt.
/// - Ablehnungen und Fehler aus [`memory_cmd`].
fn execute(home: &Path, action: ProjectAction) -> Result<String, String> {
    match action {
        ProjectAction::Trust { path } => {
            let root = project_root(path)?;
            let record = harw_home::trust_project(home, &root)
                .map_err(|error| format!("trust fehlgeschlagen für {}: {error}", root.display()))?;
            Ok(format!(
                "trusted: {} (digest {})",
                record.canonical_root.display(),
                record.digest
            ))
        }
        ProjectAction::Untrust { path } => {
            let root = project_root(path)?;
            let removed = harw_home::untrust_project(home, &root).map_err(|error| {
                format!("untrust fehlgeschlagen für {}: {error}", root.display())
            })?;
            let display_root = display_root(&root);
            if removed {
                Ok(format!("removed: {}", display_root.display()))
            } else {
                Ok(format!("not trusted: {}", display_root.display()))
            }
        }
        ProjectAction::Status { path } => {
            let root = project_root(path)?;
            let status = harw_home::project_trust_status(home, &root).map_err(|error| {
                format!("status fehlgeschlagen für {}: {error}", root.display())
            })?;
            let label = match status {
                TrustStatus::Trusted => "Trusted",
                TrustStatus::Untrusted => "Untrusted",
                TrustStatus::Changed => "Changed",
            };
            let display_root = display_root(&root);
            Ok(format!("{label}: {}", display_root.display()))
        }
        ProjectAction::New {
            path,
            name,
            own_memory,
            read_general,
            read_projects,
            release,
        } => memory_cmd::create(
            home,
            memory_cmd::NewProject {
                path,
                name,
                own_memory,
                read_general,
                read_projects,
                release,
            },
            &mut memory_cmd::ask_owner,
        ),
        ProjectAction::Memory { action } => {
            memory_cmd::run(home, action, &mut memory_cmd::ask_owner)
        }
    }
}

/// Löst das Ziel-Verzeichnis auf: `path` oder das aktuelle Arbeitsverzeichnis.
///
/// # Errors
/// `String`, wenn `std::env::current_dir` scheitert (z. B. Verzeichnis
/// gelöscht, keine Zugriffsrechte).
fn project_root(path: Option<PathBuf>) -> Result<PathBuf, String> {
    match path {
        Some(path) => Ok(path),
        None => std::env::current_dir()
            .map_err(|error| format!("aktuelles Arbeitsverzeichnis nicht auflösbar: {error}")),
    }
}

/// Kanonisiert `root` für die Anzeige; fällt auf den gegebenen Pfad zurück,
/// wenn er (mehr) nicht existiert — spiegelt den Schlüssel-Fallback aus
/// [`harw_home::untrust_project`].
fn display_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// One registered folder as the guided setup reviews it. No `Debug` and no
/// `Serialize`, because the folder itself is never shown.
#[derive(PartialEq, Eq)]
pub(crate) struct ProjectReview {
    pub(crate) name: String,
    pub(crate) revision: u64,
    pub(crate) root: PathBuf,
    pub(crate) uid: u32,
    pub(crate) digest: String,
    pub(crate) status: TrustStatus,
    pub(crate) prior: Option<TrustRecord>,
}

/// Reads the registered folder `id` and its trust. Writes nothing.
///
/// # Errors
/// A fixed text without a path if the project is unknown, has an unfinished
/// operation, or its folder is no longer the registered one.
pub(crate) fn review(home: &Path, id: &ProjectId) -> Result<ProjectReview, String> {
    let RegistryState::Present(registry) =
        ProjectRegistry::load(home).map_err(|_| NOT_REVIEWABLE)?
    else {
        return Err(NOT_REVIEWABLE.into());
    };
    let record = registry
        .get(id)
        .filter(|record| record.pending.is_none())
        .ok_or(NOT_REVIEWABLE)?;
    let root = record.canonical_root.clone();
    let uid = root.metadata().map_err(|_| NOT_REVIEWABLE)?.uid();
    if root.canonicalize().map_err(|_| NOT_REVIEWABLE)? != root || uid != record.owner_uid {
        return Err(NOT_REVIEWABLE.into());
    }
    let digest = harw_home::trust::project_digest(&root).map_err(|_| NOT_REVIEWABLE)?;
    let prior = TrustStore::load(home)
        .map_err(|_| NOT_REVIEWABLE)?
        .get(&root)
        .cloned();
    // Same rule as `project_trust_status`, on the digest reviewed here.
    let status = match &prior {
        None => TrustStatus::Untrusted,
        Some(prior) if prior.owner_uid == uid && prior.digest == digest => TrustStatus::Trusted,
        Some(_) => TrustStatus::Changed,
    };
    Ok(ProjectReview {
        name: record.name.clone(),
        revision: record.revision,
        root,
        uid,
        digest,
        status,
        prior,
    })
}

/// Trusts exactly the reviewed content. The stored digest is the reviewed
/// one, so a later change of the folder can never become trusted with it.
///
/// # Errors
/// A fixed text without a path if anything differs from the review or the
/// trust store cannot be written.
pub(crate) fn trust_reviewed(
    home: &Path,
    id: &ProjectId,
    reviewed: &ProjectReview,
) -> Result<(), String> {
    if review(home, id)? != *reviewed {
        return Err(NOT_REVIEWABLE.into());
    }
    let mut store = TrustStore::load(home).map_err(|_| NOT_REVIEWABLE)?;
    if store.get(&reviewed.root) != reviewed.prior.as_ref() {
        return Err(NOT_REVIEWABLE.into());
    }
    store.upsert(TrustRecord {
        canonical_root: reviewed.root.clone(),
        owner_uid: reviewed.uid,
        digest: reviewed.digest.clone(),
    });
    store
        .save()
        .map_err(|_| "Projektfreigabe konnte nicht gespeichert werden.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    fn temp_home() -> TestResult<tempfile::TempDir> {
        let home = tempfile::tempdir().map_err(ctx("create temporary HARW home"))?;
        harw_home::ensure_home(home.path()).map_err(ctx("scaffold home"))?;
        Ok(home)
    }

    fn temp_project() -> TestResult<tempfile::TempDir> {
        let project = tempfile::tempdir().map_err(ctx("create temporary project directory"))?;
        std::fs::create_dir(project.path().join(".harw")).map_err(ctx("create .harw"))?;
        Ok(project)
    }

    #[test]
    fn test_run_trust_then_status_reports_trusted() -> TestResult {
        let home = temp_home()?;
        let project = temp_project()?;

        let trust_output = execute(
            home.path(),
            ProjectAction::Trust {
                path: Some(project.path().to_path_buf()),
            },
        )
        .map_err(ctx("trust succeeds"))?;
        assert!(trust_output.starts_with("trusted: "));
        assert!(trust_output.contains("(digest blake3:"));

        let status_output = execute(
            home.path(),
            ProjectAction::Status {
                path: Some(project.path().to_path_buf()),
            },
        )
        .map_err(ctx("status succeeds"))?;
        let canonical =
            std::fs::canonicalize(project.path()).map_err(ctx("canonicalize project"))?;
        assert_eq!(status_output, format!("Trusted: {}", canonical.display()));
        Ok(())
    }

    #[test]
    fn test_run_untrust_unknown_reports_false() -> TestResult {
        let home = temp_home()?;
        let project = temp_project()?;

        let output = execute(
            home.path(),
            ProjectAction::Untrust {
                path: Some(project.path().to_path_buf()),
            },
        )
        .map_err(ctx("untrust of an unknown project still succeeds"))?;

        let canonical =
            std::fs::canonicalize(project.path()).map_err(ctx("canonicalize project"))?;
        assert_eq!(output, format!("not trusted: {}", canonical.display()));
        Ok(())
    }
}
