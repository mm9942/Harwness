//! Was der Index über Projekte mit eigenem Gedächtnis wissen muss: Home, Profil,
//! Registry und Teile.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use harw_home::project_registry::PartState;
use harw_home::{
    MemoryRequest, ProjectId, ProjectMemoryContext, ProjectMemoryResult,
    ProjectMemoryState as MemoryState, ProjectRecord, ProjectRegistry, RegistryState,
    SessionBinding, UiaPrincipal,
};
use harw_memory::ProjectPartStore;
use harw_protocol::project_memory as wire;
use harw_protocol::project_memory::{
    ProjectMemoryBadge, ProjectMemoryName, ProjectMemorySettings, ProjectMemoryState,
};
use harw_session_store::PartId as SessionPart;
use harw_types::SessionId;

/// Gemerkte Anfragen für normale Projekte; die älteste weicht.
const MAX_CREATE_REQUESTS: usize = 64;

/// Ob `cwd` ein Projekt mit eigenem Gedächtnis ist, dessen Chats dieser Host nicht im
/// Session-Speicher des Profils führt. Die Montage bindet einen Chat dort, und das
/// Transcript dieses Hosts folgte der Bindung nicht. Einen Ordner, der sich nicht bestimmen
/// lässt, lehnt die Montage selbst ab.
pub(crate) fn lacks_profile_store(home: &Path, cwd: &Path, sessions_root: &Path) -> bool {
    ProjectScope::open(home).is_some_and(|scope| {
        scope
            .context(cwd)
            .is_some_and(|context| context.state() == MemoryState::Isolated)
            && !scope.stores_sessions_in(sessions_root)
    })
}

/// Das Home, sein aktives Profil und dessen Teile.
pub(in crate::projects) struct ProjectScope {
    pub(super) home: PathBuf,
    profile: String,
    /// Der Host handelt für das Profil selbst, nie für eine UIA.
    pub(super) principal: UiaPrincipal,
    pub(super) part_base: PathBuf,
    /// Lässt immer nur eine Änderung zu.
    changes: Mutex<CreateRequests>,
}

/// Beantwortete Anfragen für normale Projekte; isolierte stehen in der Registry.
#[derive(Default)]
pub(super) struct CreateRequests(VecDeque<CreateRequest>);

pub(super) struct CreateRequest {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) project: ProjectId,
}

impl CreateRequests {
    pub(super) fn get(&self, id: &str) -> Option<&CreateRequest> {
        self.0.iter().find(|request| request.id == id)
    }

    pub(super) fn remember(&mut self, request: CreateRequest) {
        if self.0.len() >= MAX_CREATE_REQUESTS {
            self.0.pop_front();
        }
        self.0.push_back(request);
    }
}

impl ProjectScope {
    pub(in crate::projects) fn open(home: &Path) -> Option<Self> {
        let home = std::path::absolute(home).ok()?;
        let profile = harw_home::active_profile_name(&home);
        Some(Self {
            principal: UiaPrincipal::profile_root(profile.as_str()).ok()?,
            part_base: harw_home::profile_dir(&home, &profile).ok()?,
            home,
            profile,
            changes: Mutex::default(),
        })
    }

    /// Ob `sessions_root` der eingestellte Session-Speicher des Profils ist. Was sich nicht
    /// lesen oder vergleichen lässt, zählt als nein.
    pub(in crate::projects) fn stores_sessions_in(&self, sessions_root: &Path) -> bool {
        let Some(store) = self.configured_store(&self.part_base) else {
            return false;
        };
        matches!(
            (std::fs::canonicalize(store), std::fs::canonicalize(sessions_root)),
            (Ok(store), Ok(own)) if store == own
        )
    }

    /// Der in einem Profil eingestellte Session-Speicher; `None` bei unlesbarer
    /// Konfiguration. Legt nichts an.
    fn configured_store(&self, profile_dir: &Path) -> Option<PathBuf> {
        let config =
            harw_config::discover_config(&[self.home.clone(), profile_dir.to_path_buf()]).ok()?;
        Some(harw_runtime::dream_run::transcript_root_for_profile(
            profile_dir,
            &config,
        ))
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, CreateRequests> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn request(&self, folder: &Path) -> Option<MemoryRequest> {
        Some(MemoryRequest {
            home: self.home.clone(),
            principal: self.principal.clone(),
            part_base: self.part_base.clone(),
            cwd: folder.to_path_buf(),
            project: harw_home::discover_project(folder, &[]).ok()?,
            session: SessionBinding::New,
        })
    }

    /// Das Gedächtnis einer neuen Session in `folder`. Auch ein gesperrter Ordner ist ein
    /// Ergebnis; `None` heißt nicht bestimmbar, nie gewöhnlich.
    pub(super) fn context(&self, folder: &Path) -> Option<ProjectMemoryContext> {
        harw_home::resolve_project_memory(&self.request(folder)?).ok()
    }

    pub(super) fn is_ordinary(&self, folder: &Path) -> bool {
        self.context(folder).is_some_and(|context| {
            context.state() != MemoryState::Isolated && context.allows_turn()
        })
    }

    pub(super) fn records(&self) -> ProjectMemoryResult<Vec<ProjectRecord>> {
        Ok(match ProjectRegistry::load(&self.home)? {
            RegistryState::Missing => Vec::new(),
            RegistryState::Present(registry) => registry.records().to_vec(),
        })
    }

    pub(super) fn part_store(&self) -> ProjectPartStore {
        ProjectPartStore::new(harw_home::project_parts_dir(&self.part_base))
    }

    /// Nur ein nachgeprüfter Ordner gilt als nutzbar.
    pub(super) fn state_of(&self, record: &ProjectRecord) -> ProjectMemoryState {
        let folder = &record.canonical_root;
        if !record.is_isolated() {
            return if self.is_ordinary(folder) {
                ProjectMemoryState::Ordinary
            } else {
                ProjectMemoryState::Unavailable
            };
        }
        if record.pending.is_some() {
            return ProjectMemoryState::Locked;
        }
        match record.effective_policy(&self.principal).part_state {
            PartState::Active => {}
            PartState::Deleting => return ProjectMemoryState::Deleting,
            PartState::Deleted => return ProjectMemoryState::Deleted,
        }
        let part = record.part_id(&self.principal);
        let usable = self.context(folder).is_some_and(|context| {
            context.state() == MemoryState::Isolated
                && context.project() == Some(&record.id)
                && context.part() == Some(&part)
        });
        if usable {
            ProjectMemoryState::Isolated
        } else {
            ProjectMemoryState::Locked
        }
    }

    /// Nur für ein isoliertes Projekt.
    pub(super) fn badge(&self, record: &ProjectRecord) -> ProjectMemoryBadge {
        let state = self.state_of(record);
        ProjectMemoryBadge {
            state,
            project_id: super::wire_project(&record.id),
            part_id: wire::PartId::parse(record.part_id(&self.principal).as_str()).ok(),
            settings: self.settings(record, state),
            learned_in: None,
        }
    }

    /// Kennung eines gewöhnlichen Chats, dessen neues Wissen einem anderen Projekt gehört.
    /// Der Aufrufer hat geprüft, dass er an keinen eigenen Teil gebunden ist.
    pub(super) fn reader_badge(&self, id: &SessionId) -> Option<ProjectMemoryBadge> {
        let found = harw_runtime::project_memory::released_reader(&self.home, &self.part_base, id)?;
        let key = found.source.project_key();
        Some(ProjectMemoryBadge {
            state: ProjectMemoryState::Ordinary,
            project_id: super::wire_project(&found.reading.id),
            part_id: None,
            settings: None,
            learned_in: Some(ProjectMemoryName {
                label: super::wire_label(&found.source.name, &key),
                project_key: key,
            }),
        })
    }

    /// Ob ein Chat freigegebenes Wissen eines anderen Projekts enthält; `part` ist sein
    /// eigener Teil. Was sich nicht prüfen lässt, zählt als ja.
    pub(super) fn has_released_reads(&self, part: Option<&SessionPart>, id: &SessionId) -> bool {
        let root =
            part.map(|part| harw_home::project_parts_dir(&self.part_base).join(part.as_str()));
        harw_runtime::project_memory::has_released_reads(&self.part_base, root.as_deref(), id)
            .unwrap_or(true)
    }

    /// Schalter nur dort, wo der Host sie bestätigen kann.
    pub(super) fn settings(
        &self,
        record: &ProjectRecord,
        state: ProjectMemoryState,
    ) -> Option<ProjectMemorySettings> {
        (state == ProjectMemoryState::Isolated).then(|| {
            let policy = record.effective_policy(&self.principal);
            ProjectMemorySettings {
                read_general: policy.read_general,
                include_unknown_origin: policy.include_unknown_origin,
                read_projects: policy.read_projects,
                released: policy.released,
            }
        })
    }

    /// Bindet `id` an den Teil des isolierten Projekts in `folder`. `false`, wenn der
    /// Ordner gerade kein solches Projekt ist, sein Teil nicht `expected` ist oder das
    /// Binden scheitert.
    pub(super) fn bind(
        &self,
        folder: &Path,
        expected: Option<&SessionPart>,
        sessions_root: &Path,
        id: &SessionId,
    ) -> bool {
        let Some(context) = self
            .request(folder)
            .and_then(|request| harw_runtime::resolve_home_context(&request, &self.profile).ok())
        else {
            return false;
        };
        let Some(part) = context
            .memory
            .part()
            .filter(|_| context.memory.state() == MemoryState::Isolated)
        else {
            return false;
        };
        // Ein Projekt, das eine andere UIA angelegt hat, hat hier noch keinen Teil.
        expected.is_none_or(|expected| expected.as_str() == part.as_str())
            && harw_runtime::prepare_project_home(&context).is_ok()
            && harw_runtime::bind_new_session(&context, sessions_root, id).is_ok()
    }

    /// Ordner aller Profile; `None`, wenn sie nicht vollständig lesbar sind.
    pub(super) fn profile_dirs(&self) -> Option<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(self.home.join("profiles")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
            Err(_) => return None,
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let path = entry.ok()?.path();
            if path.is_dir() {
                dirs.push(path);
            }
        }
        Some(dirs)
    }

    /// Die eingestellten Session-Speicher aller Profile; `None`, wenn einer nicht
    /// bestimmbar ist.
    pub(super) fn configured_stores(&self) -> Option<Vec<PathBuf>> {
        self.profile_dirs()?
            .iter()
            .map(|dir| self.configured_store(dir))
            .collect()
    }

    /// Teile von `project` oder, ohne Angabe, aller Projekte.
    pub(super) fn parts(
        &self,
        records: &[ProjectRecord],
        project: Option<&ProjectId>,
    ) -> Option<BTreeSet<SessionPart>> {
        let mut parts = BTreeSet::new();
        for record in records
            .iter()
            .filter(|record| record.is_isolated())
            .filter(|record| project.is_none_or(|project| record.id == *project))
        {
            let principals = record.policies.iter().map(|policy| &policy.principal);
            for principal in principals.chain([&self.principal]) {
                parts.insert(SessionPart::parse(record.part_id(principal).as_str()).ok()?);
            }
        }
        for dir in self.profile_dirs()? {
            let store = ProjectPartStore::new(harw_home::project_parts_dir(&dir));
            for part in store.list().ok()? {
                if project.is_none_or(|project| part.project().as_str() == project.as_str()) {
                    parts.insert(SessionPart::parse(part.part().as_str()).ok()?);
                }
            }
        }
        Some(parts)
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, PolicyChange, SessionInventory, activate_create,
        begin_create, prepare_create, register_ordinary, select_source, update_policy,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_reader_of_exactly_one_released_project_is_named() -> TestResult {
        let dir = tempfile::tempdir()?;
        let user = std::fs::canonicalize(dir.path())?.join("user");
        let home = user.join(".harw");
        std::fs::create_dir_all(home.join("profiles/default"))?;
        let scope = ProjectScope::open(&home).ok_or("scope missing")?;
        let shop = user.join("projects/shop");
        std::fs::create_dir_all(&shop)?;
        let mut reading = register_ordinary(&home, &shop, "shop")?;
        let own = harw_memory::ProjectId::parse(reading.id.as_str())?;
        let chat = SessionId::from_str("chat");
        assert!(scope.reader_badge(&chat).is_none());
        assert!(!scope.has_released_reads(None, &chat));

        let mut sources = Vec::new();
        for name in ["Garden", "Cellar"] {
            let folder = user.join("projects").join(name);
            std::fs::create_dir_all(&folder)?;
            let request = CreateIsolated {
                folder,
                name: name.to_owned(),
                request_id: format!("request-{name}"),
                principal: scope.principal.clone(),
                read_general: false,
                include_unknown_origin: false,
                read_projects: false,
                released: true,
                part_base: scope.part_base.clone(),
            };
            let begun = begin_create(&home, &request, &SessionInventory::complete(Vec::new()))?;
            let Some(PendingOperation::Create { operation, .. }) = &begun.pending else {
                return Err("open creation missing".into());
            };
            prepare_create(&home, &begun.id, operation)?;
            let source = activate_create(&home, &begun.id, operation)?;
            reading = select_source(
                &home,
                &reading.id,
                &scope.principal,
                reading.revision,
                &source.id,
            )?;
            let part = harw_memory::PartId::parse(source.part_id(&scope.principal).as_str())?;
            let store = scope.part_store();
            store.create(&part, &harw_memory::ProjectId::parse(source.id.as_str())?)?;
            sources.push((part, source));
        }

        let (part, garden) = &sources[0];
        scope.part_store().record_reader(part, "chat", &own)?;
        let badge = scope.reader_badge(&chat).ok_or("badge missing")?;
        assert_eq!(badge.state, ProjectMemoryState::Ordinary);
        assert!(badge.part_id.is_none() && badge.settings.is_none());
        let learned = badge.learned_in.ok_or("learned_in missing")?;
        assert_eq!(learned.label, "Garden");
        assert_eq!(learned.project_key, garden.project_key());
        assert!(scope.has_released_reads(None, &chat));

        // Zwei Quellen haben keinen gemeinsamen Ort für Gelerntes.
        scope
            .part_store()
            .record_reader(&sources[1].0, "chat", &own)?;
        assert!(scope.reader_badge(&chat).is_none());

        let other = SessionId::from_str("other");
        scope.part_store().record_reader(part, "other", &own)?;
        assert!(scope.reader_badge(&other).is_some());
        update_policy(
            &home,
            &garden.id,
            &scope.principal,
            garden.revision,
            PolicyChange {
                released: Some(false),
                ..PolicyChange::default()
            },
        )?;
        assert!(scope.reader_badge(&other).is_none());
        assert!(scope.has_released_reads(None, &other));
        Ok(())
    }
}
