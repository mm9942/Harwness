//! `harw project new` und `harw project memory …`: Projekte anlegen und ihr
//! Gedächtnis verwalten, direkt auf der Projekt-Registry dieses Homes.
//!
//! Vertrag: `docs/planning/pr180-persistent-uia/24-project-memory.md`. Wissen
//! fließt ohne ausdrückliche Wahl ins normale Gedächtnis; bestehende Projekte
//! werden nie umgewandelt.
//!
//! - **Identität:** Ein Teil gehört zu genau einer UIA. [`Place`] bestimmt sie
//!   mit derselben Regel wie der Chat, sonst träfe ein Befehl einen anderen,
//!   leeren Teil.
//! - **Rückfragen:** Was Lesen erweitert, verknüpft oder löscht, fragt am
//!   Terminal nach ([`ask_owner`]). Es gibt absichtlich keinen Schalter dafür:
//!   eine Shell ohne Terminal kann nicht zustimmen.
//! - **Texte:** Kein Text nennt einen Teil oder dessen Pfad. Die Projekt-ID
//!   steht nur in der Ausgabe, weil `--project` und `select` sie brauchen.
//!
//! [`settings`] ändert Schalter, Freigabe und Quellen, [`lifecycle`] legt an,
//! verknüpft und löscht, [`sessions`] findet die gespeicherten Chats.

mod lifecycle;
pub(crate) use lifecycle::stop_jobs as stop_part_jobs;
mod sessions;
pub(crate) use sessions::{
    all_session_roots, hosted_part_bases, hosted_session_roots, project_chat_open,
};
mod settings;
pub(crate) use settings::unknown_entries as unknown_origin_entries;
#[cfg(test)]
mod tests;
mod texts;

use std::io::{self, BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

use harw_config::ResolvedConfig;
use harw_home::project_registry::{PartState, PendingOperation, released_sources};
use harw_home::{
    LockReason, MemoryRequest, ProjectId, ProjectMemoryContext, ProjectMemoryError,
    ProjectMemoryState, ProjectRecord, ProjectRegistry, RegistryState, SessionBinding, UiaPolicy,
    UiaPrincipal, UnavailableReason, active_profile_name, profile_dir, resolve_project_memory,
};
use harw_runtime::{EntryKind, discover_memory_project, load_config_with_agents};
use harw_types::IngressSurface;

use crate::cli::ProjectMemoryAction;
use crate::runtime_entry::{local_principal, memory_principal, runtime_spec};
use crate::runtime_jobs::withhold_parts;

pub(super) use lifecycle::{NewProject, create};

const ABORTED: &str = "Abgebrochen; nichts geändert.";
const NO_TERMINAL: &str = "Für diese Bestätigung ist ein interaktives Terminal erforderlich.";
const CHANGED: &str =
    "Das Projekt wurde inzwischen geändert; bitte mit `harw project memory show` erneut ansehen.";
const NOT_ISOLATED: &str = "Dieses Projekt hat kein eigenes Gedächtnis; Schalter, Freigabe, \
                            Verknüpfen und Löschen gibt es nur dafür.";

/// Höchstlänge einer Antwort; ein Projektname hat höchstens 256 Bytes.
const MAX_ANSWER_BYTES: u64 = 1024;

/// Stellt der Nutzerin eine Frage und liefert die Antwortzeile.
type Ask<'a> = &'a mut dyn FnMut(&str) -> Result<String, String>;

/// Führt `harw project memory <action>` aus und liefert die Ausgabe.
///
/// # Errors
/// Projekt nicht gefunden, nicht änderbar oder inzwischen geändert, Rückfrage
/// abgelehnt oder ohne Terminal, sowie jeder Fehler der Registry; der Text
/// nennt den Grund.
pub(super) fn run(
    home: &Path,
    action: ProjectMemoryAction,
    ask: Ask<'_>,
) -> Result<String, String> {
    let home = &canonical_home(home)?;
    match action {
        ProjectMemoryAction::Show { project } => Target::locate(home, project.as_deref())?.show(),
        ProjectMemoryAction::Set {
            project,
            read_general,
            include_unknown_origin,
            read_projects,
        } => settings::set(
            home,
            project.as_deref(),
            settings::change(read_general, include_unknown_origin, read_projects),
            ask,
        ),
        ProjectMemoryAction::Select {
            source,
            remove,
            project,
        } => match source {
            None => settings::list_sources(home, project.as_deref()),
            Some(source) if remove => settings::deselect(home, project.as_deref(), &source),
            Some(source) => settings::select(home, project.as_deref(), &source, ask),
        },
        ProjectMemoryAction::Release { state, project } => {
            settings::release(home, project.as_deref(), state, ask)
        }
        ProjectMemoryAction::Relink {
            path,
            project,
            folder_is,
        } => lifecycle::relink(home, path, project.as_deref(), folder_is, ask),
        ProjectMemoryAction::Delete {
            project,
            with_chats,
        } => lifecycle::delete(home, project.as_deref(), with_chats, ask),
    }
}

/// Fragt am Terminal. Die Frage geht nach `stderr`, damit eine umgeleitete
/// Ausgabe sie nicht enthält.
///
/// # Errors
/// Kein interaktives Terminal, Eingabeende oder eine zu lange Zeile.
pub(super) fn ask_owner(text: &str) -> Result<String, String> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(NO_TERMINAL.to_owned());
    }
    let mut stderr = io::stderr().lock();
    write!(stderr, "{text}")
        .and_then(|()| stderr.flush())
        .map_err(|_| NO_TERMINAL)?;
    let mut line = String::new();
    io::stdin()
        .lock()
        .take(MAX_ANSWER_BYTES)
        .read_line(&mut line)
        .map_err(|_| ABORTED)?;
    // Ohne Zeilenende endete die Eingabe oder die Zeile war zu lang.
    line.strip_suffix('\n')
        .map(str::to_owned)
        .ok_or_else(|| ABORTED.to_owned())
}

/// Ob `answer` ausdrücklich zustimmt; alles andere ist ein Nein.
fn agrees(answer: &str) -> bool {
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "j" | "ja" | "y" | "yes"
    )
}

/// Fragt nach und liefert nur bei ausdrücklicher Zustimmung `Ok`.
fn confirm(ask: Ask<'_>, text: &str) -> Result<(), String> {
    if agrees(&ask(&format!("{text}\nFortfahren? [j/N] "))?) {
        Ok(())
    } else {
        Err(ABORTED.to_owned())
    }
}

/// Der Root-Space ohne symbolische Links; die Registry speichert solche Pfade.
fn canonical_home(home: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(home)
        .or_else(|_| std::path::absolute(home))
        .map_err(|error| {
            format!(
                "Harwness-Home {} nicht auflösbar: {}",
                home.display(),
                error.kind()
            )
        })
}

/// Der vorhandene Ordner ohne symbolische Links.
fn canonical_folder(folder: &Path) -> Result<PathBuf, String> {
    let found = std::fs::canonicalize(folder).map_err(|error| {
        format!(
            "Ordner {} nicht erreichbar: {}",
            folder.display(),
            error.kind()
        )
    })?;
    if found.is_dir() {
        Ok(found)
    } else {
        Err(format!("{} ist kein Ordner.", found.display()))
    }
}

/// Die Registry, `None`, solange es keine gibt. Fehlt sie, obwohl es Teile
/// gibt, auch bei gehosteten UIAs, ist das ein Fehler.
fn load_registry(home: &Path) -> Result<Option<ProjectRegistry>, String> {
    let bases = sessions::hosted_bases(home)?;
    match ProjectRegistry::load_with_part_bases(home, &bases) {
        Ok(RegistryState::Present(registry)) => Ok(Some(registry)),
        Ok(RegistryState::Missing) => Ok(None),
        Err(error) => Err(texts::explain(&error, None)),
    }
}

/// Das Projekt hinter `text`: Projekt-ID, sonst genauer Name, sonst Ordner.
/// Bei einem Ordner fehlt der Datensatz, weil erst die Auflösung ihn bestimmt.
///
/// # Errors
/// Nichts passt, oder die Angabe ist mehrdeutig.
fn named_project(
    registry: Option<&ProjectRegistry>,
    text: &str,
) -> Result<(PathBuf, Option<ProjectRecord>), String> {
    let by_id = text
        .parse::<ProjectId>()
        .ok()
        .and_then(|id| registry?.get(&id));
    if let Some(record) = by_id {
        return Ok((record.canonical_root.clone(), Some(record.clone())));
    }
    let named: Vec<&ProjectRecord> = registry
        .map(ProjectRegistry::records)
        .unwrap_or_default()
        .iter()
        .filter(|record| record.name == text)
        .collect();
    let folder = Path::new(text)
        .is_dir()
        .then(|| canonical_folder(Path::new(text)))
        .transpose()?;
    match (named.as_slice(), folder) {
        ([], Some(folder)) => Ok((folder, None)),
        ([], None) => Err(format!(
            "„{text}“ ist weder ein bekanntes Projekt noch ein vorhandener Ordner."
        )),
        ([record], folder) => {
            let same = folder.is_none_or(|folder| {
                registry
                    .and_then(|registry| registry.nearest(&folder))
                    .is_some_and(|(nearest, _)| nearest.id == record.id)
            });
            if same {
                Ok((record.canonical_root.clone(), Some((*record).clone())))
            } else {
                Err(format!(
                    "„{text}“ ist der Name eines Projekts und zugleich ein anderer Ordner; bitte \
                     die Projekt-ID angeben. `harw project memory show` zeigt sie im Projektordner."
                ))
            }
        }
        (several, _) => {
            let folders: String = several
                .iter()
                .map(|record| format!("\n  {}", record.canonical_root.display()))
                .collect();
            Err(format!(
                "Mehrere Projekte heißen „{text}“; bitte die Projekt-ID angeben. \
                 `harw project memory show` zeigt sie im jeweiligen Ordner:{folders}"
            ))
        }
    }
}

/// Wo und für wen ein Befehl gilt: Home, Profil und die UIA, die ein Chat in
/// diesem Ordner hätte.
struct Place {
    home: PathBuf,
    profile: String,
    /// Verzeichnis, das die Teile dieser UIA enthält.
    part_base: PathBuf,
    principal: UiaPrincipal,
    config: ResolvedConfig,
}

impl Place {
    /// `home` ist kanonisch. Fehlt `folder`, gilt die Konfiguration des Profils,
    /// damit sich das Gedächtnis eines verschwundenen Ordners noch zeigen und
    /// löschen lässt.
    ///
    /// # Errors
    /// Konfiguration nicht ladbar oder UIA unbekannt. Es wird nie ersatzweise
    /// das Profil genommen: das wäre ein anderer Teil.
    fn open(home: &Path, folder: &Path) -> Result<Self, String> {
        let profile = active_profile_name(home);
        let part_base = profile_dir(home, &profile).map_err(|error| error.to_string())?;
        let cwd: &Path = if folder.is_dir() { folder } else { &part_base };
        let caller = local_principal(IngressSurface::Cli);
        let mut spec = runtime_spec(EntryKind::Tui, home, cwd, caller);
        let (config, agents, _trust) = load_config_with_agents(&spec).map_err(withhold_parts)?;
        // Wie `ChatRuntimeInputs::new_resolving`: ein konfigurierter Wurzel-Agent läuft
        // im Namen des Profils.
        spec.active_agent = config.harness.active_agent_definition.clone();
        let principal = memory_principal(&spec, &config, &agents, &profile)?.ok_or(
            "Die eingestellte UIA ist nicht bekannt; ihr Projekt-Gedächtnis lässt sich nicht \
             bestimmen.",
        )?;
        Ok(Self {
            home: home.to_path_buf(),
            profile,
            part_base,
            principal,
            config,
        })
    }

    /// Das Gedächtnis, das ein neuer Chat in `folder` hätte. Gesperrte Zustände
    /// sind ein Ergebnis, kein Fehler.
    fn resolve(&self, folder: &Path) -> Result<ProjectMemoryContext, String> {
        let project =
            discover_memory_project(folder, &self.config.harness).map_err(withhold_parts)?;
        resolve_project_memory(&MemoryRequest {
            home: self.home.clone(),
            principal: self.principal.clone(),
            part_base: self.part_base.clone(),
            cwd: folder.to_path_buf(),
            project,
            session: SessionBinding::New,
        })
        .map_err(|error| texts::explain(&error, None))
    }
}

/// Das Projekt, auf das ein Befehl wirkt.
struct Target {
    place: Place,
    registry: Option<ProjectRegistry>,
    /// `None`: ein gewöhnliches, noch nicht registriertes Projekt, oder ein
    /// gesperrter Ordner, dessen Projekt hier nicht bekannt ist.
    record: Option<ProjectRecord>,
    state: ProjectMemoryState,
    /// Projektordner; bei einem gesperrten der Ordner, um den es geht.
    root: PathBuf,
    by_folder: bool,
}

impl Target {
    /// Sucht das Projekt `project`, ohne Angabe das des Arbeitsverzeichnisses.
    /// Schreibt nichts.
    fn locate(home: &Path, project: Option<&str>) -> Result<Self, String> {
        let registry = load_registry(home)?;
        let (folder, record) = match project {
            Some(text) => named_project(registry.as_ref(), text)?,
            None => (canonical_folder(&super::project_root(None)?)?, None),
        };
        let place = Place::open(home, &folder)?;
        if let Some(record) = record {
            let state = if folder.is_dir() {
                place.resolve(&folder)?.state()
            } else {
                ProjectMemoryState::Unavailable(UnavailableReason::FolderMissing)
            };
            return Ok(Self {
                place,
                registry,
                record: Some(record),
                state,
                root: folder,
                by_folder: false,
            });
        }
        let context = place.resolve(&folder)?;
        let record = context
            .project()
            .map(|id| {
                registry
                    .as_ref()
                    .and_then(|registry| registry.get(id))
                    .cloned()
                    .ok_or(CHANGED)
            })
            .transpose()?;
        Ok(Self {
            place,
            registry,
            record,
            state: context.state(),
            root: context.project_root().to_path_buf(),
            by_folder: true,
        })
    }

    fn explain(&self, error: &ProjectMemoryError) -> String {
        texts::explain(error, self.registry.as_ref())
    }

    /// Die Regeln dieser UIA; ohne Datensatz alle aus.
    fn policy(&self) -> UiaPolicy {
        self.record.as_ref().map_or_else(
            || UiaPolicy::new(self.place.principal.clone()),
            |record| record.effective_policy(&self.place.principal),
        )
    }

    fn name(&self) -> String {
        match &self.record {
            Some(record) => record.name.clone(),
            None => folder_name(&self.root),
        }
    }

    /// Prüft, dass der angegebene Ordner das Projekt ändern darf. Ein kopierter
    /// Ordner darf das Original nicht ändern; bei Name und ID entscheidet die
    /// Registry.
    fn require_changeable(&self) -> Result<(), String> {
        match self.state {
            ProjectMemoryState::Ordinary
            | ProjectMemoryState::Isolated
            | ProjectMemoryState::Unavailable(
                UnavailableReason::PartDeleting | UnavailableReason::PartDeleted,
            ) => Ok(()),
            ProjectMemoryState::Locked(_) | ProjectMemoryState::Unavailable(_)
                if self.by_folder =>
            {
                // Bei einem offenen Vorgang führt nur dessen Befehl weiter.
                let next = match self.state {
                    ProjectMemoryState::Locked(LockReason::OperationPending) => {
                        self.next_command(&self.policy())
                    }
                    _ => None,
                };
                Err(format!(
                    "{}: {}{}",
                    self.root.display(),
                    texts::state(self.state),
                    next.map(|next| format!(".\n{next}")).unwrap_or_default()
                ))
            }
            ProjectMemoryState::Locked(_) | ProjectMemoryState::Unavailable(_) => Ok(()),
        }
    }

    /// Datensatz und Regeln eines getrennten Projekts, dessen Teil gerade
    /// geändert werden kann.
    fn open_part(&self) -> Result<(&ProjectRecord, UiaPolicy), String> {
        self.require_changeable()?;
        let record = self
            .record
            .as_ref()
            .filter(|record| record.is_isolated())
            .ok_or(NOT_ISOLATED)?;
        if record.pending.is_some() {
            return Err(self.explain(&ProjectMemoryError::OperationPending));
        }
        let policy = self.policy();
        if policy.part_state != PartState::Active {
            return Err(self.explain(&ProjectMemoryError::PartNotActive));
        }
        Ok((record, policy))
    }

    /// Die Ausgabe von `harw project memory show`.
    fn show(&self) -> Result<String, String> {
        let policy = self.policy();
        let isolated = self.record.as_ref().is_some_and(ProjectRecord::is_isolated);
        let folder = self
            .record
            .as_ref()
            .map_or(&self.root, |record| &record.canonical_root);
        let mut lines = vec![
            format!("Projekt: {}", self.name()),
            format!("Ordner: {}", folder.display()),
        ];
        if *folder != self.root {
            lines.push(format!("Dieser Ordner: {}", self.root.display()));
        }
        lines.push(match &self.record {
            Some(record) => format!("Projekt-ID: {}", record.id),
            None => "Projekt-ID: noch nicht registriert".to_owned(),
        });
        lines.push(format!(
            "Gedächtnis: {}",
            if isolated {
                "eigenes, getrenntes"
            } else if self.record.is_some() || self.state == ProjectMemoryState::Ordinary {
                "normales"
            } else {
                "nicht bestimmbar"
            }
        ));
        lines.push(format!("UIA: {}", texts::uia(&self.place.principal)));
        lines.push(format!("Zustand: {}", texts::state(self.state)));
        lines.extend(self.next_command(&policy));
        if isolated {
            lines.push(texts::switches(&policy));
        }
        lines.extend(self.selected_lines(&policy, isolated)?);
        Ok(lines.join("\n"))
    }

    /// Der Befehl, der einen offenen Vorgang fortsetzt oder neu beginnt.
    fn next_command(&self, policy: &UiaPolicy) -> Option<String> {
        let record = self.record.as_ref()?;
        let id = &record.id;
        match (&record.pending, policy.part_state) {
            (Some(PendingOperation::Create { .. }), _) => Some(
                "Neu beginnen: im Projektordner `harw project new --own-memory`; die nicht \
                 abgeschlossene Anlage wird nach Rückfrage verworfen"
                    .to_owned(),
            ),
            (Some(PendingOperation::Relink { .. }), _) => Some(format!(
                "Fortsetzen: im neuen Projektordner `harw project memory relink --project {id}`"
            )),
            (None, PartState::Deleting) => Some(format!(
                "Fortsetzen: `harw project memory delete --project {id}`"
            )),
            (None, PartState::Deleted) => Some(
                "Neu und leer beginnen: im Projektordner `harw project new --own-memory`"
                    .to_owned(),
            ),
            (None, PartState::Active) => None,
        }
    }

    /// Die ausgewählten Quellen. Eine Quelle, die gerade nicht lesbar ist, steht
    /// ohne Namen und Grund da.
    fn selected_lines(&self, policy: &UiaPolicy, isolated: bool) -> Result<Vec<String>, String> {
        if policy.selected.is_empty() {
            return Ok(vec!["Ausgewählte Quellen: keine".to_owned()]);
        }
        let released = released_sources(&self.place.home, &self.place.principal)
            .map_err(|error| self.explain(&error))?;
        let mut lines = vec![if isolated && !policy.read_projects {
            format!("Ausgewählte Quellen ({}):", texts::SELECTION_WITHOUT_EFFECT)
        } else {
            "Ausgewählte Quellen:".to_owned()
        }];
        lines.extend(policy.selected.iter().map(|selected| {
            let source = released
                .iter()
                .find(|source| source.id == selected.project && source.epoch == selected.epoch);
            match source {
                Some(source) => format!("  {} ({})", source.name, source.id),
                None => format!("  {}: nicht verfügbar", selected.project),
            }
        }));
        Ok(lines)
    }
}

/// Der Name des Ordners, bei einem ohne Namen der ganze Pfad.
fn folder_name(folder: &Path) -> String {
    folder.file_name().map_or_else(
        || folder.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}
