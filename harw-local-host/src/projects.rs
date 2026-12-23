//! Ordner-basierter Projekt-Index des lokalen Hosts (Android-App ohne Profil-Store).
//!
//! Projekte sind Ordner unter `<projects_root>/<slug>`; der Projektschluessel ist der Slug.
//! Sessions stammen aus den Metas des Transcript-Verzeichnisses des Hosts. Ohne
//! Projektordner ([`FolderProfileIndex::sessions_only`]) schreibt der Index nie.
//!
//! # Projekte mit eigenem Gedaechtnis
//! [`FolderProfileIndex::with_project_memory`] bietet sie nur an, wenn der Host seine
//! Sessions im Speicher des Profils fuehrt: dort bindet die Montage einen Chat an seinen
//! Teil. Ein solches Projekt traegt den Schluessel der Registry (`<name>-<12 hex>`) und
//! erscheint nur in den Methoden mit `isolated` im Namen. Die gewoehnlichen Methoden zeigen
//! und oeffnen weder dieses Projekt noch einen gesperrten Ordner, auch wenn der Index das
//! Home nicht kennt; dann genuegt die Marke im Ordner.
//!
//! # Schreiben
//! Der Index legt einen neuen Projektordner an (`resolve_project`), bindet neue Sessions
//! isolierter Projekte (`bind_new_session`, `bind_fork`) und aendert Projekte nur ueber
//! [`ProjectMemoryAuthority`] und [`FolderProfileIndex::resume_project_memory`].

mod memory;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harw_protocol::project_memory::ProjectMemoryBadge;
use harw_protocol::session_wire::{PageParams, ProjectSummary, ProjectsParams};
use harw_session_host::HostError;
use harw_session_host::index::{
    ProfileIndex, ProfilePage, ProfileRow, ProfileSessionSelection, ProjectMemoryAuthority,
    ProjectPage, ResolvedProject, ThreadOrigin, decode_cursor, encode_cursor,
};
use harw_session_store::{TranscriptStore, meta, session_part};
use harw_types::SessionId;
use jiff::Timestamp;

pub(crate) use memory::lacks_profile_store;
use memory::{ProjectScope, denied};

const JSONL_SUFFIX: &str = ".jsonl";
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const NO_PROJECT_LABEL: &str = "Ohne Projekt";

/// Projekt-Index ueber `<projects_root>` und dem Transcript-Verzeichnis des Hosts.
pub struct FolderProfileIndex {
    sessions_root: PathBuf,
    /// `None` = dieser Host kennt keine Projekte.
    projects_root: Option<PathBuf>,
    /// Ohne Projekte der einzige Ordner, in dem eine Session laufen darf.
    workspace: Option<PathBuf>,
    /// `None` = keine Projekte mit eigenem Gedaechtnis.
    memory: Option<ProjectScope>,
}

/// Nennt weder Profil noch Projekt oder Teil.
impl std::fmt::Debug for FolderProfileIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FolderProfileIndex")
            .field("sessions_root", &self.sessions_root)
            .field("projects_root", &self.projects_root)
            .field("workspace", &self.workspace)
            .field("project_memory", &self.memory.is_some())
            .finish()
    }
}

impl FolderProfileIndex {
    /// Index ueber `sessions_root` (Transcripte) und `projects_root` (Projektordner).
    #[must_use]
    pub fn new(sessions_root: PathBuf, projects_root: PathBuf) -> Self {
        Self {
            sessions_root,
            projects_root: Some(projects_root),
            workspace: None,
            memory: None,
        }
    }

    /// Bietet Projekte mit eigenem Gedaechtnis fuer das aktive Profil von `home` an, wenn
    /// `sessions_root` der eingestellte Session-Speicher dieses Profils ist. Sonst, bei
    /// unlesbarer Konfiguration und ohne Projektordner bleibt der Index ohne sie.
    #[must_use]
    pub fn with_project_memory(mut self, home: &Path) -> Self {
        self.memory = if self.projects_root.is_some() {
            ProjectScope::open(home).filter(|scope| scope.stores_sessions_in(&self.sessions_root))
        } else {
            None
        };
        self
    }

    /// Index nur ueber `sessions_root`: keine Projekte und kein neuer Ordner.
    /// Eine Session, die einen Ordner nennt, laeuft nur in `workspace`.
    #[must_use]
    pub fn sessions_only(sessions_root: PathBuf, workspace: PathBuf) -> Self {
        Self {
            sessions_root,
            projects_root: None,
            workspace: Some(workspace),
            memory: None,
        }
    }

    fn canonical_projects_root(&self) -> Option<PathBuf> {
        std::fs::canonicalize(self.projects_root.as_deref()?).ok()
    }

    fn rows(
        &self,
        include_archived: bool,
        selection: ProfileSessionSelection,
    ) -> Result<Vec<ProfileRow>, HostError> {
        let dir = match std::fs::read_dir(&self.sessions_root) {
            Ok(dir) => dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(HostError::Storage("sessions root unreadable".to_owned())),
        };
        let mut rows = Vec::new();
        for item in dir.flatten() {
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(stem) = name.strip_suffix(JSONL_SUFFIX) else {
                continue;
            };
            if stem.is_empty() || name.contains(".corrupt-") || !is_plain_component(stem) {
                continue;
            }
            let id = SessionId::from_str(stem);
            if let Some(row) = self.build_row(&id, &item.path()) {
                if (include_archived || !row.archived) && selection.allows(&row) {
                    rows.push(row);
                }
            }
        }
        Ok(rows)
    }

    fn build_row(&self, id: &SessionId, jsonl: &Path) -> Option<ProfileRow> {
        let md = std::fs::symlink_metadata(jsonl).ok()?;
        if !md.file_type().is_file() {
            return None;
        }
        let transcripts = TranscriptStore::new(&self.sessions_root);
        // Metadata follows the binding of the session, so the file must do so too.
        if transcripts.transcript_path(id).ok()? != jsonl {
            return None;
        }
        // Do not decode internal prompts to derive row titles.
        match transcripts.catalog_session_purpose(id).ok()? {
            Some(purpose) => {
                let archived = meta::load(&self.sessions_root, id)
                    .ok()
                    .flatten()
                    .is_some_and(|saved| saved.archived);
                let updated_at = Timestamp::try_from(md.modified().ok()?).ok()?;
                return ProfileRow::system_metadata(id.clone(), updated_at, archived, purpose);
            }
            None => {}
        }
        let session_meta = meta::peek(&self.sessions_root, id).ok()?;
        if session_meta.turns == 0 && session_meta.first_user_message.is_none() {
            return None;
        }
        let mut updated_at =
            Timestamp::try_from(md.modified().ok()?).unwrap_or(session_meta.last_opened_at);
        updated_at = updated_at.max(session_meta.last_opened_at);
        if let Some(activity) = session_meta.last_activity_at {
            updated_at = updated_at.max(activity);
        }
        let project_key = session_meta
            .project_key
            .clone()
            .filter(|key| !key.is_empty());
        Some(ProfileRow {
            session_id: id.clone(),
            title: session_meta.display_title(),
            stored_title: (session_meta.title_source != harw_session_store::TitleSource::Fallback)
                .then(|| session_meta.title.clone())
                .flatten(),
            project_label: project_key.clone(),
            project_key,
            updated_at,
            turns: session_meta.turns,
            first_message: session_meta.first_user_message.clone(),
            origin: ThreadOrigin::Gateway,
            last_origin: session_meta.last_origin,
            archived: session_meta.archived,
        })
    }

    /// Gewoehnliche Projektordner (Slug -> kanonischer Pfad), nur echte Ordner.
    fn folders(&self) -> BTreeMap<String, PathBuf> {
        let mut out = BTreeMap::new();
        let Some(root) = self.canonical_projects_root() else {
            return out;
        };
        let Ok(dir) = std::fs::read_dir(&root) else {
            return out;
        };
        for item in dir.flatten() {
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_safe_slug(&name) {
                continue;
            }
            if let Ok(md) = std::fs::symlink_metadata(item.path())
                && md.file_type().is_dir()
                && let Ok(canonical) = std::fs::canonicalize(item.path())
                && self.ordinary_folder(&canonical)
            {
                out.insert(name, canonical);
            }
        }
        out
    }

    /// Gewoehnliche Projekte, auch ohne Session, noch ungefiltert.
    fn ordinary_projects(&self) -> Result<Vec<ProjectSummary>, HostError> {
        struct Group {
            count: u32,
            last: Timestamp,
        }
        let mut groups: BTreeMap<String, Group> = BTreeMap::new();
        for row in self.rows(false, ProfileSessionSelection::Ordinary)? {
            let key = row.project_key.clone().unwrap_or_default();
            let group = groups.entry(key).or_insert(Group {
                count: 0,
                last: row.updated_at,
            });
            group.count = group.count.saturating_add(1);
            group.last = group.last.max(row.updated_at);
        }
        let mut summaries: Vec<ProjectSummary> = Vec::new();
        for (slug, root) in self.folders() {
            let group = groups.remove(&slug);
            summaries.push(ProjectSummary {
                label: slug.clone(),
                project_key: slug,
                path_hint: None,
                session_count: group.as_ref().map_or(0, |g| g.count),
                last_activity: group.map_or_else(|| folder_time(&root), |g| g.last),
                active_count: 0,
                memory: None,
            });
        }
        // Sessions ohne (oder mit nicht mehr vorhandenem) Projekt.
        for (key, group) in groups {
            summaries.push(ProjectSummary {
                label: if key.is_empty() {
                    NO_PROJECT_LABEL.to_owned()
                } else {
                    key.clone()
                },
                project_key: key,
                path_hint: None,
                session_count: group.count,
                last_activity: group.last,
                active_count: 0,
                memory: None,
            });
        }
        Ok(summaries)
    }
}

impl ProfileIndex for FolderProfileIndex {
    fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    fn supports_dream_session_rows(&self) -> bool {
        true
    }

    fn supports_system_session_rows(&self) -> bool {
        true
    }

    fn projects(&self, params: &ProjectsParams) -> Result<ProjectPage, HostError> {
        project_page(self.ordinary_projects()?, params)
    }

    fn page(&self, params: &PageParams) -> Result<ProfilePage, HostError> {
        let selection = ProfileSessionSelection::from_page(params)?;
        row_page(self.rows(params.include_archived, selection)?, params)
    }

    fn row(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError> {
        if !is_plain_component(id.as_str()) {
            return Ok(None);
        }
        let jsonl = self
            .sessions_root
            .join(format!("{}{JSONL_SUFFIX}", id.as_str()));
        Ok(self.build_row(id, &jsonl).filter(|row| !row.is_system()))
    }

    fn newest(&self, limit: usize) -> Result<Vec<ProfileRow>, HostError> {
        let mut rows = self.rows(false, ProfileSessionSelection::Ordinary)?;
        sort_rows(&mut rows);
        rows.truncate(limit);
        Ok(rows)
    }

    fn resolve_project(&self, project_key: &str) -> Result<Option<ResolvedProject>, HostError> {
        if !is_safe_slug(project_key) || self.is_isolated_key(project_key) {
            return Ok(None);
        }
        let Some(root) = self.projects_root.as_deref() else {
            return Ok(None);
        };
        // Der Projektordner wird bei Bedarf angelegt (neues Projekt).
        if std::fs::create_dir_all(root).is_err() {
            return Ok(None);
        }
        let Some(parent) = self.canonical_projects_root() else {
            return Ok(None);
        };
        let target = parent.join(project_key);
        let mut made = false;
        match std::fs::symlink_metadata(&target) {
            Ok(found) if found.file_type().is_dir() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Vielleicht der alte Schluessel eines isolierten Projekts.
                if has_registry_form(project_key) || std::fs::create_dir(&target).is_err() {
                    return Ok(None);
                }
                made = true;
            }
            Err(_) => return Ok(None),
        }
        let Ok(canonical) = std::fs::canonicalize(&target) else {
            return Ok(None);
        };
        if canonical.parent() != Some(parent.as_path()) {
            return Ok(None);
        }
        if !self.ordinary_folder(&canonical) {
            if made {
                // Der Name gehoert zu einem isolierten Projekt, dessen Ordner fehlt.
                let _ = std::fs::remove_dir(&canonical);
            }
            return Ok(None);
        }
        Ok(Some(ResolvedProject {
            project_key: project_key.to_owned(),
            label: project_key.to_owned(),
            project_root: canonical,
        }))
    }

    fn supports_existing_project_assignment(&self) -> bool {
        self.projects_root.is_some()
    }

    fn resolve_existing_project(
        &self,
        project_key: &str,
    ) -> Result<Option<ResolvedProject>, HostError> {
        if !is_safe_slug(project_key) {
            return Ok(None);
        }
        let Some(parent) = self.canonical_projects_root() else {
            return Ok(None);
        };
        let target = parent.join(project_key);
        if !std::fs::symlink_metadata(&target).is_ok_and(|md| md.file_type().is_dir()) {
            return Ok(None);
        }
        let Ok(canonical) = std::fs::canonicalize(&target) else {
            return Ok(None);
        };
        if canonical.parent() != Some(parent.as_path())
            || canonical != target
            || !canonical.is_dir()
            || !self.ordinary_folder(&canonical)
        {
            return Ok(None);
        }
        Ok(Some(ResolvedProject {
            project_key: project_key.to_owned(),
            label: project_key.to_owned(),
            project_root: canonical,
        }))
    }

    fn workdir(&self, id: &SessionId) -> Result<Option<PathBuf>, HostError> {
        if !is_plain_component(id.as_str()) {
            return Ok(None);
        }
        match session_part(&self.sessions_root, id) {
            Ok(None) => {}
            // Eine gebundene Session laeuft nur im Ordner ihres Projekts.
            Ok(Some(part)) => return Ok(self.part_workdir(id, &part)),
            Err(_) => return Ok(None),
        }
        let Ok(Some(session_meta)) = meta::load(&self.sessions_root, id) else {
            return Ok(None);
        };
        let Some(dir) = session_meta
            .project_root
            .clone()
            .or_else(|| session_meta.cwd.clone())
        else {
            return Ok(None);
        };
        let Ok(canonical) = std::fs::canonicalize(&dir) else {
            return Ok(None);
        };
        if !self.ordinary_folder(&canonical) {
            return Ok(None);
        }
        if let Some(workspace) = self.workspace.as_deref() {
            let pinned = canonical.is_dir()
                && std::fs::canonicalize(workspace).is_ok_and(|workspace| workspace == canonical);
            return Ok(pinned.then_some(canonical));
        }
        let Some(root) = self.canonical_projects_root() else {
            return Ok(None);
        };
        if canonical.is_dir() && canonical != root && canonical.starts_with(&root) {
            Ok(Some(canonical))
        } else {
            Ok(None)
        }
    }

    fn project_memory(&self) -> Option<&dyn ProjectMemoryAuthority> {
        self.memory
            .as_ref()
            .map(|_| self as &dyn ProjectMemoryAuthority)
    }

    fn projects_with_isolated(&self, params: &ProjectsParams) -> Result<ProjectPage, HostError> {
        let mut summaries = self.ordinary_projects()?;
        self.add_isolated(&mut summaries);
        project_page(summaries, params)
    }

    fn page_with_isolated(&self, params: &PageParams) -> Result<ProfilePage, HostError> {
        let selection = ProfileSessionSelection::from_page(params)?;
        let mut rows = self.rows(params.include_archived, selection)?;
        if selection != ProfileSessionSelection::SystemOnly {
            rows.extend(
                self.isolated_rows()
                    .into_iter()
                    .filter(|row| params.include_archived || !row.archived),
            );
        }
        row_page(rows, params)
    }

    fn row_with_isolated(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError> {
        if !is_plain_component(id.as_str()) {
            return Ok(None);
        }
        match session_part(&self.sessions_root, id) {
            Ok(None) => self.row(id),
            Ok(Some(part)) => Ok(self
                .own_project(&part)
                .and_then(|project| self.part_row(&project, id))),
            Err(_) => Ok(None),
        }
    }

    fn resolve_isolated_project(
        &self,
        project_key: &str,
    ) -> Result<Option<ResolvedProject>, HostError> {
        Ok(self
            .isolated_projects()
            .into_iter()
            .filter(|project| project.is_usable())
            .find_map(|project| {
                let (key, label) = project.name();
                (key == project_key).then(|| ResolvedProject {
                    project_key: key,
                    label,
                    project_root: project.record.canonical_root,
                })
            }))
    }

    /// Eine Bindung, die nicht lesbar ist oder zu keinem nutzbaren Projekt fuehrt, ist ein
    /// Fehler und nie eine gewoehnliche Session.
    fn session_badge(&self, id: &SessionId) -> Result<Option<ProjectMemoryBadge>, HostError> {
        match session_part(&self.sessions_root, id) {
            Ok(None) => Ok(self.reader_badge(id)),
            Ok(Some(part)) => self
                .own_project(&part)
                .map(|project| Some(project.badge))
                .ok_or_else(denied),
            Err(_) => Err(denied()),
        }
    }

    fn bind_new_session(&self, id: &SessionId, project: &ResolvedProject) -> Result<(), HostError> {
        if self.ordinary_folder(&project.project_root) {
            return Ok(());
        }
        self.bind_to_part(&project.project_root, None, id)
    }

    fn bind_fork(&self, source: &SessionId, new: &SessionId) -> Result<(), HostError> {
        self.check_fork_source(source)?;
        match session_part(&self.sessions_root, source) {
            Ok(None) => Ok(()),
            Ok(Some(part)) => {
                let folder = self.part_workdir(source, &part).ok_or_else(denied)?;
                self.bind_to_part(&folder, Some(&part), new)
            }
            Err(_) => Err(denied()),
        }
    }
}

/// Filtert, sortiert und blaettert die gesammelten Projekte.
fn project_page(
    mut summaries: Vec<ProjectSummary>,
    params: &ProjectsParams,
) -> Result<ProjectPage, HostError> {
    let query = params.query.as_deref().map(str::trim).unwrap_or_default();
    if !query.is_empty() {
        let needle = query.to_lowercase();
        summaries.retain(|summary| summary.label.to_lowercase().contains(&needle));
    }
    summaries.sort_by(|a, b| {
        b.last_activity
            .as_millisecond()
            .cmp(&a.last_activity.as_millisecond())
            .then_with(|| a.project_key.cmp(&b.project_key))
    });
    if let Some(cursor) = params.cursor.as_deref() {
        let (at, key) = decode_cursor(cursor)
            .ok_or_else(|| HostError::Protocol("invalid cursor".to_owned()))?;
        let cur_ms = at.as_millisecond();
        summaries.retain(|summary| {
            let ms = summary.last_activity.as_millisecond();
            ms < cur_ms || (ms == cur_ms && summary.project_key > key)
        });
    }
    let limit = clamp_limit(params.limit);
    let has_more = summaries.len() > limit;
    summaries.truncate(limit);
    let next_cursor = if has_more {
        summaries
            .last()
            .map(|last| encode_cursor(last.last_activity, &last.project_key))
    } else {
        None
    };
    Ok(ProjectPage {
        projects: summaries,
        next_cursor,
    })
}

/// Filtert, sortiert und blaettert die gesammelten Sessions.
fn row_page(mut rows: Vec<ProfileRow>, params: &PageParams) -> Result<ProfilePage, HostError> {
    if let Some(wanted) = params.project_key.as_deref() {
        if wanted.is_empty() {
            rows.retain(|row| row.project_key.is_none());
        } else {
            rows.retain(|row| row.project_key.as_deref() == Some(wanted));
        }
    }
    let query = params.query.as_deref().map(str::trim).unwrap_or_default();
    if !query.is_empty() {
        let needle = query.to_lowercase();
        rows.retain(|row| {
            row.title.to_lowercase().contains(&needle)
                || row
                    .first_message
                    .as_deref()
                    .is_some_and(|text| text.to_lowercase().contains(&needle))
        });
    }
    sort_rows(&mut rows);
    if let Some(cursor) = params.cursor.as_deref() {
        let (at, key) = decode_cursor(cursor)
            .ok_or_else(|| HostError::Protocol("invalid cursor".to_owned()))?;
        let cur_ms = at.as_millisecond();
        rows.retain(|row| {
            let ms = row.updated_at.as_millisecond();
            ms < cur_ms || (ms == cur_ms && row.session_id.as_str() < key.as_str())
        });
    }
    let limit = clamp_limit(params.limit);
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if has_more {
        rows.last()
            .map(|last| encode_cursor(last.updated_at, last.session_id.as_str()))
    } else {
        None
    };
    Ok(ProfilePage { rows, next_cursor })
}

fn folder_time(folder: &Path) -> Timestamp {
    std::fs::metadata(folder)
        .ok()
        .and_then(|md| md.modified().ok())
        .and_then(|time| Timestamp::try_from(time).ok())
        .unwrap_or(Timestamp::UNIX_EPOCH)
}

fn sort_rows(rows: &mut [ProfileRow]) {
    rows.sort_by(|a, b| {
        b.updated_at
            .as_millisecond()
            .cmp(&a.updated_at.as_millisecond())
            .then_with(|| b.session_id.as_str().cmp(a.session_id.as_str()))
    });
}

fn clamp_limit(limit: Option<u32>) -> usize {
    match limit {
        None | Some(0) => DEFAULT_LIMIT,
        Some(n) => usize::try_from(n).unwrap_or(MAX_LIMIT).min(MAX_LIMIT),
    }
}

fn is_plain_component(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains(['/', '\\', '\0'])
}

/// Ob `key` die Form eines Schluessels der Registry hat: `<name>-<12 hex>`.
fn has_registry_form(key: &str) -> bool {
    key.rsplit_once('-').is_some_and(|(name, hash)| {
        !name.is_empty()
            && hash.len() == 12
            && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Sicherer Projekt-Slug: 1..=40 Zeichen aus `a-z0-9-`, nicht mit `-` beginnend.
fn is_safe_slug(slug: &str) -> bool {
    (1..=40).contains(&slug.len())
        && !slug.starts_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use harw_session_store::SessionPurpose;
    use harw_types::ThreadRef;

    use super::*;

    #[test]
    fn embedded_dream_metadata_is_opt_in_only() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let id = SessionId::from_str("embedded-dream");
        let directory = root.path().join("sessions");
        TranscriptStore::new(&directory).ensure_session_purpose(
            &id,
            &ThreadRef::from_str("gateway-dream:embedded-dream"),
            SessionPurpose::Dream,
        )?;
        let index = FolderProfileIndex::new(directory, root.path().join("projects"));
        assert!(index.page(&PageParams::default())?.rows.is_empty());
        assert!(index.newest(100)?.is_empty());
        assert!(index.row(&id)?.is_none());
        assert!(
            index
                .projects(&ProjectsParams::default())?
                .projects
                .is_empty()
        );
        let rows = index
            .page(&PageParams {
                include_dreams: true,
                ..PageParams::default()
            })?
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, id);
        assert!(rows[0].is_dream() && rows[0].first_message.is_none());
        let system = index
            .page(&PageParams {
                include_system: true,
                ..PageParams::default()
            })?
            .rows;
        assert_eq!(system, rows);
        Ok(())
    }

    #[test]
    fn sessions_only_admits_the_pinned_workspace_and_creates_no_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let sessions = root.path().join("sessions");
        let workspace = root.path().join("workspace");
        let nested = workspace.join("nested");
        let other = root.path().join("other");
        std::fs::create_dir_all(&nested)?;
        std::fs::create_dir(&other)?;
        let index = FolderProfileIndex::sessions_only(sessions.clone(), workspace.clone());

        for (name, folder, admitted) in [
            ("pinned", Some(&workspace), true),
            ("nested", Some(&nested), false),
            ("other", Some(&other), false),
            ("unnamed", None, false),
        ] {
            let id = SessionId::from_str(name);
            let folder = folder.map(PathBuf::as_path);
            meta::set_project(&sessions, &id, folder, folder, None)?;
            let expected = admitted
                .then(|| std::fs::canonicalize(&workspace))
                .transpose()?;
            assert_eq!(index.workdir(&id)?, expected, "{name}");
        }

        assert!(index.resolve_project("demo")?.is_none());
        assert!(index.resolve_existing_project("demo")?.is_none());
        assert!(!index.supports_existing_project_assignment());
        assert!(index.folders().is_empty());
        let mut left = std::fs::read_dir(root.path())?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        left.sort();
        assert_eq!(left, ["other", "sessions", "workspace"]);

        std::fs::remove_dir_all(&workspace)?;
        assert!(index.workdir(&SessionId::from_str("pinned"))?.is_none());
        Ok(())
    }
}
