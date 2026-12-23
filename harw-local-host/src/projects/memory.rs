//! Projekte mit eigenem Gedächtnis auf diesem Host.
//!
//! Registry, Anlage, Ordnerwechsel und Löschung liegen in `harw-home`, der Teil in
//! `harw-memory` und die Bindung der Chats in `harw-session-store`; hier werden sie nur in
//! der richtigen Reihenfolge verbunden. Aufbau und Antworten entsprechen
//! `harw-cli/src/profile_index.rs`. Abweichungen:
//!
//! - Ein gewöhnliches Projekt heißt auf der Leitung wie sein Ordner, nur ein isoliertes
//!   trägt den Schlüssel der Registry.
//! - Jeder vorhandene Ordner unter `projects_root` ist ein vorhandenes Projekt und wird nie
//!   isoliert, auch kein leerer.
//! - Dieses Crate schreibt kein Log. Was nicht lesbar ist, fehlt in Listen und wird sonst
//!   mit festen Texten abgelehnt.

mod change;
mod scope;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use harw_home::project_registry::{
    CreateIsolated, IsolationRefusal, KnownRelation, NestedChoice, PartState, PendingOperation,
    PendingWork, PolicyChange, RelinkWork, SessionInventory, SessionLocation, abort_create,
    activate_create, begin_create, begin_delete, begin_relink, confirm_part_teardown,
    confirm_relink_sessions, deselect_source, finish_delete, finish_relink, pending_operations,
    pending_relink, prepare_create, register_ordinary, released_sources, resolve_nested,
    select_source, update_policy,
};
use harw_home::{
    LockReason, OperationId, ProjectId, ProjectMemoryError, ProjectMemoryState as MemoryState,
    ProjectRecord, UiaPrincipal, project_key,
};
use harw_protocol::project_memory as wire;
use harw_protocol::project_memory::{
    ProjectCreateRefusal, ProjectCreateResult, ProjectFolderDecision, ProjectMemoryBadge,
    ProjectMemoryChange, ProjectMemoryName, ProjectMemorySettings, ProjectMemoryState,
    ProjectMemoryView,
};
use harw_protocol::session_wire::ProjectSummary;
use harw_session_host::HostError;
use harw_session_host::index::{
    Admitted, DENIED_PROJECT_MEMORY, ProfileIndex as _, ProfileRow, ProjectMemoryAuthority,
    ProjectMemoryOutcome,
};
use harw_session_store::part_chats::{check_part_chats_idle, delete_part_chats};
use harw_session_store::{
    CancelRequest, JobListQuery, JobStore, PartId as SessionPart, SessionStoreError,
    TranscriptStore, list_sessions, meta, part_sessions_root, session_part,
};
use harw_types::{ApprovalActor, SessionId};

use super::{FolderProfileIndex, folder_time, is_safe_slug};
use change::{StepError, Steps, Stop, change_outcome, is_definite};
pub(super) use scope::ProjectScope;
pub(crate) use scope::lacks_profile_store;
use scope::{CreateRequest, CreateRequests};

const META_SUFFIX: &str = ".meta.json";
/// Zustand eines Session-Hosts der Kommandozeile in seinem Profil. Seine Chats kann dieser
/// Index nicht vollständig zählen.
const FOREIGN_HOST_DIR: &str = "session-host";
/// Höchstens so viele Einträge eines Ordners werden nach gesperrten Projekten durchsucht.
const MAX_FOLDER_ENTRIES: usize = 1024;
/// Längster Ordnername eines vom Client angelegten Projekts, siehe [`is_safe_slug`].
const MAX_SLUG: usize = 40;
const BUSY_PART_CHATS: &str = "a chat of this project still runs or waits for an approval";

/// Ein sichtbares isoliertes Projekt mit seinem geprüften Zustand.
pub(super) struct IsolatedProject {
    pub(super) record: ProjectRecord,
    pub(super) badge: ProjectMemoryBadge,
    part: String,
}

impl IsolatedProject {
    fn of(scope: &ProjectScope, record: ProjectRecord) -> Self {
        Self {
            badge: scope.badge(&record),
            part: record.part_id(&scope.principal).as_str().to_owned(),
            record,
        }
    }

    pub(super) fn is_usable(&self) -> bool {
        self.badge.state == ProjectMemoryState::Isolated
    }

    /// Schlüssel und Name auf der Leitung.
    pub(super) fn name(&self) -> (String, String) {
        let key = self.record.project_key();
        let label = wire_label(&self.record.name, &key);
        (key, label)
    }
}

/// Ein Ordner, über den der Besitzer entscheiden muss.
struct LockedFolder {
    root: PathBuf,
    key: String,
    /// Das isolierte Projekt, dessentwegen er gesperrt ist.
    project: ProjectId,
    /// Er liegt in diesem Projekt und hat einen eigenen Harwness-Ordner.
    nested: bool,
}

/// Das Projekt hinter einem Schlüssel aus einer Anfrage.
struct KnownProject {
    key: String,
    label: String,
    root: PathBuf,
    /// `None`: ein gewöhnliches Projekt ohne Eintrag. Bei `locked` das isolierte Projekt.
    record: Option<ProjectRecord>,
    locked: bool,
}

/// Sessions eines Teils, die denselben Ordnerwechsel mitmachen.
struct SessionMove {
    sessions_root: PathBuf,
    part: SessionPart,
    /// Stelle in [`RelinkWork::roots`].
    root: usize,
    sessions: Vec<SessionId>,
}

impl FolderProfileIndex {
    fn scope(&self) -> Result<&ProjectScope, HostError> {
        self.memory.as_ref().ok_or(HostError::NotFound)
    }

    /// Ob `folder` ein gewöhnliches, nutzbares Projekt ist. Ohne Kenntnis des Homes
    /// genügt eine Marke, um ihn abzulehnen.
    pub(super) fn ordinary_folder(&self, folder: &Path) -> bool {
        match &self.memory {
            Some(scope) => scope.is_ordinary(folder),
            None => !may_be_marked(folder),
        }
    }

    /// Ob der kanonische Pfad `root` unter dem Projektordner liegt. Andere Projekte des
    /// Homes gehen diesen Host nichts an.
    fn within_projects(&self, root: &Path) -> bool {
        self.canonical_projects_root()
            .is_some_and(|parent| root != parent && root.starts_with(&parent))
    }

    /// Schlüssel eines gewöhnlichen Projekts: der Name eines Ordners direkt im
    /// Projektordner.
    fn folder_key(&self, root: &Path) -> Option<String> {
        let parent = self.canonical_projects_root()?;
        let name = root.file_name()?.to_str()?;
        (root.parent() == Some(parent.as_path()) && is_safe_slug(name)).then(|| name.to_owned())
    }

    /// Ob `key` ein isoliertes Projekt oder einen gesperrten Ordner nennt oder das nicht
    /// auszuschließen ist. Ein solcher Schlüssel legt nie einen Ordner an.
    pub(super) fn is_isolated_key(&self, key: &str) -> bool {
        let Some(scope) = &self.memory else {
            return false;
        };
        let Ok(records) = scope.records() else {
            return true;
        };
        records
            .iter()
            .any(|record| record.is_isolated() && record.project_key() == key)
            || self
                .locked_folders(scope, &records)
                .iter()
                .any(|folder| folder.key == key)
    }

    // -----------------------------------------------------------------------
    // Listen
    // -----------------------------------------------------------------------

    /// Ergänzt isolierte Projekte, auch ohne Session, und gesperrte Ordner.
    pub(super) fn add_isolated(&self, summaries: &mut Vec<ProjectSummary>) {
        let mut own: BTreeMap<String, ProjectSummary> = BTreeMap::new();
        for project in self.isolated_projects() {
            let Some(rows) = self.part_rows(&project) else {
                continue;
            };
            let current = rows.iter().filter(|row| !row.archived);
            let (key, label) = project.name();
            let summary = ProjectSummary {
                project_key: key.clone(),
                label,
                path_hint: None,
                session_count: u32::try_from(current.clone().count()).unwrap_or(u32::MAX),
                last_activity: current
                    .map(|row| row.updated_at)
                    .max()
                    .unwrap_or_else(|| folder_time(&project.record.canonical_root)),
                active_count: 0,
                memory: Some(project.badge),
            };
            own.insert(key, summary);
        }
        if let Some((scope, records)) = self.listed_records() {
            for folder in self.locked_folders(scope, &records) {
                // Ein gesperrtes Projekt steht schon mit seinem eigenen Zustand da.
                own.entry(folder.key.clone()).or_insert(ProjectSummary {
                    label: wire_label(&folder_label(&folder.root, &folder.key), &folder.key),
                    project_key: folder.key,
                    path_hint: None,
                    session_count: 0,
                    last_activity: folder_time(&folder.root),
                    active_count: 0,
                    memory: Some(ProjectMemoryBadge {
                        state: ProjectMemoryState::Locked,
                        project_id: wire_project(&folder.project),
                        part_id: None,
                        settings: None,
                        learned_in: None,
                    }),
                });
            }
        }
        for known in summaries.iter_mut() {
            // Gewöhnliche Sessions, die denselben Schlüssel nennen.
            if let Some(project) = own.remove(&known.project_key) {
                known.label = project.label;
                known.memory = project.memory;
                known.session_count = known.session_count.saturating_add(project.session_count);
                known.last_activity = known.last_activity.max(project.last_activity);
            }
        }
        summaries.extend(own.into_values());
    }

    /// Alle Sessions der nutzbaren isolierten Projekte, auch archivierte.
    pub(super) fn isolated_rows(&self) -> Vec<ProfileRow> {
        self.isolated_projects()
            .iter()
            .filter_map(|project| self.part_rows(project))
            .flatten()
            .collect()
    }

    /// Registry für Listen: eine unlesbare lässt nur die isolierten Projekte aus.
    fn listed_records(&self) -> Option<(&ProjectScope, Vec<ProjectRecord>)> {
        let scope = self.memory.as_ref()?;
        Some((scope, scope.records().ok()?))
    }

    pub(super) fn isolated_projects(&self) -> Vec<IsolatedProject> {
        let Some((scope, records)) = self.listed_records() else {
            return Vec::new();
        };
        records
            .into_iter()
            .filter(|record| record.is_isolated() && self.within_projects(&record.canonical_root))
            .map(|record| IsolatedProject::of(scope, record))
            .collect()
    }

    /// Das nutzbare Projekt, dessen Teil für diesen Host `part` ist.
    pub(super) fn own_project(&self, part: &SessionPart) -> Option<IsolatedProject> {
        let (scope, records) = self.listed_records()?;
        let record = records.into_iter().find(|record| {
            record.is_isolated()
                && self.within_projects(&record.canonical_root)
                && record.part_id(&scope.principal).as_str() == part.as_str()
        })?;
        Some(IsolatedProject::of(scope, record)).filter(IsolatedProject::is_usable)
    }

    /// Sichtbare Zeilen eines Projekts, auch archivierte. `None`, wenn sein Teil nicht
    /// vollständig lesbar ist.
    fn part_rows(&self, project: &IsolatedProject) -> Option<Vec<ProfileRow>> {
        if !project.is_usable() {
            return Some(Vec::new());
        }
        let part = SessionPart::parse(&project.part).ok()?;
        let ids = list_sessions(&self.sessions_root, Some(&part)).ok()?;
        Some(
            ids.iter()
                .filter_map(|id| self.part_row(project, id))
                .collect(),
        )
    }

    /// Schlüssel und Name kommen aus der Registry, nie aus dem Sidecar.
    pub(super) fn part_row(&self, project: &IsolatedProject, id: &SessionId) -> Option<ProfileRow> {
        let path = TranscriptStore::new(&self.sessions_root)
            .transcript_path(id)
            .ok()?;
        let mut row = self.build_row(id, &path).filter(|row| !row.is_system())?;
        let (key, label) = project.name();
        row.project_key = Some(key);
        row.project_label = Some(label);
        Some(row)
    }

    /// Ordner einer gebundenen Session; `None`, sobald irgendetwas nicht passt.
    pub(super) fn part_workdir(&self, id: &SessionId, part: &SessionPart) -> Option<PathBuf> {
        let scope = self.memory.as_ref()?;
        let saved = meta::load_for_catalog(&self.sessions_root, id).ok()??;
        let dir = saved.project_root.or(saved.cwd)?;
        let canonical = std::fs::canonicalize(&dir).ok()?;
        let context = scope.context(&canonical)?;
        (canonical == dir
            && canonical.is_dir()
            && self.within_projects(&canonical)
            && context.state() == MemoryState::Isolated
            && context
                .part()
                .is_some_and(|own| own.as_str() == part.as_str()))
        .then_some(canonical)
    }

    /// Kennung eines Chats ohne eigenen Teil, dessen neues Wissen einem anderen Projekt
    /// gehört.
    pub(super) fn reader_badge(&self, id: &SessionId) -> Option<ProjectMemoryBadge> {
        self.memory.as_ref()?.reader_badge(id)
    }

    /// Lehnt einen Chat mit freigegebenem Wissen eines anderen Projekts als Quelle einer
    /// Abzweigung ab: seine Kopie wäre dort nicht als Leserin verzeichnet.
    pub(super) fn check_fork_source(&self, source: &SessionId) -> Result<(), HostError> {
        let Some(scope) = &self.memory else {
            return Ok(());
        };
        let part = session_part(&self.sessions_root, source).map_err(|_| denied())?;
        if scope.has_released_reads(part.as_ref(), source) {
            return Err(denied());
        }
        Ok(())
    }

    /// Bindet `id` an das isolierte Projekt in `folder`, wenn dessen Teil `expected` ist.
    pub(super) fn bind_to_part(
        &self,
        folder: &Path,
        expected: Option<&SessionPart>,
        id: &SessionId,
    ) -> Result<(), HostError> {
        let bound = self.within_projects(folder)
            && self
                .memory
                .as_ref()
                .is_some_and(|scope| scope.bind(folder, expected, &self.sessions_root, id));
        bound.then_some(()).ok_or_else(denied)
    }

    /// Ordner, die wegen eines isolierten Projekts gesperrt sind: das Projekt selbst,
    /// verschobene oder kopierte Ordner im Projektordner und eigenständige Ordner direkt in
    /// einem Projekt.
    fn locked_folders(&self, scope: &ProjectScope, records: &[ProjectRecord]) -> Vec<LockedFolder> {
        let isolated = || records.iter().filter(|record| record.is_isolated());
        let mut candidates: Vec<PathBuf> = isolated()
            .map(|record| record.canonical_root.clone())
            .collect();
        if let Some(parent) = self.canonical_projects_root() {
            candidates.extend(subfolders(&parent).filter(|folder| may_be_marked(folder)));
        }
        for root in isolated().flat_map(ProjectRecord::roots) {
            candidates.extend(subfolders(root).filter(|folder| {
                std::fs::symlink_metadata(folder.join(harw_home::project_dir_name())).is_ok()
            }));
        }
        let mut seen = HashSet::new();
        candidates.retain(|folder| self.within_projects(folder) && seen.insert(folder.clone()));
        candidates
            .into_iter()
            .filter_map(|root| {
                let context = scope.context(&root)?;
                let MemoryState::Locked(reason) = context.state() else {
                    return None;
                };
                let record = context
                    .project()
                    .and_then(|id| records.iter().find(|record| record.id == *id))
                    // Eine offene Anlage setzt nur ihre eigene Anfrage fort.
                    .filter(|record| {
                        record.is_isolated()
                            && !matches!(record.pending, Some(PendingOperation::Create { .. }))
                    })?;
                Some(LockedFolder {
                    key: project_key(&root),
                    root,
                    project: record.id.clone(),
                    nested: reason == LockReason::NestedRoot,
                })
            })
            .collect()
    }

    // -----------------------------------------------------------------------
    // Verwaltung
    // -----------------------------------------------------------------------

    /// Das Projekt zu einem Schlüssel, den dieser Index zeigen darf.
    fn known_project(
        &self,
        scope: &ProjectScope,
        records: &[ProjectRecord],
        key: &str,
    ) -> Result<Option<KnownProject>, HostError> {
        if let Some(record) = records.iter().find(|record| {
            record.is_isolated()
                && record.project_key() == key
                && self.within_projects(&record.canonical_root)
        }) {
            return Ok(Some(KnownProject {
                key: key.to_owned(),
                label: record.name.clone(),
                root: record.canonical_root.clone(),
                record: Some(record.clone()),
                locked: false,
            }));
        }
        if let Some(folder) = self
            .locked_folders(scope, records)
            .into_iter()
            .find(|folder| folder.key == key)
        {
            return Ok(Some(KnownProject {
                key: key.to_owned(),
                label: folder_label(&folder.root, key),
                record: records
                    .iter()
                    .find(|record| record.id == folder.project)
                    .cloned(),
                root: folder.root,
                locked: true,
            }));
        }
        let Some(project) = self.resolve_existing_project(key)? else {
            return Ok(None);
        };
        // Ein anderer Checkout desselben Repositorys hat denselben Eintrag.
        let record = scope
            .context(&project.project_root)
            .and_then(|context| context.project().cloned())
            .and_then(|id| records.iter().find(|record| record.id == id))
            .filter(|record| !record.is_isolated())
            .cloned();
        Ok(Some(KnownProject {
            key: project.project_key,
            label: project.label,
            root: project.project_root,
            record,
            locked: false,
        }))
    }

    fn view_of(scope: &ProjectScope, known: &KnownProject) -> ProjectMemoryView {
        let mut view = ProjectMemoryView {
            project_key: known.key.clone(),
            label: wire_label(&known.label, &known.key),
            instance_id: None,
            project_id: None,
            part_id: None,
            revision: 0,
            state: ProjectMemoryState::Ordinary,
            settings: None,
            selected: Vec::new(),
            // Hier nicht gezählt.
            unknown_origin_entries: None,
        };
        let Some(record) = &known.record else {
            return view;
        };
        view.project_id = wire_project(&record.id);
        view.revision = record.revision;
        if known.locked {
            view.state = ProjectMemoryState::Locked;
            return view;
        }
        view.state = scope.state_of(record);
        view.settings = scope.settings(record, view.state);
        if record.is_isolated() {
            view.part_id = wire::PartId::parse(record.part_id(&scope.principal).as_str()).ok();
        }
        view.selected = record
            .effective_policy(&scope.principal)
            .selected
            .iter()
            .filter_map(|source| {
                Some(wire::ProjectSourceSelection {
                    project_id: wire_project(&source.project)?,
                    release_epoch: wire_epoch(source.epoch)?,
                })
            })
            .collect();
        view
    }

    fn record_view(&self, scope: &ProjectScope, record: ProjectRecord) -> ProjectMemoryView {
        let folder = (!record.is_isolated())
            .then(|| self.folder_key(&record.canonical_root))
            .flatten();
        let (key, label) = match folder {
            Some(name) => (name.clone(), name),
            None => (record.project_key(), record.name.clone()),
        };
        Self::view_of(
            scope,
            &KnownProject {
                key,
                label,
                root: record.canonical_root.clone(),
                record: Some(record),
                locked: false,
            },
        )
    }

    /// Name eines vorhandenen Ordners im Projektordner, wie die Listen ihn zeigen.
    fn shown_folder(&self, folder: &Path) -> Option<ProjectMemoryName> {
        let root = std::fs::canonicalize(folder).ok()?;
        // Statt des Projekts kann hier ein Git-Verzeichnis genannt sein.
        if !root.is_dir() || root.ends_with(".git") || !self.within_projects(&root) {
            return None;
        }
        if self.ordinary_folder(&root) {
            let name = self.folder_key(&root)?;
            return Some(ProjectMemoryName {
                project_key: name.clone(),
                label: name,
            });
        }
        let key = project_key(&root);
        Some(ProjectMemoryName {
            label: wire_label(&folder_label(&root, &key), &key),
            project_key: key,
        })
    }

    /// Ordner für ein neues Projekt namens `name`; angelegt wird er hier nicht. Auch der
    /// Projektordner darf noch fehlen.
    fn new_project_folder(&self, name: &str) -> Option<PathBuf> {
        let root = self.projects_root.as_deref()?;
        let parent = match std::fs::canonicalize(root) {
            Ok(parent) if parent.is_dir() => parent,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::path::absolute(root).ok()?
            }
            _ => return None,
        };
        let slug = folder_slug(name);
        is_safe_slug(&slug).then(|| parent.join(slug))
    }

    /// Die Antwort auf einen schon belegten Zielordner. Er ist ein vorhandenes Projekt und
    /// wird weder übernommen noch isoliert.
    fn occupied(&self, folder: &Path) -> Option<ProjectCreateResult> {
        match std::fs::symlink_metadata(folder) {
            Ok(_) => Some(ProjectCreateResult::Refused {
                reason: ProjectCreateRefusal::KnownProject,
                existing: self.shown_folder(folder),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => Some(refused(ProjectCreateRefusal::Unavailable)),
        }
    }

    /// `requests` und `records` stammen aus derselben Sperre.
    fn create_ordinary(
        &self,
        scope: &ProjectScope,
        requests: &mut CreateRequests,
        records: &[ProjectRecord],
        params: &wire::ProjectCreateParams,
        admitted: Admitted<'_>,
    ) -> Result<ProjectCreateResult, HostError> {
        if let Some(request) = requests.get(&params.request_id) {
            if request.name != params.name {
                return Ok(refused(ProjectCreateRefusal::RequestMismatch));
            }
            let record = records
                .iter()
                .find(|record| record.id == request.project && !record.is_isolated());
            return Ok(match record {
                Some(record) => created(self.record_view(scope, record.clone())),
                None => refused(ProjectCreateRefusal::Unavailable),
            });
        }
        if created_by(records, &params.request_id).is_some() {
            return Ok(refused(ProjectCreateRefusal::RequestMismatch));
        }
        let Some(folder) = self.new_project_folder(&params.name) else {
            return Ok(refused(ProjectCreateRefusal::Unavailable));
        };
        if let Some(refusal) = self.occupied(&folder) {
            return Ok(refusal);
        }
        admitted()?;
        let Some(folder) = make_folder(&folder) else {
            return Ok(refused(ProjectCreateRefusal::Unavailable));
        };
        if admitted().is_err() {
            // Ohne den leeren Ordner kann dieselbe Anfrage noch einmal beginnen.
            let _ = std::fs::remove_dir(&folder);
            return Ok(ProjectCreateResult::Unknown);
        }
        match register_ordinary(&scope.home, &folder, &params.name) {
            Ok(record) if record.canonical_root == folder && !record.is_isolated() => {
                requests.remember(CreateRequest {
                    id: params.request_id.clone(),
                    name: params.name.clone(),
                    project: record.id.clone(),
                });
                Ok(created(self.record_view(scope, record)))
            }
            _ => {
                let unregistered = scope.records().is_ok_and(|records| {
                    !records
                        .iter()
                        .any(|record| record.roots().any(|root| root == folder))
                });
                // `remove_dir` nimmt nur einen leeren Ordner zurück.
                Ok(if unregistered && std::fs::remove_dir(&folder).is_ok() {
                    refused(ProjectCreateRefusal::Unavailable)
                } else {
                    ProjectCreateResult::Unknown
                })
            }
        }
    }

    /// `requests` und `records` stammen aus derselben Sperre.
    fn create_isolated(
        &self,
        scope: &ProjectScope,
        requests: &CreateRequests,
        records: &[ProjectRecord],
        params: &wire::ProjectCreateParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectCreateResult>, HostError> {
        use ProjectMemoryOutcome::{ConfirmFirst, Done};

        if requests.get(&params.request_id).is_some() {
            return Ok(Done(refused(ProjectCreateRefusal::RequestMismatch)));
        }
        let Some(mut folder) = self.new_project_folder(&params.name) else {
            return Ok(Done(refused(ProjectCreateRefusal::Unavailable)));
        };
        let earlier = created_by(records, &params.request_id);
        if earlier.is_none()
            && let Some(refusal) = self.occupied(&folder)
        {
            return Ok(Done(refusal));
        }
        let finished = earlier.is_some_and(|record| record.pending.is_none());
        let widens = params.read_general || params.read_projects || params.released;
        if widens && !confirmed && !finished {
            return Ok(ConfirmFirst);
        }
        // Eine Wiederholung prüft den Ordner nicht noch einmal.
        let made = earlier.is_none();
        let inventory = if made {
            let inventory = self.session_inventory(scope, records);
            admitted()?;
            folder = match make_folder(&folder) {
                Some(folder) => folder,
                None => return Ok(Done(refused(ProjectCreateRefusal::Unavailable))),
            };
            inventory
        } else {
            SessionInventory::incomplete()
        };
        // Nur der eigene, noch leere Ordner verschwindet wieder.
        let drop_folder = || {
            if made {
                let _ = std::fs::remove_dir(&folder);
            }
        };
        if !finished && let Err(error) = admitted() {
            // Ohne den leeren Ordner kann dieselbe Anfrage noch einmal beginnen.
            drop_folder();
            return if made {
                Ok(Done(ProjectCreateResult::Unknown))
            } else {
                Err(error)
            };
        }
        let request = CreateIsolated {
            folder: folder.clone(),
            name: params.name.clone(),
            request_id: params.request_id.clone(),
            principal: scope.principal.clone(),
            read_general: params.read_general,
            include_unknown_origin: false,
            read_projects: params.read_projects,
            released: params.released,
            part_base: scope.part_base.clone(),
        };
        let record = match begin_create(&scope.home, &request, &inventory) {
            Ok(record) => record,
            Err(error) => {
                let written = !is_definite(&error)
                    && !scope
                        .records()
                        .is_ok_and(|records| created_by(&records, &params.request_id).is_none());
                if written {
                    return Ok(Done(ProjectCreateResult::Unknown));
                }
                let refusal = self.create_refusal(&error);
                drop_folder();
                return Ok(Done(refusal));
            }
        };
        let operation = match &record.pending {
            None => return Ok(Done(self.created_or_known(scope, record, params))),
            Some(PendingOperation::Create { operation, .. }) => operation.clone(),
            Some(PendingOperation::Relink { .. }) => {
                return Ok(Done(self.known_refusal(&record)));
            }
        };
        Ok(Done(
            match Self::activate(scope, &record, &operation, admitted) {
                Ok(record) => self.created_or_known(scope, record, params),
                Err(undo)
                    if undo
                        && admitted().is_ok()
                        && abort_create(&scope.home, &record.id, &operation).is_ok() =>
                {
                    drop_folder();
                    refused(ProjectCreateRefusal::Unavailable)
                }
                Err(_) => ProjectCreateResult::Unknown,
            },
        ))
    }

    /// Die Schritte nach dem Eintrag in die Registry. `Err(true)`: die Anlage darf
    /// zurückgenommen werden, `Err(false)`: die Zulassung ist entfallen.
    fn activate(
        scope: &ProjectScope,
        record: &ProjectRecord,
        operation: &OperationId,
        admitted: Admitted<'_>,
    ) -> Result<ProjectRecord, bool> {
        let go = || admitted().map_err(|_| false);
        let part = harw_memory::PartId::parse(record.part_id(&scope.principal).as_str())
            .map_err(|_| true)?;
        let project = harw_memory::ProjectId::parse(record.id.as_str()).map_err(|_| true)?;
        go()?;
        prepare_create(&scope.home, &record.id, operation).map_err(|_| true)?;
        go()?;
        scope
            .part_store()
            .create(&part, &project)
            .map_err(|_| true)?;
        go()?;
        activate_create(&scope.home, &record.id, operation).map_err(|_| true)
    }

    /// Eine Wiederholung meldet das Projekt nur dann als angelegt, wenn es noch so ist.
    fn created_or_known(
        &self,
        scope: &ProjectScope,
        record: ProjectRecord,
        params: &wire::ProjectCreateParams,
    ) -> ProjectCreateResult {
        let known = self.known_refusal(&record);
        let view = self.record_view(scope, record);
        let wanted = ProjectMemorySettings {
            read_general: params.read_general,
            include_unknown_origin: false,
            read_projects: params.read_projects,
            released: params.released,
        };
        if view.settings == Some(wanted) {
            created(view)
        } else {
            known
        }
    }

    fn known_refusal(&self, record: &ProjectRecord) -> ProjectCreateResult {
        let key = record.project_key();
        ProjectCreateResult::Refused {
            reason: ProjectCreateRefusal::KnownProject,
            existing: self
                .within_projects(&record.canonical_root)
                .then(|| ProjectMemoryName {
                    label: wire_label(&record.name, &key),
                    project_key: key,
                }),
        }
    }

    fn create_refusal(&self, error: &ProjectMemoryError) -> ProjectCreateResult {
        match error {
            ProjectMemoryError::IsolationRefused(IsolationRefusal::Known {
                relation,
                root,
                ..
            }) => ProjectCreateResult::Refused {
                reason: match relation {
                    KnownRelation::Folder => ProjectCreateRefusal::KnownProject,
                    KnownRelation::Repository => ProjectCreateRefusal::KnownRepository,
                    KnownRelation::Below => ProjectCreateRefusal::KnownSubfolder,
                    KnownRelation::Above => ProjectCreateRefusal::KnownParent,
                },
                existing: self.shown_folder(root),
            },
            ProjectMemoryError::IsolationRefused(IsolationRefusal::SearchLimit { .. }) => {
                refused(ProjectCreateRefusal::ScanLimit)
            }
            ProjectMemoryError::LimitReached { .. } => refused(ProjectCreateRefusal::ProjectLimit),
            ProjectMemoryError::RequestConflict => refused(ProjectCreateRefusal::RequestMismatch),
            _ => refused(ProjectCreateRefusal::Unavailable),
        }
    }

    /// Der eigene Session-Speicher und die eingestellten aller Profile; `None`, wenn einer
    /// nicht bestimmbar ist.
    fn session_roots(&self, scope: &ProjectScope) -> Option<Vec<PathBuf>> {
        let mut roots = vec![self.sessions_root.clone()];
        // Ein unlesbares Profil kann Sessions haben, darum gibt es dafür keine Vorgabe.
        roots.extend(scope.configured_stores()?);
        let mut seen = HashSet::new();
        roots.retain(|root| {
            seen.insert(std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
        });
        Some(roots)
    }

    /// Wo jede Session dieses Homes lief. Ist eine nicht lesbar, wird nichts isoliert.
    fn session_inventory(
        &self,
        scope: &ProjectScope,
        records: &[ProjectRecord],
    ) -> SessionInventory {
        self.session_locations(scope, records)
            .map_or_else(SessionInventory::incomplete, SessionInventory::complete)
    }

    fn session_locations(
        &self,
        scope: &ProjectScope,
        records: &[ProjectRecord],
    ) -> Option<Vec<SessionLocation>> {
        // Ein eigener Session-Host eines Profils führt Chats, die hier niemand kennt.
        for profile in scope.profile_dirs()? {
            match std::fs::symlink_metadata(profile.join(FOREIGN_HOST_DIR)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        let parts = scope.parts(records, None)?;
        let folder = |path: Option<PathBuf>| path.filter(|path| !path.as_os_str().is_empty());
        let mut locations = Vec::new();
        for root in self.session_roots(scope)? {
            let mut sessions = recorded_sessions(&root, None)?;
            for part in &parts {
                sessions.extend(recorded_sessions(&root, Some(part))?);
            }
            for id in sessions {
                let saved = match meta::load(&root, &id).ok()? {
                    Some(saved) => saved,
                    None => meta::peek(&root, &id).ok()?,
                };
                locations.push(SessionLocation {
                    cwd: folder(saved.cwd),
                    project_root: folder(saved.project_root),
                    project_key: saved.project_key.filter(|key| !key.is_empty()),
                });
            }
        }
        Some(locations)
    }

    /// Welche Sessions welchem Ordnerwechsel folgen; `None`, wenn eine nicht lesbar ist.
    /// Erst nach dem Beginn des Wechsels aufrufen: vorher könnten noch neue entstehen.
    fn session_moves(&self, scope: &ProjectScope, work: &RelinkWork) -> Option<Vec<SessionMove>> {
        let records = scope.records().ok()?;
        let record = records.iter().find(|record| record.id == work.project)?;
        let main = work
            .roots
            .iter()
            .position(|root| root.new_root == record.canonical_root);
        let parts = scope.parts(&records, Some(&work.project))?;
        let mut moves = Vec::new();
        for sessions_root in self.session_roots(scope)? {
            for part in &parts {
                let mut groups: BTreeMap<usize, Vec<SessionId>> = BTreeMap::new();
                for id in recorded_sessions(&sessions_root, Some(part))? {
                    let stored = meta::load(&sessions_root, &id).ok()?;
                    let root = match stored.and_then(|saved| saved.project_root) {
                        Some(folder) => work
                            .roots
                            .iter()
                            .position(|root| root.old_root == folder || root.new_root == folder)
                            .or_else(|| main.filter(|_| !record.roots().any(|own| own == folder))),
                        None => main,
                    };
                    if let Some(root) = root {
                        groups.entry(root).or_default().push(id);
                    }
                }
                moves.extend(groups.into_iter().map(|(root, sessions)| SessionMove {
                    sessions_root: sessions_root.clone(),
                    part: part.clone(),
                    root,
                    sessions,
                }));
            }
        }
        Some(moves)
    }

    /// Führt einen begonnenen Ordnerwechsel zu Ende. Jeder Schritt ist wiederholbar.
    fn finish_move(
        &self,
        scope: &ProjectScope,
        steps: &mut Steps<'_>,
        work: &RelinkWork,
    ) -> Result<ProjectRecord, Stop> {
        let home = &scope.home;
        if !work.sessions_done {
            // Ein am selben Ort ersetzter Ordner ändert keinen gespeicherten Pfad.
            if !work.roots.is_empty() {
                for step in self.session_moves(scope, work).ok_or(Stop::Uncertain)? {
                    let root = work.roots.get(step.root).ok_or(Stop::Uncertain)?;
                    let target = meta::ProjectRelink {
                        old_root: &root.old_root,
                        new_root: &root.new_root,
                        new_key: &root.new_key,
                    };
                    steps.run(|| {
                        meta::relink_sessions(
                            &step.sessions_root,
                            &step.part,
                            &step.sessions,
                            &target,
                        )
                    })?;
                }
            }
            steps.run(|| confirm_relink_sessions(home, &work.project, &work.operation))?;
        }
        steps.run(|| finish_relink(home, &work.project, &work.operation))
    }

    /// Alle Speicher, aus denen die Chats von `part` zu löschen sind. Ändert nichts und
    /// lehnt ab, solange in einem davon ein Chat läuft oder wartet.
    fn idle_chat_roots(
        &self,
        scope: &ProjectScope,
        part: &harw_memory::PartId,
    ) -> Result<Vec<PathBuf>, Stop> {
        let part = SessionPart::parse(part.as_str()).map_err(|_| Stop::Unavailable)?;
        let roots = self.session_roots(scope).ok_or(Stop::Unavailable)?;
        for root in &roots {
            check_part_chats_idle(root, &part).map_err(|error| match error {
                SessionStoreError::LeaseHeld { .. } | SessionStoreError::LockContended { .. } => {
                    Stop::Refused(HostError::Busy(BUSY_PART_CHATS.to_owned()))
                }
                _ => Stop::Unavailable,
            })?;
        }
        Ok(roots)
    }

    /// Führt ein beschlossenes Löschen zu Ende. Jeder Schritt ist wiederholbar. `chats`
    /// sind die Speicher, deren Chats des Teils mitgehen; ohne sie bleiben alle.
    fn finish_part_delete(
        scope: &ProjectScope,
        steps: &mut Steps<'_>,
        id: &ProjectId,
        part: &harw_memory::PartId,
        operation: &OperationId,
        chats: Option<&[PathBuf]>,
    ) -> Result<ProjectRecord, Stop> {
        let (home, principal) = (&scope.home, &scope.principal);
        let store = scope.part_store();
        let project = harw_memory::ProjectId::parse(id.as_str()).map_err(|_| Stop::Uncertain)?;
        steps.run(|| store.begin_delete(part, &project))?;
        // Wie `harw project memory delete`: Die Aufträge enden, bevor ihr Speicher
        // verschwindet.
        steps.run(|| stop_part_jobs(&store.part_dir(part)))?;
        // Erst jetzt ist der Teil zu und kein neuer Chat mehr möglich.
        if let Some(roots) = chats {
            let sessions = SessionPart::parse(part.as_str()).map_err(|_| Stop::Uncertain)?;
            for root in roots {
                steps.run(|| delete_part_chats(root, &sessions))?;
            }
            // Erst wenn alle Speicher leer sind: ein Chat, den es noch gibt, hielte
            // freigegebenes Wissen sonst für eigenes.
            steps.run(|| Self::forget_part_reads(scope, roots, part, &sessions))?;
        }
        steps.run(|| store.finish_delete(part))?;
        steps.run(|| confirm_part_teardown(home, id, principal, operation))?;
        steps.run(|| finish_delete(home, id, principal, operation, &scope.part_base))
    }

    /// Entfernt, was das Profil über gelesene Freigaben der gelöschten Chats von `part`
    /// festhält, auch für Chats, die der Host nicht kennt. `part.v1` behält die Liste
    /// seiner Chats.
    fn forget_part_reads(
        scope: &ProjectScope,
        roots: &[PathBuf],
        part: &harw_memory::PartId,
        sessions: &SessionPart,
    ) -> Result<(), StepError> {
        let record = scope.part_store().load(part)?.ok_or(StepError::Other)?;
        for id in record.bound_sessions() {
            let id = SessionId::from_str(id.as_str());
            let bound = roots.iter().any(
                |root| matches!(session_part(root, &id), Ok(Some(bound)) if bound == *sessions),
            );
            if bound {
                harw_runtime::project_memory::remove_released_reads(&scope.part_base, &id)
                    .map_err(|_| StepError::Other)?;
            }
        }
        Ok(())
    }

    /// Legt `part.v1` an, falls die UIA ihren Teil nie benutzt hat: ohne ihn bliebe das
    /// Löschen offen. Einen gelöschten Teil nimmt der Aufruf nicht wieder in Betrieb.
    fn ensure_part(
        scope: &ProjectScope,
        steps: &mut Steps<'_>,
        id: &ProjectId,
        part: &harw_memory::PartId,
    ) -> Result<(), Stop> {
        let store = scope.part_store();
        let project = harw_memory::ProjectId::parse(id.as_str()).map_err(|_| Stop::Unavailable)?;
        match store.load(part) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => steps.run(|| store.create(part, &project)).map(|_| ()),
            Err(_) => Err(Stop::Unavailable),
        }
    }

    /// Setzt beim Start unterbrochene Ordnerwechsel und eigene Löschungen fort. Eine
    /// offene Anlage bleibt gesperrt, bis ihre Anfrage wiederholt wird.
    pub fn resume_project_memory(&self) {
        let Some(scope) = &self.memory else {
            return;
        };
        let _changes = scope.lock();
        let Ok(pending) = pending_operations(&scope.home) else {
            return;
        };
        // Ohne die Einträge ist nicht prüfbar, ob ein Teil einer gehosteten UIA mitmüsste.
        let Ok(records) = scope.records() else {
            return;
        };
        let admitted = || -> Result<(), HostError> { Ok(()) };
        for work in pending {
            let mut steps = Steps::new(&admitted);
            // Was jetzt nicht gelingt, bleibt gesperrt und ist beim nächsten Start noch offen.
            let _: Result<ProjectRecord, Stop> = match work {
                PendingWork::Relink(work) if !has_hosted_part(&records, &work.project) => {
                    self.finish_move(scope, &mut steps, &work)
                }
                PendingWork::Delete {
                    project,
                    principal,
                    delete,
                } if principal == scope.principal => {
                    let part = harw_home::PartId::derive(&project, &principal);
                    harw_memory::PartId::parse(part.as_str())
                        .map_err(|_| Stop::Unavailable)
                        .and_then(|part| {
                            // Ist ein Speicher nicht bestimmbar, bleibt das Löschen offen.
                            let chats = delete
                                .include_chats
                                .then(|| self.session_roots(scope).ok_or(Stop::Unavailable))
                                .transpose()?;
                            Self::ensure_part(scope, &mut steps, &project, &part)?;
                            Self::finish_part_delete(
                                scope,
                                &mut steps,
                                &project,
                                &part,
                                &delete.operation,
                                chats.as_deref(),
                            )
                        })
                }
                _ => continue,
            };
        }
    }
}

impl ProjectMemoryAuthority for FolderProfileIndex {
    fn create(
        &self,
        params: &wire::ProjectCreateParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectCreateResult>, HostError> {
        let scope = self.scope()?;
        // Erst sperren, dann lesen: sonst fehlt einer Wiederholung, was die erste Anfrage
        // gerade noch angelegt hat.
        let mut requests = scope.lock();
        let (None, Ok(records)) = (&params.instance_id, scope.records()) else {
            return Ok(ProjectMemoryOutcome::Done(refused(
                ProjectCreateRefusal::Unavailable,
            )));
        };
        match params.memory {
            wire::ProjectMemoryChoice::Normal => self
                .create_ordinary(scope, &mut requests, &records, params, admitted)
                .map(ProjectMemoryOutcome::Done),
            wire::ProjectMemoryChoice::Isolated => {
                self.create_isolated(scope, &requests, &records, params, confirmed, admitted)
            }
        }
    }

    fn view(&self, target: &wire::ProjectMemoryTarget) -> Result<ProjectMemoryView, HostError> {
        let (scope, known) = self.read_target(target)?;
        Ok(Self::view_of(scope, &known))
    }

    fn sources(
        &self,
        target: &wire::ProjectMemoryTarget,
    ) -> Result<wire::ProjectMemorySourcesResult, HostError> {
        let (scope, known) = self.read_target(target)?;
        let released =
            released_sources(&scope.home, &scope.principal).map_err(|_| registry_unreadable())?;
        let own = known.record.as_ref().map(|record| &record.id);
        Ok(wire::ProjectMemorySourcesResult {
            sources: released
                .into_iter()
                .filter(|source| own != Some(&source.id))
                .filter_map(|source| {
                    let id = wire_project(&source.id)?;
                    Some(wire::ProjectMemorySource {
                        label: wire_label(&source.name, id.as_str()),
                        release_epoch: wire_epoch(source.epoch)?,
                        project_id: id,
                    })
                })
                .collect(),
        })
    }

    fn update(
        &self,
        params: &wire::ProjectMemoryUpdateParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
        let scope = self.scope()?;
        let _changes = scope.lock();
        let Some((known, released)) =
            self.change_target(scope, &params.target)?
                .and_then(|known| {
                    let released = released_sources(&scope.home, &scope.principal).ok()?;
                    Some((known, released))
                })
        else {
            return change_outcome(Err(Stop::Unavailable));
        };
        if let Some(stop) =
            stale_target(&known, params.project_id.as_ref(), params.expected_revision)
        {
            return change_outcome(Err(stop));
        }

        let switches = PolicyChange {
            read_general: params.read_general,
            include_unknown_origin: params.include_unknown_origin,
            read_projects: params.read_projects,
            released: params.released,
        };
        let isolated = known
            .record
            .as_ref()
            .is_some_and(ProjectRecord::is_isolated);
        if !isolated && switches != PolicyChange::default() {
            return Err(HostError::Protocol(
                "an ordinary project has no memory switches".into(),
            ));
        }
        let usable = match &known.record {
            Some(record) => match scope.state_of(record) {
                ProjectMemoryState::Isolated => isolated,
                ProjectMemoryState::Ordinary => !isolated,
                _ => false,
            },
            None => true,
        };
        if known.locked || !usable {
            return change_outcome(Err(Stop::Unavailable));
        }
        let policy = known.record.as_ref().map_or_else(
            || harw_home::UiaPolicy::new(scope.principal.clone()),
            |record| record.effective_policy(&scope.principal),
        );
        if params.include_unknown_origin == Some(true)
            && !params.read_general.unwrap_or(policy.read_general)
        {
            return Err(HostError::Protocol(
                "entries of unknown origin need general memory".into(),
            ));
        }

        // Nur echte Änderungen, getrennt nach enger und weiter.
        let toward = |value: bool| PolicyChange {
            read_general: switches
                .read_general
                .filter(|new| *new == value && *new != policy.read_general),
            include_unknown_origin: switches
                .include_unknown_origin
                .filter(|new| *new == value && *new != policy.include_unknown_origin),
            read_projects: switches
                .read_projects
                .filter(|new| *new == value && *new != policy.read_projects),
            released: switches
                .released
                .filter(|new| *new == value && *new != policy.released),
        };
        let (narrower, wider) = (toward(false), toward(true));
        let wanted = params.sources.as_deref();
        let removed: Vec<&ProjectId> = policy
            .selected
            .iter()
            .map(|pin| &pin.project)
            .filter(|project| {
                wanted.is_some_and(|wanted| {
                    !wanted
                        .iter()
                        .any(|source| source.project_id.as_str() == project.as_str())
                })
            })
            .collect();
        let mut added: Vec<(ProjectId, u64)> = Vec::new();
        for source in wanted.unwrap_or_default() {
            let epoch = stored_epoch(source.release_epoch);
            let same = |project: &ProjectId| project.as_str() == source.project_id.as_str();
            if policy
                .selected
                .iter()
                .any(|pin| same(&pin.project) && pin.epoch == epoch)
            {
                continue;
            }
            // Genau die Freigabe, die der Besitzer gesehen hat, keine neuere.
            let Some(known) = released
                .iter()
                .find(|known| same(&known.id) && known.epoch == epoch)
            else {
                return change_outcome(Err(Stop::Unavailable));
            };
            added.push((known.id.clone(), epoch));
        }
        let none = PolicyChange::default();
        if narrower == none && wider == none && removed.is_empty() && added.is_empty() {
            return Err(HostError::Protocol("nothing to change".into()));
        }
        if (wider.widens(&policy) || !added.is_empty()) && !confirmed {
            return Ok(ProjectMemoryOutcome::ConfirmFirst);
        }

        let mut steps = Steps::new(admitted);
        change_outcome((|| {
            let (home, principal) = (&scope.home, &scope.principal);
            let mut record = match &known.record {
                Some(record) => record.clone(),
                None => {
                    let label = wire_label(&known.label, &known.key);
                    steps.run(|| register_ordinary(home, &known.root, &label))?
                }
            };
            let id = record.id.clone();
            // Erst enger, dann weiter: dazwischen gilt nie mehr als vorher oder nachher.
            if narrower != none {
                record =
                    steps.run(|| update_policy(home, &id, principal, record.revision, narrower))?;
            }
            for source in removed {
                record =
                    steps.run(|| deselect_source(home, &id, principal, record.revision, source))?;
            }
            if wider != none {
                record =
                    steps.run(|| update_policy(home, &id, principal, record.revision, wider))?;
            }
            for (source, epoch) in &added {
                record =
                    steps.run(|| select_source(home, &id, principal, record.revision, source))?;
                let pinned = record
                    .effective_policy(principal)
                    .selected
                    .iter()
                    .any(|pin| pin.project == *source && pin.epoch == *epoch);
                if !pinned {
                    // Seit der Bestätigung gibt es eine andere Freigabe.
                    steps.run(|| deselect_source(home, &id, principal, record.revision, source))?;
                    return Err(Stop::Uncertain);
                }
            }
            Ok(Self::view_of(
                scope,
                &KnownProject {
                    record: Some(record),
                    ..known
                },
            ))
        })())
    }

    fn relink(
        &self,
        params: &wire::ProjectMemoryRelinkParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
        let scope = self.scope()?;
        let _changes = scope.lock();
        let Ok(records) = scope.records() else {
            return change_outcome(Err(Stop::Unavailable));
        };
        let found = self
            .locked_folders(scope, &records)
            .into_iter()
            .find(|folder| {
                folder.key == params.project_key
                    && folder.project.as_str() == params.project_id.as_str()
            })
            .and_then(|folder| {
                let record = records.iter().find(|record| record.id == folder.project)?;
                Some((folder, record))
            });
        let Some((folder, record)) = found else {
            return change_outcome(Err(Stop::Unavailable));
        };
        if record.revision != params.expected_revision {
            return change_outcome(Err(Stop::Conflict(record.revision)));
        }
        let moved = params.decision == ProjectFolderDecision::Moved;
        // Teile einer gehosteten UIA kann dieser Host nicht vollständig nachziehen.
        if moved == folder.nested || (moved && has_hosted_part(&records, &record.id)) {
            return change_outcome(Err(Stop::Unavailable));
        }
        if !confirmed {
            return Ok(ProjectMemoryOutcome::ConfirmFirst);
        }

        let mut steps = Steps::new(admitted);
        let choice = match params.decision {
            ProjectFolderDecision::PartOf => NestedChoice::Belongs,
            ProjectFolderDecision::Separate => NestedChoice::Ordinary,
            ProjectFolderDecision::Moved => {
                return change_outcome(
                    self.move_project(scope, &records, record, &folder.root, &mut steps)
                        .map(|record| self.record_view(scope, record)),
                );
            }
        };
        change_outcome(
            steps
                .run(|| {
                    resolve_nested(
                        &scope.home,
                        &record.id,
                        params.expected_revision,
                        &folder.root,
                        choice,
                    )
                })
                .map(|record| {
                    // Der Ordner behält in der Antwort den Schlüssel der Anfrage.
                    Self::view_of(
                        scope,
                        &KnownProject {
                            key: params.project_key.clone(),
                            label: record.name.clone(),
                            root: folder.root.clone(),
                            record: Some(record),
                            locked: false,
                        },
                    )
                }),
        )
    }

    fn delete(
        &self,
        params: &wire::ProjectMemoryDeleteParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
        let scope = self.scope()?;
        let _changes = scope.lock();
        let Some(known) = self.change_target(scope, &params.target)? else {
            return change_outcome(Err(Stop::Unavailable));
        };
        if let Some(stop) = stale_target(&known, Some(&params.project_id), params.expected_revision)
        {
            return change_outcome(Err(stop));
        }
        let Some(record) = known
            .record
            .filter(|record| record.is_isolated() && !known.locked)
        else {
            return change_outcome(Err(Stop::Unavailable));
        };
        let part = record.part_id(&scope.principal);
        let active = record.effective_policy(&scope.principal).part_state == PartState::Active;
        if part.as_str() != params.part_id.as_str()
            || params.name != record.name
            || record.pending.is_some()
            || !active
        {
            return change_outcome(Err(Stop::Unavailable));
        }
        let Ok(part) = harw_memory::PartId::parse(part.as_str()) else {
            return change_outcome(Err(Stop::Unavailable));
        };
        // Vor der Rückfrage und noch einmal mit der Bestätigung, vor dem ersten Schritt.
        let chats = match params
            .delete_chats
            .then(|| self.idle_chat_roots(scope, &part))
            .transpose()
        {
            Ok(chats) => chats,
            Err(stop) => return change_outcome(Err(stop)),
        };
        if !confirmed {
            return Ok(ProjectMemoryOutcome::ConfirmFirst);
        }

        let mut steps = Steps::new(admitted);
        change_outcome((|| {
            Self::ensure_part(scope, &mut steps, &record.id, &part)?;
            let operation = steps.run(|| {
                begin_delete(
                    &scope.home,
                    &record.id,
                    &scope.principal,
                    params.expected_revision,
                    &params.name,
                    params.delete_chats,
                )
            })?;
            let deleted = Self::finish_part_delete(
                scope,
                &mut steps,
                &record.id,
                &part,
                &operation,
                chats.as_deref(),
            )?;
            Ok(self.record_view(scope, deleted))
        })())
    }

    fn reads_released(&self, id: &SessionId, source: &ProjectMemoryView) -> bool {
        let Some(part) = &source.part_id else {
            return false;
        };
        let (None, Ok(scope), Ok(own), Ok(part)) = (
            &source.instance_id,
            self.scope(),
            session_part(&self.sessions_root, id),
            part.as_str().parse::<harw_home::PartId>(),
        ) else {
            return true;
        };
        let root = own.map(|own| harw_home::project_parts_dir(&scope.part_base).join(own.as_str()));
        harw_runtime::project_memory::reads_released_part(
            &scope.part_base,
            root.as_deref(),
            id,
            &part,
        )
        .unwrap_or(true)
    }

    fn forget_released_reads(&self, id: &SessionId) -> Result<(), HostError> {
        harw_runtime::project_memory::remove_released_reads(&self.scope()?.part_base, id)
            .map_err(|_| HostError::Storage("released reads of a chat not removed".to_owned()))
    }
}

impl FolderProfileIndex {
    /// # Errors
    /// `NotFound` für einen unbekannten Schlüssel; gehostete UIAs verwaltet dieser Index
    /// nicht.
    fn read_target(
        &self,
        target: &wire::ProjectMemoryTarget,
    ) -> Result<(&ProjectScope, KnownProject), HostError> {
        let scope = self.scope()?;
        if target.instance_id.is_some() {
            return Err(HostError::Denied(
                "project memory of a hosted assistant is not available here".into(),
            ));
        }
        let records = scope.records().map_err(|_| registry_unreadable())?;
        let known = self
            .known_project(scope, &records, &target.project_key)?
            .ok_or(HostError::NotFound)?;
        Ok((scope, known))
    }

    /// Wie [`Self::read_target`]; `None` steht für jeden Grund, nichts zu ändern.
    fn change_target(
        &self,
        scope: &ProjectScope,
        target: &wire::ProjectMemoryTarget,
    ) -> Result<Option<KnownProject>, HostError> {
        match (&target.instance_id, scope.records()) {
            (None, Ok(records)) => self.known_project(scope, &records, &target.project_key),
            _ => Ok(None),
        }
    }

    fn move_project(
        &self,
        scope: &ProjectScope,
        records: &[ProjectRecord],
        record: &ProjectRecord,
        folder: &Path,
        steps: &mut Steps<'_>,
    ) -> Result<ProjectRecord, Stop> {
        let open = pending_relink(&scope.home, &record.id).map_err(|_| Stop::Unavailable)?;
        let work = match open.filter(|_| record.canonical_root == folder) {
            Some(work) => work,
            None => {
                let inventory = self.session_inventory(scope, records);
                steps.run(|| {
                    begin_relink(&scope.home, &record.id, record.revision, folder, &inventory)
                })?
            }
        };
        self.finish_move(scope, steps, &work)
    }
}

/// Beendet alle offenen Aufträge eines Teils. Aufträge von Kind-Agenten eines isolierten
/// Projekts stehen in dessen Teil, nicht im Speicher des Hosts.
fn stop_part_jobs(part_dir: &Path) -> Result<(), SessionStoreError> {
    match std::fs::symlink_metadata(part_dir.join("jobs")) {
        Ok(found) if found.is_dir() => {}
        // Hinter einem Symlink lägen Aufträge eines anderen Speichers. Den Eintrag selbst
        // entfernt das Löschen des Teils.
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let store = JobStore::new(part_dir);
    let mut query = JobListQuery::default();
    loop {
        let page = store.list(&query)?;
        for job in &page.jobs {
            let request = CancelRequest {
                cancelled_at: jiff::Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "local-host".to_owned(),
                },
                reason: "project memory deleted".to_owned(),
            };
            match store.cancel_or_deny_blocked(&job.job.id, &request) {
                // Ein schon beendeter Auftrag lässt sich nicht mehr abbrechen.
                Ok(_)
                | Err(
                    SessionStoreError::JobNotCancellable { .. }
                    | SessionStoreError::JobNotFound { .. },
                ) => {}
                Err(error) => return Err(error),
            }
        }
        match page.next_cursor {
            Some(cursor) => query.cursor = Some(cursor),
            None => return Ok(()),
        }
    }
}

/// Prüft Projekt und Revision einer Änderung gegen den aktuellen Stand.
fn stale_target(
    known: &KnownProject,
    project: Option<&wire::ProjectId>,
    expected_revision: u64,
) -> Option<Stop> {
    match (&known.record, project) {
        (Some(record), Some(project)) if record.id.as_str() != project.as_str() => {
            Some(Stop::Unavailable)
        }
        (Some(record), _) => {
            (record.revision != expected_revision).then_some(Stop::Conflict(record.revision))
        }
        (None, _) => (expected_revision != 0).then_some(Stop::Unavailable),
    }
}

fn has_hosted_part(records: &[ProjectRecord], project: &ProjectId) -> bool {
    records
        .iter()
        .filter(|record| record.id == *project)
        .flat_map(|record| &record.policies)
        .any(|policy| matches!(policy.principal, UiaPrincipal::Hosted { .. }))
}

fn created_by<'a>(records: &'a [ProjectRecord], request: &str) -> Option<&'a ProjectRecord> {
    records
        .iter()
        .find(|record| record.created_by_request.as_deref() == Some(request))
}

fn created(memory: ProjectMemoryView) -> ProjectCreateResult {
    ProjectCreateResult::Created {
        memory: Box::new(memory),
        session_id: None,
    }
}

fn refused(reason: ProjectCreateRefusal) -> ProjectCreateResult {
    ProjectCreateResult::Refused {
        reason,
        existing: None,
    }
}

pub(super) fn denied() -> HostError {
    HostError::Denied(DENIED_PROJECT_MEMORY.into())
}

fn registry_unreadable() -> HostError {
    HostError::Storage("project registry unreadable".to_owned())
}

fn wire_project(id: &ProjectId) -> Option<wire::ProjectId> {
    wire::ProjectId::parse(id.as_str()).ok()
}

/// Freigaben zählen in der Registry ab null, auf der Leitung ab eins.
fn wire_epoch(stored: u64) -> Option<NonZeroU64> {
    stored.checked_add(1).and_then(NonZeroU64::new)
}

fn stored_epoch(wire: NonZeroU64) -> u64 {
    wire.get() - 1
}

/// `label`, wenn die Leitung ihn annimmt, sonst `fallback`.
fn wire_label(label: &str, fallback: &str) -> String {
    let valid = (1..=256).contains(&label.len()) && !label.chars().any(char::is_control);
    let text = if valid { label } else { fallback };
    text.to_owned()
}

/// Ordnername für ein neues Projekt: `a-z0-9`, alles andere wird zu einem `-`.
fn folder_slug(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(MAX_SLUG);
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        let digest = harw_types::ContentDigest::of(name.as_bytes());
        let hex: String = digest
            .as_bytes()
            .iter()
            .take(4)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        return format!("project-{hex}");
    }
    slug.to_owned()
}

/// Name des Ordners `root`, ersatzweise sein Schlüssel.
fn folder_label(root: &Path, key: &str) -> String {
    root.file_name().map_or_else(
        || key.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Legt `folder` neu an, samt fehlendem Projektordner, und gibt den kanonischen Pfad
/// zurück. `None`, wenn das nicht ging oder der Ordner schon da war.
fn make_folder(folder: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(folder.parent()?).ok()?;
    std::fs::create_dir(folder).ok()?;
    let canonical = std::fs::canonicalize(folder).ok();
    if canonical.is_none() {
        let _ = std::fs::remove_dir(folder);
    }
    canonical
}

/// Ob `folder` die Marke eines isolierten Projekts trägt oder das nicht auszuschließen ist.
fn may_be_marked(folder: &Path) -> bool {
    let marker = folder
        .join(harw_home::project_dir_name())
        .join("state")
        .join("project-id");
    !std::fs::symlink_metadata(marker)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Echte Ordner direkt in `parent`, begrenzt.
fn subfolders(parent: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .take(MAX_FOLDER_ENTRIES)
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

/// Sessions in `root`, gewöhnliche oder die eines Teils, auch solche, die bisher nur einen
/// Sidecar haben. `None`, wenn eine Zuordnung nicht prüfbar ist.
fn recorded_sessions(root: &Path, part: Option<&SessionPart>) -> Option<HashSet<SessionId>> {
    let mut sessions: HashSet<SessionId> = list_sessions(root, part).ok()?.into_iter().collect();
    let directory = match part {
        None => root.to_path_buf(),
        Some(part) => match part_sessions_root(root, part).ok()? {
            Some(directory) => directory,
            None => return Some(sessions),
        },
    };
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(sessions),
        Err(_) => return None,
    };
    for entry in entries {
        let name = entry.ok()?.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(META_SUFFIX))
        else {
            continue;
        };
        let id = SessionId::from_str(id);
        if part.is_some() && session_part(root, &id).ok()?.as_ref() != part {
            return None;
        }
        sessions.insert(id);
    }
    Some(sessions)
}

#[cfg(test)]
mod part_delete_tests {
    use std::cell::Cell;

    use harw_tools::serde_json::{self, json};
    use harw_types::WorkId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Ein isoliertes Projekt mit angelegtem Teil und einem gebundenen Chat.
    struct Garden {
        _dir: tempfile::TempDir,
        scope: ProjectScope,
        record: ProjectRecord,
        part: harw_memory::PartId,
        sessions: PathBuf,
        chat: SessionId,
    }

    impl Garden {
        fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let user = std::fs::canonicalize(dir.path())?.join("user");
            let home = user.join(".harw");
            std::fs::create_dir_all(home.join("profiles/default"))?;
            let scope = ProjectScope::open(&home).ok_or("scope missing")?;
            let folder = user.join("projects/garden");
            std::fs::create_dir_all(&folder)?;
            let request = CreateIsolated {
                folder,
                name: "Garden".to_owned(),
                request_id: "request-garden".to_owned(),
                principal: scope.principal.clone(),
                read_general: false,
                include_unknown_origin: false,
                read_projects: false,
                released: false,
                part_base: scope.part_base.clone(),
            };
            let begun = begin_create(&home, &request, &SessionInventory::complete(Vec::new()))?;
            let Some(PendingOperation::Create { operation, .. }) = &begun.pending else {
                return Err("open creation missing".into());
            };
            prepare_create(&home, &begun.id, operation)?;
            let record = activate_create(&home, &begun.id, operation)?;
            let part = harw_memory::PartId::parse(record.part_id(&scope.principal).as_str())?;
            let store = scope.part_store();
            store.create(&part, &harw_memory::ProjectId::parse(record.id.as_str())?)?;

            let sessions = scope.part_base.join("sessions");
            let chat = SessionId::from_str("chat");
            store.bind_session(&part, chat.as_str())?;
            harw_session_store::bind_session(
                &sessions,
                &chat,
                &SessionPart::parse(part.as_str())?,
            )?;
            Ok(Self {
                _dir: dir,
                scope,
                record,
                part,
                sessions,
                chat,
            })
        }

        fn part_dir(&self) -> PathBuf {
            self.scope.part_store().part_dir(&self.part)
        }

        /// Was das Profil über gelesene Freigaben von `id` festhält.
        fn reads_of(&self, id: &str) -> PathBuf {
            self.scope
                .part_base
                .join("state/released-reads")
                .join(format!("{id}.json"))
        }

        /// Beschließt das Löschen und führt es zu Ende.
        fn delete(
            &self,
            chats: Option<&[PathBuf]>,
            admitted: Admitted<'_>,
        ) -> TestResult<ProjectRecord> {
            let operation = begin_delete(
                &self.scope.home,
                &self.record.id,
                &self.scope.principal,
                self.record.revision,
                &self.record.name,
                chats.is_some(),
            )?;
            FolderProfileIndex::finish_part_delete(
                &self.scope,
                &mut Steps::new(admitted),
                &self.record.id,
                &self.part,
                &operation,
                chats,
            )
            .map_err(|_| "the deletion stopped".into())
        }
    }

    /// Ein wartender Auftrag in `store`. Seine Typen sind hier nicht benennbar.
    fn add_job(store: &JobStore, id: &WorkId) -> TestResult {
        let now = jiff::Timestamp::now();
        store.admit(&serde_json::from_value(json!({
            "job": {
                "id": id.as_str(),
                "kind": "dream",
                "state": "ready",
                "budget": { "max_tokens": null, "max_wall": null, "max_tool_calls": null },
                "usage": { "tokens": 0, "wall": "PT0S", "tool_calls": 0 },
                "retry": {
                    "max_attempts": 1,
                    "base_delay": "PT1S",
                    "factor": 2.0,
                    "max_delay": "PT1S",
                },
                "attempts": 0,
                "created_at": now,
                "updated_at": now,
            },
            "scope": {
                "tenant": "tenant",
                "workspace": "workspace",
                "submitter": { "kind": "operator", "id": "test" },
            },
            "input": {},
            "submitted_at": now,
            "not_before": now,
            "lease": null,
            "lease_epoch": 0,
            "completion": null,
            "cancellation": null,
            "revision": 0,
        }))?)?;
        Ok(())
    }

    #[test]
    fn jobs_end_before_the_content_of_their_part_goes() -> TestResult {
        for delete_chats in [true, false] {
            let garden = Garden::new()?;
            let jobs = JobStore::new(&garden.part_dir());
            let id = WorkId::from_str("job");
            add_job(&jobs, &id)?;
            let (own, other) = (
                garden.reads_of(garden.chat.as_str()),
                garden.reads_of("other"),
            );
            std::fs::create_dir_all(own.parent().ok_or("no directory")?)?;
            std::fs::write(&own, b"own")?;
            std::fs::write(&other, b"other")?;

            // Vor einem späteren Schritt ist der Auftrag beendet und noch lesbar.
            let stopped = Cell::new(false);
            let admitted = || -> Result<(), HostError> {
                if !stopped.get() {
                    stopped.set(jobs.get(&id).is_ok_and(|job| job.cancellation.is_some()));
                }
                Ok(())
            };
            let roots = [garden.sessions.clone()];
            let deleted = garden.delete(delete_chats.then_some(roots.as_slice()), &admitted)?;
            assert!(
                deleted.effective_policy(&garden.scope.principal).part_state == PartState::Deleted
            );
            assert!(stopped.get());
            assert!(!garden.part_dir().join("jobs").exists());
            // Ein behaltener Chat weiß weiter, was er gelesen hat.
            assert_eq!(own.exists(), !delete_chats);
            assert!(other.is_file());
        }
        Ok(())
    }

    #[test]
    fn only_the_jobs_of_the_part_itself_are_stopped() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (part, other) = (dir.path().join("part"), dir.path().join("other"));
        std::fs::create_dir_all(&part)?;
        stop_part_jobs(&part)?;
        assert!(!part.join("jobs").exists());

        let id = WorkId::from_str("job");
        let foreign = JobStore::new(&other);
        add_job(&foreign, &id)?;
        std::os::unix::fs::symlink(other.join("jobs"), part.join("jobs"))?;
        stop_part_jobs(&part)?;
        assert!(foreign.get(&id)?.cancellation.is_none());

        for _ in 0..2 {
            stop_part_jobs(&other)?;
            assert!(foreign.get(&id)?.cancellation.is_some());
        }
        Ok(())
    }

    #[test]
    fn what_cannot_be_checked_counts_as_read() -> TestResult {
        let garden = Garden::new()?;
        let home = &garden.scope.home;
        let projects = home.join("projects");
        std::fs::create_dir_all(&projects)?;
        let index = FolderProfileIndex::new(garden.sessions.clone(), projects.clone());
        let known = FolderProfileIndex {
            memory: ProjectScope::open(home),
            ..FolderProfileIndex::new(garden.sessions.clone(), projects)
        };
        let mut view = known.record_view(&garden.scope, garden.record.clone());
        let chat = SessionId::from_str("shop");
        assert!(!known.reads_released(&chat, &view));
        // Ohne Kenntnis des Homes ist nichts prüfbar.
        assert!(index.reads_released(&chat, &view));
        assert!(index.forget_released_reads(&chat).is_err());

        let shop = harw_memory::ProjectId::parse(&"3".repeat(32))?;
        garden
            .scope
            .part_store()
            .record_reader(&garden.part, chat.as_str(), &shop)?;
        assert!(known.reads_released(&chat, &view));

        let own = garden.reads_of("new");
        std::fs::create_dir_all(own.parent().ok_or("no directory")?)?;
        std::fs::write(&own, b"{}")?;
        let new = SessionId::from_str("new");
        assert!(known.reads_released(&new, &view));
        known.forget_released_reads(&new)?;
        assert!(!own.exists() && !known.reads_released(&new, &view));

        // Ein gewöhnliches Projekt hat keine Leser.
        view.part_id = None;
        assert!(!known.reads_released(&chat, &view));
        Ok(())
    }
}
