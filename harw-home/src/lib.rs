//! Root-Space-Auflösung und Scaffolding für den `harw`-Harness.
//!
//! Dieses Crate besitzt die Antwort auf die Frage „wo lebt `harw`?" und legt
//! den Root-Space `~/.harw` bei Bedarf an. Es spiegelt bewusst das
//! codex/hermes/openclaw-Muster:
//!
//! - **Pfadauflösung** ([`paths`]): Env-Override `HARW_HOME` (Default
//!   `~/.harw`), aktives Profil über `HARW_PROFILE`/`active_profile`, **kein
//!   eager `mkdir`** bei reiner Auflösung.
//! - **Scaffolding** ([`scaffold`]): idempotentes Anlegen von Verzeichnissen
//!   und Default-Dateien; existierende Dateien werden nie überschrieben.
//!   Secrets ausschließlich in `auth.toml` (chmod 600).
//! - **Startausstattung** ([`bundle`]): die mit dem Binary ausgelieferte
//!   Agenten-Delegationshierarchie und ihre Skills, die das Scaffolding nach
//!   `~/.harw/agents` bzw. `~/.harw/skills` schreibt.
//! - **Bundle-Updates** ([`bundle_manifest`], Runde 7, Teil T6): Manifest
//!   `~/.harw/.bundle-manifest.toml` mit dem SHA-256 je installierter
//!   Bundle-Datei; unveränderte Dateien werden aktualisiert, geänderte
//!   bekommen die neue Fassung als `<datei>.harw-neu` daneben.
//! - **Layer-Zusammenstellung** ([`paths::config_layers`],
//!   [`paths::config_layers_report`]): baut die aufsteigende Präzedenzkette
//!   für `harw_config::discover_config`. Ein repo-lokales `./.harw` ist nur
//!   dann Layer, wenn das Projekt freigegeben ist.
//! - **Projekt-Trust** ([`trust`]): `trusted-projects.toml` mit kanonischem
//!   Root, Eigentümer-UID und BLAKE3-Digest der sicherheitsrelevanten
//!   `.harw`-Dateien.
//! - **Projekt-Registry** ([`project_registry`]): `project-registry.v1` mit
//!   stabiler Projektkennung, Isolation und Leserechten je UIA sowie den
//!   wiederaufnehmbaren Schritten für Anlegen, Verschieben und Löschen.
//! - **Projektgedächtnis** ([`project_memory`]): löst Sitzung, Ordner und
//!   Registry zu genau einem Schreibziel und den erlaubten Lesequellen auf.
//!   Ohne Registry bleibt jedes Projekt gewöhnlich.
//!
//! # Verantwortungsabgrenzung
//! Dieses Crate löst **keine** Secrets auf und lädt **keine** Config — es
//! liefert nur Pfade und schreibt Default-Templates. Das Laden/Validieren
//! bleibt bei `harw-config`, die Secret-Auflösung beim Aufrufer.
//!
//! # Concurrency
//! Alle Funktionen sind zustandslos und `Send + Sync`; sie synchronisieren
//! nicht gegen konkurrente Scaffolds. Ein `harw`-Prozess pro Root-Space ist
//! die erwartete Nutzung. Nur Änderungen an der Projekt-Registry laufen unter
//! einer Dateisperre.
//!
//! # Errors
//! Alle fallierbaren Operationen liefern [`HomeError`], die der
//! Projekt-Registry und des Projektgedächtnisses [`ProjectMemoryError`].
//!
//! # Examples
//! ```rust,no_run
//! let home = harw_home::home_dir()?;
//! let report = harw_home::ensure_home(&home)?;
//! let layers = harw_home::config_layers(&home)?;
//! # Ok::<(), harw_home::HomeError>(())
//! ```

#![forbid(unsafe_code)]

pub mod bundle;
pub mod bundle_manifest;
pub mod error;
pub mod import;
pub mod paths;
pub mod project;
pub mod project_memory;
pub mod project_registry;
pub mod scaffold;
pub mod trust;

#[cfg(test)]
mod test_support;

pub use bundle::{BundledFile, bundled_files};
pub use error::{HomeError, HomeResult, ProjectMemoryError, ProjectMemoryResult};
pub use paths::{
    LayerReport, active_profile_name, active_profile_path, auth_path, config_layers,
    config_layers_report, config_layers_report_at, home_dir, knowledge_dir, logs_dir, matrix_dir,
    profile_dir, project_dir_name, project_parts_dir, project_registry_path, set_home_override,
    set_named_home,
};
pub use project::{
    ProjectHome, ProjectKind, ProjectRoot, discover_project, project_key, project_settings_dir,
};
pub use project_memory::{
    EntryOrigin, LockReason, MemoryRequest, PartLayout, ProjectMemoryContext, ProjectMemoryState,
    ReadGrant, ReleasedSource, SessionBinding, UnavailableReason, resolve_project_memory,
    trusted_ordinary_roots,
};
pub use project_registry::{
    OperationId, PartId, ProjectId, ProjectRecord, ProjectRegistry, RegistryState, UiaPolicy,
    UiaPrincipal,
};
pub use scaffold::{Scaffolded, ensure_home};
pub use trust::{
    TrustRecord, TrustStatus, TrustStore, project_trust_status, trust_project, untrust_project,
};

/// Immutable filesystem scope selected at the runtime boundary.
#[derive(Debug, Clone)]
pub struct ResolvedHomeContext {
    pub home: std::path::PathBuf,
    pub profile_name: String,
    pub profile_dir: std::path::PathBuf,
    /// Startup input for repository config/trust discovery, independent of custom project markers.
    pub config_discovery_cwd: std::path::PathBuf,
    pub project: ProjectRoot,
    pub project_home: ProjectHome,
    pub project_settings_path: std::path::PathBuf,
    /// Where project memory is written and what may be read. Consumers use this
    /// instead of deriving memory paths from the project folder.
    pub memory: ProjectMemoryContext,
}

impl ResolvedHomeContext {
    /// Bind paths once; consumers must not resolve process environment again.
    ///
    /// Resolves the project memory of the profile itself for a new session in
    /// `project.root`. A caller with an active UIA, an existing session or a
    /// working directory below the project resolves it with
    /// [`resolve_project_memory`] and uses [`Self::new_bound`].
    ///
    /// # Errors
    /// As [`Self::new_bound`].
    pub fn new(
        home: &std::path::Path,
        profile_name: String,
        project: ProjectRoot,
    ) -> HomeResult<Self> {
        let home = std::path::absolute(home).map_err(|error| HomeError::io(home, error))?;
        let part_base = profile_dir(&home, &profile_name)?;
        let memory = UiaPrincipal::profile_root(profile_name.as_str())
            .and_then(|principal| {
                resolve_project_memory(&MemoryRequest {
                    part_base,
                    home: home.clone(),
                    principal,
                    cwd: project.root.clone(),
                    project: project.clone(),
                    session: SessionBinding::New,
                })
            })
            .map_err(|error| error.into_home_error(&project.root))?;
        Self::new_bound(&home, profile_name, project, memory)
    }

    /// Bind paths with an already resolved project memory.
    ///
    /// For an isolated project the project home is its part, outside the
    /// project folder. With a damaged registry an unmarked folder keeps its
    /// project home, but `memory` names no write root.
    ///
    /// # Errors
    /// [`HomeError::Io`] naming the folder and the reason if `memory` does not
    /// allow a turn or was resolved for another project; otherwise an invalid
    /// profile name or path.
    pub fn new_bound(
        home: &std::path::Path,
        profile_name: String,
        project: ProjectRoot,
        memory: ProjectMemoryContext,
    ) -> HomeResult<Self> {
        let home = std::path::absolute(home).map_err(|error| HomeError::io(home, error))?;
        let profile_dir = profile_dir(&home, &profile_name)?;
        if !memory.allows_turn() {
            return Err(memory.refusal().into_home_error(memory.project_root()));
        }
        if !memory.is_for(&project) {
            return Err(ProjectMemoryError::ContextChanged.into_home_error(&project.root));
        }
        let project_settings_path =
            project_settings_dir(&home, &profile_name, &project_key(&project.root))?
                .join("settings.toml");
        let project_home = memory.project_home();
        Ok(Self {
            home,
            profile_name,
            profile_dir,
            config_discovery_cwd: project.root.clone(),
            project,
            project_home,
            project_settings_path,
            memory,
        })
    }

    /// Bind the actual startup repository-discovery input without changing project scope.
    pub fn with_config_discovery_cwd(mut self, cwd: &std::path::Path) -> HomeResult<Self> {
        self.config_discovery_cwd =
            std::path::absolute(cwd).map_err(|error| HomeError::io(cwd, error))?;
        Ok(self)
    }
}

#[cfg(test)]
mod resolved_context_tests {
    use super::*;
    use crate::test_support::TestResult;

    #[test]
    fn repository_discovery_cwd_is_bound_independently_of_custom_project_root() -> TestResult {
        let dir = tempfile::tempdir()?;
        let group = dir.path().join("group");
        let nested_repository = group.join("repo");
        std::fs::create_dir_all(&nested_repository)?;
        let project = ProjectRoot {
            root: group.clone(),
            trust_key: group.clone(),
            kind: ProjectKind::Marker("CUSTOM_ROOT".to_owned()),
        };
        let default = ResolvedHomeContext::new(dir.path(), "selected".to_owned(), project)?;
        assert_eq!(default.config_discovery_cwd, group);
        let bound = default
            .clone()
            .with_config_discovery_cwd(&nested_repository)?;
        assert_eq!(bound.config_discovery_cwd, nested_repository);
        assert_eq!(bound.project.root, default.project.root);
        assert_eq!(bound.profile_dir, default.profile_dir);
        assert_eq!(bound.project_settings_path, default.project_settings_path);
        Ok(())
    }

    #[test]
    fn without_a_registry_the_context_is_ordinary_even_for_a_missing_folder() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        for root in [dir.path().join("does/not/exist"), home.clone()] {
            let project = ProjectRoot {
                root: root.clone(),
                trust_key: root.clone(),
                kind: ProjectKind::Directory,
            };
            let context = ResolvedHomeContext::new(&home, "selected".to_owned(), project.clone())?;

            assert_eq!(context.home, home);
            assert_eq!(context.profile_dir, home.join("profiles/selected"));
            assert_eq!(context.project, project);
            assert_eq!(context.project_home, ProjectHome::at(&project));
            assert_eq!(
                context.project_settings_path,
                project_settings_dir(&home, "selected", &project_key(&root))?.join("settings.toml")
            );
            assert_eq!(context.memory.state(), ProjectMemoryState::Ordinary);
            assert_eq!(
                context.memory.write_root(),
                Some(context.project_home.dir.as_path())
            );
            assert_eq!(context.memory.project(), None);
            assert!(!home.exists(), "resolving creates nothing");
        }
        Ok(())
    }

    #[test]
    fn an_invalid_profile_name_keeps_its_own_error() -> TestResult {
        let dir = tempfile::tempdir()?;
        let project = ProjectRoot {
            root: dir.path().to_path_buf(),
            trust_key: dir.path().to_path_buf(),
            kind: ProjectKind::Directory,
        };
        let result = ResolvedHomeContext::new(dir.path(), "../escape".to_owned(), project);
        assert!(matches!(result, Err(HomeError::InvalidProfileName { .. })));
        Ok(())
    }
}
