//! Profil-Index für das Teilen (Plan §3.2 Schritt 3/4) und Verwaltung der Projekte
//! mit eigenem Gedächtnis (Plan 24).
//!
//! # Description
//! `FsProfileIndex` implementiert [`ProfileIndex`] über dem Transcript-Verzeichnis des
//! Profils (`<profile>/sessions`). Für normale Seiten genügt zunächst die Zeit aus
//! einem vollständig dekodierten Sidecar. Vor jeder sichtbaren Zeile prüft der Store
//! die Herkunft und den Zweck am ersten Transcript-Datensatz. Fehlende Vorschauen
//! und fehlerhafte Sidecars behandelt weiterhin `meta::peek`.
//! Der Cache prüft bei jedem Scan beide Dateisignaturen, unter Unix auch Dateiidentität
//! und Änderungsstatus. Ein noch unbestätigter Rang enthält keinen Anzeigetext.
//!
//! Transcript und vorhandener Sidecar müssen reguläre Dateien sein und unter Unix
//! genau einen Verzeichniseintrag besitzen. Verwaiste Metas und Quarantänedateien
//! werden nie aufgezählt. Leere Sessions und Einträge vor `since` bleiben unsichtbar.
//! Der Index selbst schreibt nie.
//!
//! # Projekte mit eigenem Gedächtnis
//! Ihre Sessions liegen in einem Teil des Speichers, den die normale Aufzählung nie
//! betritt. Sichtbar werden sie nur über die Methoden mit `isolated` im Namen und nur,
//! wenn [`FsProfileIndex::with_project_memory`] das Home kennt. Ohne diese Angabe gibt es
//! solche Projekte hier nicht, und ein Ordner mit ihrer Marke wird nie geöffnet.
//! Geschrieben wird allein in [`ProjectMemoryAuthority`], beim Binden einer neuen Session
//! und in [`FsProfileIndex::resume_project_memory`]. Ihre Jobs liest die Übersicht über
//! [`ProjectJobLedgers`], ebenfalls nur aus dem eigenen Teil dieses Hosts.
//!
//! Eine Anfrage mit `instance_id` gilt dem Teil einer hier geführten UIA. Das geht nur mit
//! [`FsProfileIndex::with_hosted_assistants`]; sonst, und für jede UIA, die nicht eindeutig
//! dem Besitzer dieses Hosts gehört, gibt es keinen Teil und nie ersatzweise den eigenen.

// Wird erst von der Verdrahtung (S4a) benutzt.
#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::btree_map::Entry as GroupEntry;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use harw_home::project_registry::{
    CreateIsolated, IsolationRefusal, KnownRelation, NestedChoice, PartState, PendingDelete,
    PendingOperation, PendingWork, PolicyChange, RelinkWork, SessionInventory, SessionLocation,
    abort_create, activate_create, begin_create, begin_delete, begin_relink, confirm_part_teardown,
    confirm_relink_sessions, deselect_source, finish_delete, finish_relink, pending_operations,
    pending_relink, prepare_create, register_ordinary, released_sources, resolve_nested,
    select_source, update_policy,
};
use harw_home::{
    LockReason, MemoryRequest, OperationId, ProjectId, ProjectMemoryContext, ProjectMemoryError,
    ProjectMemoryResult, ProjectMemoryState as MemoryState, ProjectRecord, ProjectRegistry,
    RegistryState, SessionBinding, UiaPrincipal, project_key,
};
use harw_memory::{ProjectPartError, ProjectPartStore};
use harw_protocol::project_memory as wire;
use harw_protocol::project_memory::{
    ProjectCreateRefusal, ProjectCreateResult, ProjectFolderDecision, ProjectMemoryBadge,
    ProjectMemoryChange, ProjectMemoryName, ProjectMemorySettings, ProjectMemoryState,
    ProjectMemoryView,
};
use harw_protocol::session_wire::{PageParams, ProjectSummary, ProjectsParams};
use harw_protocol::uia::AssistantInstanceId;
use harw_session_host::HostError;
use harw_session_host::index::{
    Admitted, DENIED_PROJECT_MEMORY, ProfileIndex, ProfilePage, ProfileRow,
    ProfileSessionSelection, ProjectMemoryAuthority, ProjectMemoryOutcome, ProjectPage,
    ResolvedProject, ThreadOrigin, decode_cursor, encode_cursor,
};
use harw_session_host::overview::{LedgerId, ProjectJobLedgers, ProjectLedger, ProjectLedgerList};
use harw_session_store::part_chats::{check_part_chats_idle, delete_part_chats};
use harw_session_store::{
    JobStore, PartId as SessionPart, SessionStoreError, TranscriptStore, list_sessions, meta,
    part_sessions_root, session_part,
};
use harw_types::SessionId;
#[cfg(all(target_os = "linux", feature = "onion"))]
use harw_types::TenantId;
use jiff::Timestamp;

#[cfg(all(target_os = "linux", feature = "onion"))]
use crate::personal_uia_project::HostedAssistants;

const JSONL_SUFFIX: &str = ".jsonl";
const META_SUFFIX: &str = ".meta.json";
/// Gespräche einer gehosteten UIA in ihrem Instanzverzeichnis.
pub(crate) const HOSTED_TRANSCRIPTS: &str = "transcripts";
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const NO_PROJECT_LABEL: &str = "Ohne Projekt";
const PARALLEL_COLD_SCAN_MIN_SESSIONS: usize = 1024;
/// Höchstens so viele Einträge eines Ordners werden nach gesperrten Projekten durchsucht.
const MAX_FOLDER_ENTRIES: usize = 1024;
/// Gemerkte Anfragen für normale Projekte; die älteste weicht.
const MAX_CREATE_REQUESTS: usize = 64;
/// Längster Ordnername eines vom Client angelegten Projekts.
const MAX_SLUG: usize = 40;
const BUSY_PART_CHATS: &str = "a chat of this project still runs or waits for an approval";

/// Optionen aus `SharePlan` (session_listener.rs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexOptions {
    /// Nur Sessions mit `updated_at >= since`.
    pub since: Option<Timestamp>,
    /// Kanonische, existierende Wurzeln; leer = keine Einschränkung.
    pub share_roots: Vec<PathBuf>,
    /// Elternordner für vom Client neu angelegte Projekte (`None` = aus).
    pub new_project_root: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileSig {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileSig {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::symlink_metadata(path) {
            Ok(md) => {
                harw_session_store::store::check_session_file(&md)?;
                Ok(Some(Self::of(&md)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn of(md: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: md.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            len: md.len(),
            #[cfg(unix)]
            identity: (md.dev(), md.ino(), md.ctime(), md.ctime_nsec()),
        }
    }

    fn updated_at(self, saved: &meta::SessionMeta) -> Timestamp {
        let opened = saved.last_opened_at;
        let modified = Timestamp::try_from(self.modified).unwrap_or(opened);
        modified
            .max(opened)
            .max(saved.last_activity_at.unwrap_or(opened))
    }
}

/// Zwischengespeicherter Zustand einer Session.
struct Entry {
    jsonl_sig: FileSig,
    meta_sig: Option<FileSig>,
    /// Only a sorting key. A deferred candidate cannot authorize a row or a project.
    deferred_rank: Option<i64>,
    origin: ThreadOrigin,
    /// `None`: noch nicht klassifiziert oder nicht lesbar.
    row: Option<ProfileRow>,
    project_root: Option<PathBuf>,
    /// Sichtbar für Listen (nicht leer, nicht vor `since`).
    visible: bool,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<SessionId, Arc<Entry>>,
}

#[derive(Default)]
struct Scan {
    entries: Vec<(SessionId, Arc<Entry>)>,
    // Never cached. Keep at most one page plus the cursor witness per worker.
    staged: BTreeMap<(i64, String), Box<meta::SessionMeta>>,
}

impl Scan {
    fn stage(&mut self, rank: i64, id: &SessionId, saved: meta::SessionMeta) {
        if self.staged.len() > MAX_LIMIT {
            if self
                .staged
                .first_key_value()
                .is_some_and(|((ms, key), _)| (*ms, key.as_str()) >= (rank, id.as_str()))
            {
                return;
            }
            self.staged.pop_first();
        }
        self.staged
            .insert((rank, id.as_str().to_owned()), Box::new(saved));
    }
}

pub(crate) struct FsProfileIndex {
    sessions_root: PathBuf,
    options: IndexOptions,
    cache: Mutex<Cache>,
    /// `None`: dieser Index kennt keine Projekte mit eigenem Gedächtnis.
    memory: Option<ProjectScope>,
    /// `None`: Anfragen für eine gehostete UIA finden nichts.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    hosted: Option<HostedAssistants>,
}

/// Die kanonischen Formen von `roots`. Eine fehlende Wurzel fällt weg. Waren Wurzeln
/// konfiguriert, aber keine gültig, bleibt die Einschränkung bestehen (nichts ist erlaubt)
/// statt stillschweigend aufzuheben.
pub(crate) fn canonical_share_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical = Vec::with_capacity(roots.len());
    for root in roots {
        match std::fs::canonicalize(root) {
            Ok(root) => canonical.push(root),
            Err(_) => tracing::warn!("share root does not exist; ignoring it"),
        }
    }
    if !roots.is_empty() && canonical.is_empty() {
        // Ein leerer Pfad markiert eine gesperrte Wurzel in `within_roots`.
        canonical.push(PathBuf::new());
    }
    canonical
}

/// Ob `path` unter einer der Wurzeln aus [`canonical_share_roots`] liegt; ohne Wurzeln gibt
/// es keine Einschränkung.
pub(crate) fn within_roots(roots: &[PathBuf], path: &Path) -> bool {
    roots.is_empty()
        || roots
            .iter()
            .any(|root| !root.as_os_str().is_empty() && path.starts_with(root))
}

impl FsProfileIndex {
    /// Kein I/O außer `canonicalize` der `share_roots` (nicht existierende Wurzeln werden mit
    /// `warn!` ohne Pfad verworfen).
    pub(crate) fn open(sessions_root: PathBuf, options: IndexOptions) -> Self {
        let options = IndexOptions {
            since: options.since,
            share_roots: canonical_share_roots(&options.share_roots),
            new_project_root: options.new_project_root,
        };
        Self {
            sessions_root,
            options,
            cache: Mutex::new(Cache::default()),
            memory: None,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            hosted: None,
        }
    }

    /// Macht die Projekte mit eigenem Gedächtnis aus `home` verfügbar, im Namen des
    /// aktiven Profils wie `runtime_entry::profile_memory_context`. `other_session_roots`
    /// sind Session-Speicher außerhalb der Profile; sie zählen bei der Frage, ob ein Ordner
    /// schon benutzt wurde.
    #[must_use]
    pub(crate) fn with_project_memory(
        mut self,
        home: &Path,
        other_session_roots: Vec<PathBuf>,
    ) -> Self {
        self.memory = ProjectScope::open(home, other_session_roots);
        if self.memory.is_none() {
            tracing::warn!("profile index: project memory is not available");
        }
        self
    }

    /// Wie [`Self::with_project_memory`], aber im Namen der UIA eines lokalen Chats.
    #[must_use]
    pub(crate) fn with_project_memory_as(
        mut self,
        home: &Path,
        principal: UiaPrincipal,
        other_session_roots: Vec<PathBuf>,
    ) -> Self {
        self.memory = ProjectScope::open_as(home, Some(principal), other_session_roots);
        if self.memory.is_none() {
            tracing::warn!("profile index: project memory is not available");
        }
        self
    }

    /// Lässt Anfragen mit `instance_id` für die UIAs zu, die dieser Host unter `remote_dir`
    /// für den Besitzer in `tenant` führt. Nach [`Self::with_project_memory`] aufrufen; ohne
    /// dessen Home bleibt es wirkungslos.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[must_use]
    pub(crate) fn with_hosted_assistants(mut self, remote_dir: PathBuf, tenant: TenantId) -> Self {
        self.hosted = self
            .memory
            .as_ref()
            .map(|scope| HostedAssistants::new(&scope.home, remote_dir, tenant));
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Alle Einträge (auch unsichtbare), Cache wird aufgefrischt und bereinigt.
    fn scan(&self) -> Result<Vec<(SessionId, Arc<Entry>)>, HostError> {
        self.finish_read(self.scan_candidates(false)?.entries)
    }

    fn directory_available(&self) -> Result<bool, HostError> {
        match std::fs::symlink_metadata(&self.sessions_root) {
            Ok(md) if md.is_dir() => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(HostError::Storage("sessions root unreadable".to_owned())),
        }
        self.lock().entries.clear();
        Ok(false)
    }

    // A symlink to a renamed root can preserve every individual file signature.
    // Recheck the directory once per result, without holding the cache lock.
    fn finish_read<T: Default>(&self, result: T) -> Result<T, HostError> {
        if self.directory_available()? {
            Ok(result)
        } else {
            Ok(T::default())
        }
    }

    fn scan_candidates(&self, defer: bool) -> Result<Scan, HostError> {
        if !self.directory_available()? {
            return Ok(Scan::default());
        }
        let dir = match std::fs::read_dir(&self.sessions_root) {
            Ok(dir) => dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.lock().entries.clear();
                return Ok(Scan::default());
            }
            Err(_) => return Err(HostError::Storage("sessions root unreadable".to_owned())),
        };
        let mut cache = self.lock();
        let mut ids = Vec::with_capacity(cache.entries.len());
        for item in dir.flatten() {
            let Ok(mut name) = item.file_name().into_string() else {
                continue;
            };
            let Some(stem) = name.strip_suffix(JSONL_SUFFIX) else {
                continue;
            };
            if stem.is_empty() || name.contains(".corrupt-") || !is_plain_component(stem) {
                continue;
            }
            name.truncate(stem.len());
            ids.push(SessionId::from_str(name));
        }
        if cache.entries.is_empty() {
            cache.entries.reserve(ids.len());
            if ids.len() >= PARALLEL_COLD_SCAN_MIN_SESSIONS
                && std::thread::available_parallelism().is_ok_and(|count| count.get() > 1)
            {
                return Ok(self.scan_cold_parallel(&mut cache, &ids, defer));
            }
            return Ok(self.refresh_batch(&mut cache, ids, defer));
        }
        let out = self.refresh_batch(&mut cache, ids, defer);
        let seen: HashSet<_> = out.entries.iter().map(|(id, _)| id).collect();
        cache.entries.retain(|id, _| seen.contains(id));
        Ok(out)
    }

    fn scan_cold_parallel(&self, cache: &mut Cache, ids: &[SessionId], defer: bool) -> Scan {
        let (first, second) = ids.split_at(ids.len() / 2);
        // The worker has a disjoint cache while both halves read the same profile.
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new().spawn_scoped(scope, || {
                let mut worker_cache = Cache {
                    entries: HashMap::with_capacity(second.len()),
                };
                let entries = self.refresh_batch(&mut worker_cache, second.iter().cloned(), defer);
                (worker_cache, entries)
            });
            let Ok(worker) = worker else {
                return self.refresh_batch(cache, ids.iter().cloned(), defer);
            };
            let mut out = self.refresh_batch(cache, first.iter().cloned(), defer);
            let (worker_cache, mut entries) = worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            cache.entries.extend(worker_cache.entries);
            out.entries.extend(entries.entries);
            out.staged.append(&mut entries.staged);
            out
        })
    }

    fn refresh_batch(
        &self,
        cache: &mut Cache,
        ids: impl IntoIterator<Item = SessionId>,
        defer: bool,
    ) -> Scan {
        let ids = ids.into_iter();
        let mut out = Scan {
            entries: Vec::with_capacity(ids.size_hint().0),
            ..Scan::default()
        };
        // Directory enumeration has already validated each path component.
        for id in ids {
            if let Some(entry) = self.refresh(cache, &id, defer.then_some(&mut out)) {
                out.entries.push((id, entry));
            }
        }
        out
    }

    // Only absence allows fallback. An existing alias invalidates the whole pair.
    fn inputs(&self, id: &SessionId) -> Option<(Option<FileSig>, Option<FileSig>)> {
        let jsonl = self
            .sessions_root
            .join(format!("{}{JSONL_SUFFIX}", id.as_str()));
        Some((
            FileSig::read(&jsonl).ok()?,
            FileSig::read(&meta::meta_path(&self.sessions_root, id)).ok()?,
        ))
    }

    fn signatures(&self, id: &SessionId) -> Option<(FileSig, Option<FileSig>)> {
        let (jsonl, sidecar) = self.inputs(id)?;
        Some((jsonl?, sidecar))
    }

    /// The caller has checked that the ID is a single path component.
    fn refresh(
        &self,
        cache: &mut Cache,
        id: &SessionId,
        scan: Option<&mut Scan>,
    ) -> Option<Arc<Entry>> {
        let Some((sig, meta_sig)) = self.signatures(id) else {
            cache.entries.remove(id);
            return None;
        };
        let previous = cache.entries.get(id);
        if let Some(prev) = previous
            && prev.jsonl_sig == sig
            && prev.meta_sig == meta_sig
            && (scan.is_some() || prev.deferred_rank.is_none())
        {
            return Some(Arc::clone(prev));
        }

        let origin = previous
            .filter(|prev| prev.deferred_rank.is_none() && sig == prev.jsonl_sig)
            .map(|prev| prev.origin);
        // peek preserves both timestamps on a valid sidecar, even when it
        // repairs a missing first message in memory. An invalid sidecar can
        // instead derive a completely different timestamp from the transcript.
        let entry = if let Some(scan) = scan
            && origin.is_none()
            && let Some(sidecar) = meta_sig
            && let Ok(Some(saved)) = meta::load_for_catalog(&self.sessions_root, id)
        {
            let rank = sig.updated_at(&saved).as_millisecond();
            // The complete-preview branch of meta::peek returns this exact
            // value. Larger sidecars and missing previews still use peek.
            if sidecar.len <= 8192 && saved.first_user_message.is_some() {
                scan.stage(rank, id, saved);
            }
            Arc::new(Entry {
                jsonl_sig: sig,
                meta_sig,
                deferred_rank: Some(rank),
                origin: ThreadOrigin::Other,
                row: None,
                project_root: None,
                visible: false,
            })
        } else {
            let built = self.build_entry(id, sig, meta_sig, origin, None);
            if self.signatures(id) != Some((sig, meta_sig)) {
                cache.entries.remove(id);
                return None;
            }
            Arc::new(built)
        };
        cache.entries.insert(id.clone(), Arc::clone(&entry));
        Some(entry)
    }

    fn build_entry(
        &self,
        id: &SessionId,
        sig: FileSig,
        meta_sig: Option<FileSig>,
        known_origin: Option<ThreadOrigin>,
        staged: Option<Box<meta::SessionMeta>>,
    ) -> Entry {
        let Ok(opening) = TranscriptStore::new(&self.sessions_root)
            .catalog_session_opening(id, known_origin.is_none())
        else {
            return Entry {
                jsonl_sig: sig,
                meta_sig,
                deferred_rank: None,
                origin: known_origin.unwrap_or(ThreadOrigin::Other),
                row: None,
                project_root: None,
                visible: false,
            };
        };
        let origin = known_origin.unwrap_or_else(|| {
            opening
                .thread
                .as_deref()
                .map_or(ThreadOrigin::Other, ThreadOrigin::from_thread)
        });
        // System rows use the transcript clock and only the archival flag
        // from the sidecar. Never derive or expose a preview for these rows.
        if let Some(purpose) = opening.purpose {
            let archived = staged
                .map(|saved| *saved)
                .or_else(|| {
                    meta::load_for_catalog(&self.sessions_root, id)
                        .ok()
                        .flatten()
                })
                .is_some_and(|saved| saved.archived);
            let updated_at = Timestamp::try_from(sig.modified).unwrap_or(Timestamp::UNIX_EPOCH);
            let row = ProfileRow::system_metadata(id.clone(), updated_at, archived, purpose);
            let visible =
                row.is_some() && self.options.since.is_none_or(|since| updated_at >= since);
            return Entry {
                jsonl_sig: sig,
                meta_sig,
                deferred_rank: None,
                origin,
                row,
                project_root: None,
                visible,
            };
        }
        let Ok(session_meta) =
            staged.map_or_else(|| meta::peek(&self.sessions_root, id), |saved| Ok(*saved))
        else {
            return Entry {
                jsonl_sig: sig,
                meta_sig,
                deferred_rank: None,
                origin,
                row: None,
                project_root: None,
                visible: false,
            };
        };
        let updated_at = sig.updated_at(&session_meta);
        let title = session_meta.display_title();
        let project_key = session_meta.project_key.filter(|key| !key.is_empty());
        let project_label = project_key
            .as_deref()
            .map(|key| label_for(session_meta.project_root.as_deref(), key));
        let is_empty = session_meta.turns == 0 && session_meta.first_user_message.is_none();
        let visible = !is_empty && self.options.since.is_none_or(|since| updated_at >= since);
        let row = ProfileRow {
            session_id: id.clone(),
            title,
            stored_title: (session_meta.title_source != harw_session_store::TitleSource::Fallback)
                .then_some(session_meta.title)
                .flatten(),
            project_key,
            project_label,
            updated_at,
            turns: session_meta.turns,
            first_message: session_meta.first_user_message,
            origin,
            last_origin: session_meta.last_origin,
            archived: session_meta.archived,
        };
        Entry {
            jsonl_sig: sig,
            meta_sig,
            deferred_rank: None,
            origin,
            row: Some(row),
            project_root: session_meta.project_root,
            visible,
        }
    }

    fn row_current(&self, cache: &Cache, row: &ProfileRow) -> bool {
        cache.entries.get(&row.session_id).is_some_and(|entry| {
            entry.row.as_ref() == Some(row)
                && self.signatures(&row.session_id) == Some((entry.jsonl_sig, entry.meta_sig))
        })
    }

    /// Ordinary rows have an exact rank even before opening their transcript.
    /// System rows have different clocks and require the complete classification.
    fn list_rows(
        &self,
        selection: ProfileSessionSelection,
        wanted: usize,
        accepts: impl Fn(&ProfileRow) -> bool,
    ) -> Result<Vec<ProfileRow>, HostError> {
        let complete = || {
            let entries = self.scan()?;
            let mut rows = Self::visible_rows(&entries, true, selection);
            rows.retain(|row| accepts(row));
            let mut rows = newest_rows(rows, wanted);
            let cache = self.lock();
            rows.retain(|row| self.row_current(&cache, row));
            drop(cache);
            self.finish_read(rows)
        };
        if selection != ProfileSessionSelection::Ordinary {
            return complete();
        }
        let Scan {
            entries,
            mut staged,
        } = self.scan_candidates(true)?;
        let mut candidates = Vec::with_capacity(entries.len());
        for (index, (id, entry)) in entries.iter().enumerate() {
            let rank = entry.deferred_rank.or_else(|| {
                entry
                    .row
                    .as_ref()
                    .filter(|_| entry.visible)
                    .map(|row| row.updated_at.as_millisecond())
            });
            if let Some(rank) = rank {
                candidates.push((rank, id.as_str(), index));
            }
        }
        // Heapify once. Tied timestamps use the exact same descending ID as
        // newest_rows and the cursor. Only accepted ordinary rows spend a slot.
        let mut ranked = BinaryHeap::from(candidates);
        let mut rows = Vec::with_capacity(wanted.min(entries.len()));
        let mut cache = self.lock();
        while rows.len() < wanted
            && let Some((rank, _, index)) = ranked.pop()
        {
            let (id, cached) = &entries[index];
            // Another scan can refresh a classified row too while the heap is built.
            if !cache
                .entries
                .get(id)
                .is_some_and(|live| Arc::ptr_eq(live, cached))
            {
                drop(cache);
                return complete();
            }
            let checked;
            let entry = if cached.deferred_rank.is_some() {
                let saved = staged.remove(&(rank, id.as_str().to_owned()));
                checked =
                    Arc::new(self.build_entry(id, cached.jsonl_sig, cached.meta_sig, None, saved));
                if self.signatures(id) != Some((cached.jsonl_sig, cached.meta_sig)) {
                    // A concurrent writer invalidated ordering. Rebuild once
                    // through the normal complete path without retrying a scan loop.
                    drop(cache);
                    return complete();
                }
                cache.entries.insert(id.clone(), Arc::clone(&checked));
                &checked
            } else {
                cached
            };
            let Some(row) = entry
                .row
                .as_ref()
                .filter(|row| entry.visible && selection.allows(row))
            else {
                continue;
            };
            if row.updated_at.as_millisecond() != rank {
                drop(cache);
                return complete();
            }
            if accepts(row) {
                rows.push(row.clone());
            }
        }
        // A writer can replace a previously accepted transcript while later
        // candidates are being classified. Recheck only the page and its
        // cursor witness, including hits from a warm cache.
        if rows.iter().any(|row| !self.row_current(&cache, row)) {
            drop(cache);
            return complete();
        }
        drop(cache);
        self.finish_read(rows)
    }

    /// Sichtbare Zeilen (optional ohne Archivierte), unsortiert.
    fn visible_rows(
        entries: &[(SessionId, Arc<Entry>)],
        include_archived: bool,
        selection: ProfileSessionSelection,
    ) -> Vec<&ProfileRow> {
        entries
            .iter()
            .filter(|(_, entry)| entry.visible)
            .filter_map(|(_, entry)| entry.row.as_ref())
            .filter(|row| include_archived || !row.archived)
            .filter(|row| selection.allows(row))
            .collect()
    }

    /// Legt `<new_project_root>/<slug>` an (nur wenn konfiguriert und `slug` ein sicherer
    /// Slug ist) und gibt es mit dem regulären harw-home-Projektschlüssel zurück, damit TUI-
    /// Sitzungen in diesem Ordner im selben Projekt landen. Jeder Fehler -> `None`.
    fn create_new_project(&self, slug: &str) -> Option<ResolvedProject> {
        let parent = self.options.new_project_root.as_deref()?;
        let safe = (1..=40).contains(&slug.len())
            && !slug.starts_with('-')
            && slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !safe {
            return None;
        }
        let parent = std::fs::canonicalize(parent).ok()?;
        if !parent.is_dir() {
            return None;
        }
        let target = parent.join(slug);
        match std::fs::symlink_metadata(&target) {
            Ok(found) if found.is_dir() => {}
            Ok(_) => return None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&target).ok()?;
            }
            Err(_) => return None,
        }
        let canonical = std::fs::canonicalize(&target).ok()?;
        if canonical.parent() != Some(parent.as_path())
            || !canonical.is_dir()
            || !self.within_share_roots(&canonical)
            || !self.ordinary_folder(&canonical)
        {
            return None;
        }
        Some(ResolvedProject {
            project_key: project_key(&canonical),
            label: slug.to_owned(),
            project_root: canonical,
        })
    }

    fn within_share_roots(&self, path: &Path) -> bool {
        within_roots(&self.options.share_roots, path)
    }
}

impl ProfileIndex for FsProfileIndex {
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
        project_page(self.ordinary_groups()?, params)
    }

    fn page(&self, params: &PageParams) -> Result<ProfilePage, HostError> {
        let selection = ProfileSessionSelection::from_page(params)?;
        let filter = PageFilter::new(params)?;
        let limit = clamp_limit(params.limit);
        // Verify one extra visible row before issuing a continuation cursor.
        let rows = self.list_rows(selection, limit + 1, |row| filter.accepts(row))?;
        Ok(cut_page(rows, limit))
    }

    fn row(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError> {
        if !is_plain_component(id.as_str()) || !self.directory_available()? {
            return Ok(None);
        }
        let row = self
            .refresh(&mut self.lock(), id, None)
            .filter(|entry| entry.visible)
            .and_then(|entry| entry.row.clone())
            .filter(|row| !row.is_system());
        self.finish_read(row)
    }

    fn newest(&self, limit: usize) -> Result<Vec<ProfileRow>, HostError> {
        self.list_rows(ProfileSessionSelection::Ordinary, limit, |row| {
            !row.archived
        })
    }

    fn resolve_project(&self, project_key: &str) -> Result<Option<ResolvedProject>, HostError> {
        if project_key.is_empty() {
            return Ok(None);
        }
        let entries = self.scan()?;
        let newest = entries
            .iter()
            .filter(|(_, entry)| entry.project_root.is_some())
            .filter_map(|(_, entry)| entry.row.as_ref().map(|row| (row, entry)))
            .filter(|(row, _)| row.project_key.as_deref() == Some(project_key))
            .max_by_key(|(row, _)| row.updated_at.as_millisecond());
        let Some((_, entry)) = newest else {
            // Ein echter Schlüssel ist nie der Name eines neuen Ordners, auch dann nicht,
            // wenn er zu einem gesperrten oder verschobenen Projekt gehört.
            return Ok(match self.registered_project(project_key) {
                Registered::No if key_prefix(project_key).is_some() => None,
                Registered::No => self.create_new_project(project_key),
                Registered::Ordinary(project) => Some(project),
                Registered::Refused => None,
            });
        };
        let Some(root) = entry.project_root.as_deref() else {
            return Ok(None);
        };
        let Ok(canonical) = std::fs::canonicalize(root) else {
            return Ok(None);
        };
        if !canonical.is_dir()
            || !self.within_share_roots(&canonical)
            || !self.ordinary_folder(&canonical)
        {
            return Ok(None);
        }
        Ok(Some(ResolvedProject {
            project_key: project_key.to_owned(),
            label: label_for(Some(&canonical), project_key),
            project_root: canonical,
        }))
    }

    fn supports_existing_project_assignment(&self) -> bool {
        true
    }

    fn resolve_existing_project(
        &self,
        project_key: &str,
    ) -> Result<Option<ResolvedProject>, HostError> {
        if project_key.is_empty() {
            return Ok(None);
        }
        let mut selected_root: Option<PathBuf> = None;
        for (_, entry) in self.scan()? {
            let Some(row) = entry
                .row
                .as_ref()
                .filter(|row| entry.visible && !row.archived)
            else {
                continue;
            };
            if row.project_key.as_deref() != Some(project_key) {
                continue;
            }
            let Some(root) = entry.project_root.as_deref() else {
                continue;
            };
            let Ok(canonical) = std::fs::canonicalize(root) else {
                return Ok(None);
            };
            if !canonical.is_dir()
                || canonical.as_path() != root
                || !self.within_share_roots(&canonical)
                || harw_home::project::project_key(&canonical) != project_key
                || selected_root
                    .as_ref()
                    .is_some_and(|current| current != &canonical)
            {
                return Ok(None);
            }
            selected_root = Some(canonical);
        }
        Ok(selected_root
            .filter(|root| self.ordinary_folder(root))
            .map(|root| ResolvedProject {
                project_key: project_key.to_owned(),
                label: label_for(Some(&root), project_key),
                project_root: root,
            }))
    }

    fn workdir(&self, id: &SessionId) -> Result<Option<PathBuf>, HostError> {
        if !is_plain_component(id.as_str()) || !self.directory_available()? {
            return Ok(None);
        }
        match session_part(&self.sessions_root, id) {
            Ok(None) => {}
            Ok(Some(part)) => return Ok(self.part_workdir(id, &part)),
            Err(_) => return Ok(None),
        }
        // create_in writes the project sidecar before the first transcript exists.
        let Some(inputs @ (_, Some(_))) = self.inputs(id) else {
            self.lock().entries.remove(id);
            return Ok(None);
        };
        let Ok(Some(session_meta)) = meta::load_for_catalog(&self.sessions_root, id) else {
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
        if canonical != dir || !canonical.is_dir() {
            return Ok(None);
        }
        if !self.within_share_roots(&canonical) || !self.ordinary_folder(&canonical) {
            return Ok(None);
        }
        let mut known: HashSet<PathBuf> = HashSet::new();
        if let Some(own) = session_meta.project_root.as_deref()
            && let Ok(own) = std::fs::canonicalize(own)
        {
            known.insert(own);
        }
        for (_, entry) in self.scan()? {
            if let Some(root) = entry.project_root.as_deref()
                && let Ok(root) = std::fs::canonicalize(root)
            {
                known.insert(root);
            }
        }
        if known.iter().any(|root| canonical.starts_with(root)) && self.inputs(id) == Some(inputs) {
            self.finish_read(Some(canonical))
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
        let mut groups = self.ordinary_groups()?;
        self.add_isolated_groups(&mut groups);
        project_page(groups, params)
    }

    fn page_with_isolated(&self, params: &PageParams) -> Result<ProfilePage, HostError> {
        let selection = ProfileSessionSelection::from_page(params)?;
        if selection == ProfileSessionSelection::SystemOnly {
            return self.page(params);
        }
        let filter = PageFilter::new(params)?;
        let limit = clamp_limit(params.limit);
        let mut rows = self.list_rows(selection, limit + 1, |row| filter.accepts(row))?;
        for project in self.isolated_projects() {
            let isolated = self.part_rows(&project).unwrap_or_default();
            rows.extend(isolated.into_iter().filter(|row| filter.accepts(row)));
        }
        Ok(cut_page(
            newest_rows(rows.iter().collect(), limit + 1),
            limit,
        ))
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
            .find(|project| {
                project.badge.state == ProjectMemoryState::Isolated
                    && project.record.project_key() == project_key
            })
            .map(|project| ResolvedProject {
                project_key: project_key.to_owned(),
                label: wire_label(&project.record.name, project_key),
                project_root: project.record.canonical_root,
            }))
    }

    fn session_badge(&self, id: &SessionId) -> Result<Option<ProjectMemoryBadge>, HostError> {
        Ok(match session_part(&self.sessions_root, id) {
            Ok(Some(part)) => self.own_project(&part).map(|project| project.badge),
            Ok(None) => self
                .memory
                .as_ref()
                .and_then(|scope| scope.reader_badge(id)),
            Err(_) => None,
        })
    }

    fn bind_new_session(&self, id: &SessionId, project: &ResolvedProject) -> Result<(), HostError> {
        let folder = &project.project_root;
        if self.ordinary_folder(folder) {
            return Ok(());
        }
        let bound = self
            .memory
            .as_ref()
            .is_some_and(|scope| scope.bind(folder, None, &self.sessions_root, id));
        bound.then_some(()).ok_or_else(denied)
    }

    /// Ein Chat mit freigegebenem Wissen eines anderen Projekts wird nicht abgezweigt: seine
    /// Kopie wäre dort nicht als Leserin verzeichnet.
    fn bind_fork(&self, source: &SessionId, new: &SessionId) -> Result<(), HostError> {
        let part = session_part(&self.sessions_root, source).map_err(|_| denied())?;
        if let Some(scope) = &self.memory
            && scope.has_released_reads(part.as_ref(), source)
        {
            return Err(denied());
        }
        let Some(part) = part else {
            return Ok(());
        };
        let folder = self.part_workdir(source, &part).ok_or_else(denied)?;
        let bound = self
            .memory
            .as_ref()
            .is_some_and(|scope| scope.bind(&folder, Some(&part), &self.sessions_root, new));
        bound.then_some(()).ok_or_else(denied)
    }
}

/// Was dieser Index über Projekte mit eigenem Gedächtnis wissen muss, und für wen er handelt.
#[derive(Clone)]
pub(crate) struct ProjectScope {
    pub(crate) home: PathBuf,
    pub(crate) profile: String,
    /// Das Profil selbst oder genau die gehostete UIA in `instance`.
    pub(crate) principal: UiaPrincipal,
    pub(crate) part_base: PathBuf,
    /// `None`: der Host selbst. Antworten nennen diese Angabe unverändert.
    instance: Option<AssistantInstanceId>,
    other_session_roots: Vec<PathBuf>,
    /// Lässt immer nur eine Änderung zu, auch über [`Self::acting_for`] hinweg.
    changes: Arc<Mutex<CreateRequests>>,
}

/// Beantwortete Anfragen für normale Projekte; isolierte stehen in der Registry.
#[derive(Default)]
struct CreateRequests(VecDeque<CreateRequest>);

struct CreateRequest {
    id: String,
    name: String,
    instance: Option<AssistantInstanceId>,
    project: ProjectId,
}

impl CreateRequests {
    fn get(&self, id: &str) -> Option<&CreateRequest> {
        self.0.iter().find(|request| request.id == id)
    }

    fn remember(&mut self, request: CreateRequest) {
        if self.0.len() >= MAX_CREATE_REQUESTS {
            self.0.pop_front();
        }
        self.0.push_back(request);
    }
}

impl ProjectScope {
    fn open(home: &Path, other_session_roots: Vec<PathBuf>) -> Option<Self> {
        Self::open_as(home, None, other_session_roots)
    }

    /// Ohne `principal` handelt der Bereich für das aktive Profil.
    fn open_as(
        home: &Path,
        principal: Option<UiaPrincipal>,
        other_session_roots: Vec<PathBuf>,
    ) -> Option<Self> {
        let home = std::path::absolute(home).ok()?;
        let profile = harw_home::active_profile_name(&home);
        let principal = match principal {
            Some(principal) => principal,
            None => UiaPrincipal::profile_root(profile.as_str()).ok()?,
        };
        Some(Self {
            principal,
            part_base: harw_home::profile_dir(&home, &profile).ok()?,
            home,
            profile,
            instance: None,
            other_session_roots,
            changes: Arc::default(),
        })
    }

    /// Der Bereich einer gehosteten UIA für ihre Gespräche. `part_base` ist ihr geprüftes
    /// Instanzverzeichnis.
    pub(crate) fn hosted(
        home: &Path,
        principal: UiaPrincipal,
        part_base: PathBuf,
        instance: AssistantInstanceId,
    ) -> Option<Self> {
        let mut scope = Self::open_as(home, Some(principal), Vec::new())?;
        scope.part_base = part_base;
        scope.instance = Some(instance);
        Some(scope)
    }

    /// Derselbe Bereich im Namen einer gehosteten UIA, mit derselben Sperre.
    fn acting_for(
        &self,
        principal: UiaPrincipal,
        part_base: PathBuf,
        instance: AssistantInstanceId,
    ) -> Self {
        Self {
            principal,
            part_base,
            instance: Some(instance),
            ..self.clone()
        }
    }

    /// Alle Gespräche einer gehosteten UIA. Für den Host selbst ohne Bedeutung.
    pub(crate) fn hosted_transcripts(&self) -> PathBuf {
        self.part_base.join(HOSTED_TRANSCRIPTS)
    }

    fn lock(&self) -> MutexGuard<'_, CreateRequests> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn request(&self, folder: &Path) -> Option<MemoryRequest> {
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
    fn context(&self, folder: &Path) -> Option<ProjectMemoryContext> {
        harw_home::resolve_project_memory(&self.request(folder)?).ok()
    }

    fn is_ordinary(&self, folder: &Path) -> bool {
        self.context(folder).is_some_and(|context| {
            context.state() != MemoryState::Isolated && context.allows_turn()
        })
    }

    /// Eine fehlende Registry ist nur dann leer, wenn es nirgends Teile gibt, auch nicht bei
    /// gehosteten UIAs.
    pub(crate) fn records(&self) -> ProjectMemoryResult<Vec<ProjectRecord>> {
        let state = match ProjectRegistry::load(&self.home)? {
            RegistryState::Missing => {
                let bases =
                    crate::project_trust::hosted_part_bases(&self.home).ok_or_else(|| {
                        ProjectMemoryError::RegistryDamaged {
                            path: harw_home::project_registry_path(&self.home),
                            reason: "the file is missing and hosted assistants are not readable"
                                .to_owned(),
                        }
                    })?;
                ProjectRegistry::load_with_part_bases(&self.home, &bases)?
            }
            present => present,
        };
        Ok(match state {
            RegistryState::Missing => Vec::new(),
            RegistryState::Present(registry) => registry.records().to_vec(),
        })
    }

    pub(crate) fn part_store(&self) -> ProjectPartStore {
        ProjectPartStore::new(harw_home::project_parts_dir(&self.part_base))
    }

    /// Nur ein nachgeprüfter Ordner gilt als nutzbar.
    pub(crate) fn state_of(&self, record: &ProjectRecord) -> ProjectMemoryState {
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

    /// Der Name, unter dem ein Client die Jobs von `record` kennt.
    fn ledger_id(&self, record: &ProjectRecord) -> LedgerId {
        LedgerId::of_part(record.part_id(&self.principal).as_str())
    }

    /// Die Jobs von `record` in dem Teil, der diesem Host gehört. Legt nichts an; was sich
    /// nicht sicher prüfen lässt, ist [`ProjectLedger::Unread`].
    fn part_ledger(&self, record: &ProjectRecord) -> ProjectLedger {
        match self.state_of(record) {
            ProjectMemoryState::Isolated => {}
            ProjectMemoryState::Deleted => return ProjectLedger::Empty,
            _ => return ProjectLedger::Unread,
        }
        let Ok(part) = harw_memory::PartId::parse(record.part_id(&self.principal).as_str()) else {
            return ProjectLedger::Unread;
        };
        let store = self.part_store();
        match store.load(&part) {
            Ok(None) => return ProjectLedger::Empty,
            Ok(Some(stored))
                if stored.state() == harw_memory::PartState::Active
                    && stored.project().as_str() == record.id.as_str() => {}
            _ => return ProjectLedger::Unread,
        }
        let part_dir = store.part_dir(&part);
        match std::fs::symlink_metadata(part_dir.join("jobs")) {
            Ok(found) if found.is_dir() => ProjectLedger::Open(Arc::new(JobStore::new(&part_dir))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ProjectLedger::Empty,
            _ => ProjectLedger::Unread,
        }
    }

    /// Nur für ein isoliertes Projekt.
    fn badge(&self, record: &ProjectRecord) -> ProjectMemoryBadge {
        let state = self.state_of(record);
        ProjectMemoryBadge {
            state,
            project_id: wire_project(&record.id),
            part_id: wire::PartId::parse(record.part_id(&self.principal).as_str()).ok(),
            settings: self.settings(record, state),
            learned_in: None,
        }
    }

    /// Kennung eines gewöhnlichen Chats, dessen neues Wissen einem anderen Projekt gehört.
    fn reader_badge(&self, id: &SessionId) -> Option<ProjectMemoryBadge> {
        let found = harw_runtime::project_memory::released_reader(&self.home, &self.part_base, id)?;
        let key = found.source.project_key();
        Some(ProjectMemoryBadge {
            state: ProjectMemoryState::Ordinary,
            project_id: wire_project(&found.reading.id),
            part_id: None,
            settings: None,
            learned_in: Some(ProjectMemoryName {
                label: wire_label(&found.source.name, &key),
                project_key: key,
            }),
        })
    }

    /// Ob ein Chat freigegebenes Wissen eines anderen Projekts enthält; `part` ist sein
    /// eigener Teil. Was sich nicht prüfen lässt, zählt als ja.
    fn has_released_reads(&self, part: Option<&SessionPart>, id: &SessionId) -> bool {
        let root =
            part.map(|part| harw_home::project_parts_dir(&self.part_base).join(part.as_str()));
        harw_runtime::project_memory::has_released_reads(&self.part_base, root.as_deref(), id)
            .unwrap_or(true)
    }

    /// Schalter nur dort, wo der Host sie bestätigen kann.
    pub(crate) fn settings(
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
    fn bind(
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
    fn profile_dirs(&self) -> Option<Vec<PathBuf>> {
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

    /// Teile von `project` oder, ohne Angabe, aller Projekte.
    fn parts(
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
        let hosted = crate::project_trust::hosted_part_bases(&self.home)?;
        for dir in self.profile_dirs()?.into_iter().chain(hosted) {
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

/// Ein sichtbares isoliertes Projekt mit seinem geprüften Zustand.
struct IsolatedProject {
    record: ProjectRecord,
    badge: ProjectMemoryBadge,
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

/// Was die Registry zu einem Schlüssel ohne sichtbare Session sagt.
enum Registered {
    No,
    Ordinary(ResolvedProject),
    /// Isoliert, nicht erreichbar oder nicht prüfbar.
    Refused,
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

impl FsProfileIndex {
    fn scope(&self) -> Result<&ProjectScope, HostError> {
        self.memory.as_ref().ok_or(HostError::NotFound)
    }

    /// Ob `folder` ein gewöhnliches, nutzbares Projekt ist. Ohne Kenntnis des Homes
    /// genügt eine Marke, um ihn abzulehnen.
    fn ordinary_folder(&self, folder: &Path) -> bool {
        match &self.memory {
            Some(scope) => scope.is_ordinary(folder),
            None => !may_be_marked(folder),
        }
    }

    /// Ein registriertes gewöhnliches Projekt direkt unter `new_project_root` ist auch
    /// ohne Session erreichbar: ein Client hat es gerade angelegt, und sein Ordner war über
    /// den Namen schon immer erreichbar. Jeder andere Eintrag bleibt verschlossen.
    fn registered_project(&self, key: &str) -> Registered {
        let Some(scope) = &self.memory else {
            return Registered::No;
        };
        let Ok(records) = scope.records() else {
            return Registered::Refused;
        };
        let Some(record) = records.iter().find(|record| record.project_key() == key) else {
            return Registered::No;
        };
        let root = &record.canonical_root;
        let parent = self
            .options
            .new_project_root
            .as_deref()
            .and_then(|parent| std::fs::canonicalize(parent).ok());
        if record.is_isolated()
            || parent.is_none()
            || root.parent() != parent.as_deref()
            || std::fs::canonicalize(root).ok().as_ref() != Some(root)
            || !self.within_share_roots(root)
            || !self.ordinary_folder(root)
        {
            return Registered::Refused;
        }
        Registered::Ordinary(ResolvedProject {
            project_key: key.to_owned(),
            label: wire_label(&record.name, key),
            project_root: root.clone(),
        })
    }

    // -----------------------------------------------------------------------
    // Listen
    // -----------------------------------------------------------------------

    /// Gewöhnliche Projekte mit mindestens einer sichtbaren Session.
    fn ordinary_groups(&self) -> Result<BTreeMap<String, ProjectGroup>, HostError> {
        let entries = self.scan()?;
        let mut groups: BTreeMap<String, ProjectGroup> = BTreeMap::new();
        for (_, entry) in &entries {
            let Some(row) = entry.row.as_ref().filter(|_| entry.visible) else {
                continue;
            };
            if row.archived || row.is_system() {
                continue;
            }
            let key = row.project_key.clone().unwrap_or_default();
            let group = groups.entry(key.clone()).or_insert_with(|| ProjectGroup {
                label: if key.is_empty() {
                    NO_PROJECT_LABEL.to_owned()
                } else {
                    label_for(None, &key)
                },
                root: None,
                count: 0,
                last: row.updated_at,
                newest_root_at: None,
                memory: None,
            });
            group.count = group.count.saturating_add(1);
            group.last = group.last.max(row.updated_at);
            if let Some(root) = &entry.project_root
                && !key.is_empty()
                && group.newest_root_at.is_none_or(|at| row.updated_at >= at)
            {
                group.root = Some(root.clone());
                group.newest_root_at = Some(row.updated_at);
                group.label = label_for(Some(root), &key);
            }
        }
        Ok(groups)
    }

    /// Ergänzt isolierte Projekte, auch ohne Session, und gesperrte Ordner.
    fn add_isolated_groups(&self, groups: &mut BTreeMap<String, ProjectGroup>) {
        for project in self.isolated_projects() {
            let Some(rows) = self.part_rows(&project) else {
                continue;
            };
            let current = rows.iter().filter(|row| !row.archived);
            let root = project.record.canonical_root.clone();
            let key = project.record.project_key();
            let group = ProjectGroup {
                label: wire_label(&project.record.name, &key),
                count: u32::try_from(current.clone().count()).unwrap_or(u32::MAX),
                last: current
                    .map(|row| row.updated_at)
                    .max()
                    .unwrap_or_else(|| folder_time(&root)),
                root: Some(root),
                newest_root_at: None,
                memory: Some(project.badge),
            };
            groups.insert(key, group);
        }
        let Some((scope, records)) = self.listed_records() else {
            return;
        };
        for folder in self.locked_folders(scope, &records) {
            let badge = ProjectMemoryBadge {
                state: ProjectMemoryState::Locked,
                project_id: wire_project(&folder.project),
                part_id: None,
                settings: None,
                learned_in: None,
            };
            match groups.entry(folder.key) {
                // Frühere Sessions des Ordners oder das Projekt selbst.
                GroupEntry::Occupied(mut known) => {
                    known.get_mut().memory.get_or_insert(badge);
                }
                GroupEntry::Vacant(new) => {
                    let label = label_for(Some(&folder.root), new.key());
                    new.insert(ProjectGroup {
                        label,
                        count: 0,
                        last: folder_time(&folder.root),
                        root: Some(folder.root),
                        newest_root_at: None,
                        memory: Some(badge),
                    });
                }
            }
        }
    }

    /// Registry für Listen: eine unlesbare lässt nur die isolierten Projekte aus.
    fn listed_records(&self) -> Option<(&ProjectScope, Vec<ProjectRecord>)> {
        let scope = self.memory.as_ref()?;
        match scope.records() {
            Ok(records) => Some((scope, records)),
            Err(_) => {
                tracing::warn!("profile index: project registry is not readable");
                None
            }
        }
    }

    /// Ein Projekt außerhalb der geteilten Wurzeln gibt es hier nicht, wie in den Listen.
    fn shows_jobs_of(&self, record: &ProjectRecord) -> bool {
        record.is_isolated() && self.within_share_roots(&record.canonical_root)
    }

    fn isolated_projects(&self) -> Vec<IsolatedProject> {
        let Some((scope, records)) = self.listed_records() else {
            return Vec::new();
        };
        records
            .into_iter()
            .filter(|record| {
                record.is_isolated() && self.within_share_roots(&record.canonical_root)
            })
            .map(|record| IsolatedProject::of(scope, record))
            .collect()
    }

    /// Das nutzbare Projekt, dessen Teil für diesen Host `part` ist.
    fn own_project(&self, part: &SessionPart) -> Option<IsolatedProject> {
        let (scope, records) = self.listed_records()?;
        let record = records.into_iter().find(|record| {
            record.is_isolated()
                && self.within_share_roots(&record.canonical_root)
                && record.part_id(&scope.principal).as_str() == part.as_str()
        })?;
        Some(IsolatedProject::of(scope, record))
            .filter(|project| project.badge.state == ProjectMemoryState::Isolated)
    }

    /// Sichtbare Zeilen eines Projekts, auch archivierte. `None`, wenn sein Teil nicht
    /// vollständig lesbar ist.
    fn part_rows(&self, project: &IsolatedProject) -> Option<Vec<ProfileRow>> {
        if project.badge.state != ProjectMemoryState::Isolated {
            return Some(Vec::new());
        }
        let ids = SessionPart::parse(&project.part)
            .ok()
            .and_then(|part| list_sessions(&self.sessions_root, Some(&part)).ok());
        if ids.is_none() {
            tracing::warn!("profile index: sessions of an isolated project are not readable");
        }
        Some(
            ids?.iter()
                .filter_map(|id| self.part_row(project, id))
                .collect(),
        )
    }

    /// Schlüssel und Name kommen aus der Registry, nie aus dem Sidecar.
    fn part_row(&self, project: &IsolatedProject, id: &SessionId) -> Option<ProfileRow> {
        let inputs = || -> Option<(FileSig, Option<FileSig>)> {
            let jsonl = TranscriptStore::new(&self.sessions_root)
                .transcript_path(id)
                .ok()?;
            let sidecar = meta::meta_path(&self.sessions_root, id);
            Some((FileSig::read(&jsonl).ok()??, FileSig::read(&sidecar).ok()?))
        };
        let (sig, meta_sig) = inputs()?;
        let entry = self.build_entry(id, sig, meta_sig, None, None);
        if !entry.visible || inputs() != Some((sig, meta_sig)) {
            return None;
        }
        let mut row = entry.row.filter(|row| !row.is_system())?;
        let key = project.record.project_key();
        row.project_label = Some(wire_label(&project.record.name, &key));
        row.project_key = Some(key);
        Some(row)
    }

    /// Ordner einer gebundenen Session; `None`, sobald irgendetwas nicht passt.
    fn part_workdir(&self, id: &SessionId, part: &SessionPart) -> Option<PathBuf> {
        let scope = self.memory.as_ref()?;
        let saved = meta::load_for_catalog(&self.sessions_root, id).ok()??;
        let dir = saved.project_root.or(saved.cwd)?;
        let canonical = std::fs::canonicalize(&dir).ok()?;
        let context = scope.context(&canonical)?;
        (canonical == dir
            && canonical.is_dir()
            && self.within_share_roots(&canonical)
            && context.state() == MemoryState::Isolated
            && context
                .part()
                .is_some_and(|own| own.as_str() == part.as_str()))
        .then_some(canonical)
    }

    /// Ordner, die wegen eines isolierten Projekts gesperrt sind: das Projekt selbst,
    /// verschobene oder kopierte Ordner unter `new_project_root` und eigenständige Ordner
    /// direkt in einem Projekt.
    fn locked_folders(&self, scope: &ProjectScope, records: &[ProjectRecord]) -> Vec<LockedFolder> {
        let isolated = || records.iter().filter(|record| record.is_isolated());
        let mut candidates: Vec<PathBuf> = isolated()
            .map(|record| record.canonical_root.clone())
            .collect();
        if let Some(parent) = self
            .options
            .new_project_root
            .as_deref()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
        {
            candidates.extend(subfolders(&parent).filter(|folder| may_be_marked(folder)));
        }
        for root in isolated().flat_map(ProjectRecord::roots) {
            candidates.extend(subfolders(root).filter(|folder| {
                std::fs::symlink_metadata(folder.join(harw_home::project_dir_name())).is_ok()
            }));
        }
        let mut seen = HashSet::new();
        candidates.retain(|folder| self.within_share_roots(folder) && seen.insert(folder.clone()));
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
            record.project_key() == key && self.within_share_roots(&record.canonical_root)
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
                label: label_for(Some(&folder.root), key),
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
            instance_id: scope.instance.clone(),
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

    fn record_view(scope: &ProjectScope, record: ProjectRecord) -> ProjectMemoryView {
        Self::view_of(
            scope,
            &KnownProject {
                key: record.project_key(),
                label: record.name.clone(),
                root: record.canonical_root.clone(),
                record: Some(record),
                locked: false,
            },
        )
    }

    /// Name eines vorhandenen Ordners, wenn er gezeigt werden darf.
    fn shown_folder(&self, folder: &Path) -> Option<ProjectMemoryName> {
        let root = std::fs::canonicalize(folder).ok()?;
        // Statt des Projekts kann hier ein Git-Verzeichnis genannt sein.
        if !root.is_dir() || root.ends_with(".git") || !self.within_share_roots(&root) {
            return None;
        }
        let key = project_key(&root);
        Some(ProjectMemoryName {
            label: wire_label(&label_for(Some(&root), &key), &key),
            project_key: key,
        })
    }

    /// Ordner für ein neues Projekt namens `name`; angelegt wird er hier nicht.
    fn new_project_folder(&self, name: &str) -> Option<PathBuf> {
        let parent = std::fs::canonicalize(self.options.new_project_root.as_deref()?).ok()?;
        let folder = parent.join(folder_slug(name));
        (parent.is_dir() && self.within_share_roots(&folder)).then_some(folder)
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
            if request.name != params.name || request.instance != params.instance_id {
                return Ok(refused(ProjectCreateRefusal::RequestMismatch));
            }
            let record = records
                .iter()
                .find(|record| record.id == request.project && !record.is_isolated());
            return Ok(match record {
                Some(record) => created(Self::record_view(scope, record.clone())),
                None => refused(ProjectCreateRefusal::Unavailable),
            });
        }
        if created_by(records, &params.request_id).is_some() {
            return Ok(refused(ProjectCreateRefusal::RequestMismatch));
        }
        let Some(folder) = self.new_project_folder(&params.name) else {
            return Ok(refused(ProjectCreateRefusal::Unavailable));
        };
        match std::fs::symlink_metadata(&folder) {
            Ok(_) => {
                return Ok(ProjectCreateResult::Refused {
                    reason: ProjectCreateRefusal::KnownProject,
                    existing: self.shown_folder(&folder),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(refused(ProjectCreateRefusal::Unavailable)),
        }
        admitted()?;
        if std::fs::create_dir(&folder).is_err() {
            return Ok(refused(ProjectCreateRefusal::Unavailable));
        }
        if admitted().is_err() {
            return Ok(ProjectCreateResult::Unknown);
        }
        match register_ordinary(&scope.home, &folder, &params.name) {
            Ok(record) if record.canonical_root == folder && !record.is_isolated() => {
                requests.remember(CreateRequest {
                    id: params.request_id.clone(),
                    name: params.name.clone(),
                    instance: params.instance_id.clone(),
                    project: record.id.clone(),
                });
                Ok(created(Self::record_view(scope, record)))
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
        let Some(folder) = self.new_project_folder(&params.name) else {
            return Ok(Done(refused(ProjectCreateRefusal::Unavailable)));
        };
        let earlier = created_by(records, &params.request_id);
        let finished = earlier.is_some_and(|record| record.pending.is_none());
        let widens = params.read_general || params.read_projects || params.released;
        if widens && !confirmed && !finished {
            return Ok(ConfirmFirst);
        }
        // Eine Wiederholung prüft den Ordner nicht noch einmal.
        let inventory = if earlier.is_some() {
            SessionInventory::incomplete()
        } else {
            self.session_inventory(scope, records)
        };
        let mut made = false;
        if earlier.is_none() {
            match std::fs::symlink_metadata(&folder) {
                Ok(found) if found.is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    admitted()?;
                    if std::fs::create_dir(&folder).is_err() {
                        return Ok(Done(refused(ProjectCreateRefusal::Unavailable)));
                    }
                    made = true;
                }
                _ => return Ok(Done(refused(ProjectCreateRefusal::Unavailable))),
            }
        }
        // Nur der eigene, noch leere Ordner verschwindet wieder.
        let drop_folder = || {
            if made {
                let _ = std::fs::remove_dir(&folder);
            }
        };
        if !finished && let Err(error) = admitted() {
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
        let view = Self::record_view(scope, record);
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
                .within_share_roots(&record.canonical_root)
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

    /// Alle Session-Speicher des Homes; `None`, wenn einer nicht bestimmbar ist.
    fn session_roots(&self, scope: &ProjectScope) -> Option<Vec<PathBuf>> {
        let mut roots = vec![self.sessions_root.clone()];
        roots.extend(scope.other_session_roots.iter().cloned());
        // Ein unlesbares Profil kann Sessions haben, darum gibt es dafür keine Vorgabe.
        roots.extend(crate::project_trust::all_session_roots(&scope.home)?);
        let mut seen = HashSet::new();
        roots.retain(|root| seen.insert(canonical_or_plain(root.clone())));
        Some(roots)
    }

    /// Alle Speicher, in denen Chats des Teils von `scope` liegen können; `None`, wenn einer
    /// nicht bestimmbar ist. Eine gehostete UIA hat genau einen.
    fn chat_roots(&self, scope: &ProjectScope) -> Option<Vec<PathBuf>> {
        if scope.instance.is_some() {
            return Some(vec![scope.hosted_transcripts()]);
        }
        self.session_roots(scope)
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
        // Ein Gespräch einer gehosteten UIA nennt keinen Ordner. Ein Eintrag hier würde nur
        // abgeleitete Metadaten in ihr Verzeichnis schreiben.
        let hosted: HashSet<PathBuf> = crate::project_trust::hosted_session_roots(&scope.home)?
            .into_iter()
            .map(canonical_or_plain)
            .collect();
        let mut moves = Vec::new();
        for sessions_root in self.session_roots(scope)? {
            if hosted.contains(&canonical_or_plain(sessions_root.clone())) {
                continue;
            }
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
        let roots = self.chat_roots(scope).ok_or(Stop::Unavailable)?;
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
        steps.run(|| {
            crate::project_trust::stop_part_jobs(&store.part_dir(part))
                .map_err(|_| StepError::Other)
        })?;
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
    /// festhält, auch für Chats, die der Host nicht kennt.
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

    /// Setzt ein vom Besitzer bestätigtes Löschen des Teils von `scope` fort.
    fn resume_delete(
        &self,
        scope: &ProjectScope,
        steps: &mut Steps<'_>,
        project: &ProjectId,
        delete: &PendingDelete,
    ) -> Result<ProjectRecord, Stop> {
        let part = harw_home::PartId::derive(project, &scope.principal);
        let part = harw_memory::PartId::parse(part.as_str()).map_err(|_| Stop::Unavailable)?;
        // Ist ein Speicher nicht bestimmbar, bleibt das Löschen offen.
        let chats = delete
            .include_chats
            .then(|| self.chat_roots(scope).ok_or(Stop::Unavailable))
            .transpose()?;
        Self::ensure_part(scope, steps, project, &part)?;
        Self::finish_part_delete(
            scope,
            steps,
            project,
            &part,
            &delete.operation,
            chats.as_deref(),
        )
    }

    /// Setzt beim Start unterbrochene Ordnerwechsel und Löschungen fort, auch die einer hier
    /// geführten UIA. Eine offene Anlage bleibt gesperrt, bis ihre Anfrage wiederholt wird.
    pub(crate) fn resume_project_memory(&self) {
        let Some(scope) = &self.memory else {
            return;
        };
        let _changes = scope.lock();
        let Ok(pending) = pending_operations(&scope.home) else {
            tracing::warn!("profile index: interrupted project changes are not readable");
            return;
        };
        // `pending_operations` kennt keine gehosteten UIAs: eine verlorene Registry sähe dort
        // leer aus. Erst dieser Aufruf erkennt sie.
        if scope.records().is_err() {
            tracing::warn!("profile index: project registry is not readable");
            return;
        }
        let admitted = || -> Result<(), HostError> { Ok(()) };
        for work in pending {
            let mut steps = Steps::new(&admitted);
            let resumed = match work {
                PendingWork::Relink(work) => self.finish_move(scope, &mut steps, &work),
                PendingWork::Delete {
                    project,
                    principal,
                    delete,
                } if principal == scope.principal => {
                    self.resume_delete(scope, &mut steps, &project, &delete)
                }
                PendingWork::Delete {
                    project,
                    principal,
                    delete,
                } if matches!(principal, UiaPrincipal::Hosted { .. }) => self
                    .acting_as(scope, &principal)
                    .ok_or(Stop::Unavailable)
                    .and_then(|acting| self.resume_delete(&acting, &mut steps, &project, &delete)),
                _ => continue,
            };
            if resumed.is_err() {
                tracing::warn!("profile index: an interrupted project change is still open");
            }
        }
    }
}

/// Warum eine Änderung nicht zu Ende ging.
enum Stop {
    /// Nicht mehr zugelassen, bevor etwas geschrieben wurde.
    Refused(HostError),
    /// Nichts geändert: das Projekt hat inzwischen diese Revision.
    Conflict(u64),
    /// Nichts geändert.
    Unavailable,
    /// Ein Schritt kann gewirkt haben.
    Uncertain,
}

/// Fehler eines einzelnen Schritts.
enum StepError {
    Memory(ProjectMemoryError),
    Other,
}

impl From<ProjectMemoryError> for StepError {
    fn from(error: ProjectMemoryError) -> Self {
        Self::Memory(error)
    }
}

impl From<ProjectPartError> for StepError {
    fn from(_: ProjectPartError) -> Self {
        Self::Other
    }
}

impl From<SessionStoreError> for StepError {
    fn from(_: SessionStoreError) -> Self {
        Self::Other
    }
}

/// Die dauerhaften Schritte einer Änderung. Jeder wird direkt vorher zugelassen, und nach
/// dem ersten heißt kein Fehler mehr "nichts geändert".
struct Steps<'a> {
    admitted: Admitted<'a>,
    begun: bool,
}

impl<'a> Steps<'a> {
    fn new(admitted: Admitted<'a>) -> Self {
        Self {
            admitted,
            begun: false,
        }
    }

    fn run<T, E: Into<StepError>>(
        &mut self,
        step: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, Stop> {
        if let Err(error) = (self.admitted)() {
            return Err(if self.begun {
                Stop::Uncertain
            } else {
                Stop::Refused(error)
            });
        }
        match step().map_err(Into::into) {
            Ok(value) => {
                self.begun = true;
                Ok(value)
            }
            Err(StepError::Memory(error)) if !self.begun && is_definite(&error) => {
                Err(match error {
                    ProjectMemoryError::RevisionConflict { actual, .. } => Stop::Conflict(actual),
                    _ => Stop::Unavailable,
                })
            }
            Err(_) => Err(Stop::Uncertain),
        }
    }
}

/// Bei einem Dateisystemfehler ist offen, ob der Schritt schon gespeichert war.
fn is_definite(error: &ProjectMemoryError) -> bool {
    !matches!(error, ProjectMemoryError::Home(_))
}

/// Was eine Änderung geworden ist, als Antwort. Fehlertexte bleiben hier.
fn change_outcome(
    result: Result<ProjectMemoryView, Stop>,
) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
    Ok(ProjectMemoryOutcome::Done(match result {
        Ok(memory) => ProjectMemoryChange::Applied {
            memory: Box::new(memory),
        },
        Err(Stop::Refused(error)) => return Err(error),
        Err(Stop::Conflict(revision)) => ProjectMemoryChange::Conflict { revision },
        Err(Stop::Unavailable) => ProjectMemoryChange::Unavailable,
        Err(Stop::Uncertain) => ProjectMemoryChange::Unknown,
    }))
}

impl ProjectMemoryAuthority for FsProfileIndex {
    fn create(
        &self,
        params: &wire::ProjectCreateParams,
        confirmed: bool,
        admitted: Admitted<'_>,
    ) -> Result<ProjectMemoryOutcome<ProjectCreateResult>, HostError> {
        let own = self.scope()?;
        // Erst sperren, dann lesen: sonst fehlt einer Wiederholung, was die erste Anfrage
        // gerade noch angelegt hat.
        let mut requests = own.lock();
        let unavailable = || {
            Ok(ProjectMemoryOutcome::Done(refused(
                ProjectCreateRefusal::Unavailable,
            )))
        };
        let Ok(records) = own.records() else {
            return unavailable();
        };
        let Ok(scope) = self.acting(own, params.instance_id.as_ref()) else {
            return unavailable();
        };
        let scope = &*scope;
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
        Ok(Self::view_of(&scope, &known))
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
        let own = self.scope()?;
        let _changes = own.lock();
        let Some((scope, known, released)) =
            self.change_target(own, &params.target)?
                .and_then(|(scope, known)| {
                    let released = released_sources(&scope.home, &scope.principal).ok()?;
                    Some((scope, known, released))
                })
        else {
            return change_outcome(Err(Stop::Unavailable));
        };
        let scope = &*scope;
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
        if moved == folder.nested {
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
                        .map(|record| Self::record_view(scope, record)),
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
        let own = self.scope()?;
        let _changes = own.lock();
        let Some((scope, known)) = self.change_target(own, &params.target)? else {
            return change_outcome(Err(Stop::Unavailable));
        };
        let scope = &*scope;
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
        // Vor der Rückfrage und noch einmal mit der Bestätigung, vor dem ersten Schritt. Bei
        // einer gehosteten UIA auch ohne `delete_chats`: läuft dort ein Zug, wird abgelehnt.
        let chats = match (params.delete_chats || scope.instance.is_some())
            .then(|| self.idle_chat_roots(scope, &part))
            .transpose()
        {
            Ok(chats) => chats.filter(|_| params.delete_chats),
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
            Ok(Self::record_view(scope, deleted))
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

// Übersicht und Entscheidungen rufen dies auf, während der Host seine Entscheidungssperre
// hält; Änderungen an Projekten nehmen erst `ProjectScope::lock` und dann diese. Darum nimmt
// hier nichts `ProjectScope::lock`.
impl ProjectJobLedgers for FsProfileIndex {
    fn list(&self) -> ProjectLedgerList {
        let mut ledgers = ProjectLedgerList::default();
        let Some(scope) = &self.memory else {
            return ledgers;
        };
        let Ok(records) = scope.records() else {
            tracing::warn!("profile index: project registry is not readable");
            ledgers.unread = true;
            return ledgers;
        };
        for record in records.iter().filter(|record| self.shows_jobs_of(record)) {
            match scope.part_ledger(record) {
                ProjectLedger::Open(store) => ledgers.open.push((scope.ledger_id(record), store)),
                ProjectLedger::Unread => ledgers.unread = true,
                ProjectLedger::Empty | ProjectLedger::Unknown => {}
            }
        }
        ledgers
    }

    fn open(&self, id: &LedgerId) -> ProjectLedger {
        let Some(scope) = &self.memory else {
            return ProjectLedger::Unknown;
        };
        let Ok(records) = scope.records() else {
            return ProjectLedger::Unread;
        };
        records
            .iter()
            .find(|record| self.shows_jobs_of(record) && scope.ledger_id(record) == *id)
            .map_or(ProjectLedger::Unknown, |record| scope.part_ledger(record))
    }
}

impl FsProfileIndex {
    /// Der Bereich, für den eine Anfrage gilt: ohne `instance` der eigene, sonst der dieser
    /// gehosteten UIA. Nie der eigene als Ersatz.
    ///
    /// # Errors
    /// `NotFound`, wenn es die UIA hier nicht eindeutig gibt oder dieser Index keine führt.
    fn acting<'a>(
        &self,
        own: &'a ProjectScope,
        instance: Option<&AssistantInstanceId>,
    ) -> Result<Cow<'a, ProjectScope>, HostError> {
        if instance.is_none() {
            return Ok(Cow::Borrowed(own));
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        if let (Some(hosted), Some(id)) = (&self.hosted, instance) {
            let found = hosted.find(id)?;
            return Ok(Cow::Owned(own.acting_for(
                found.principal,
                found.directory,
                found.key.instance_id,
            )));
        }
        Err(HostError::NotFound)
    }

    /// Der Bereich der gehosteten UIA `principal`, nur um ein bestätigtes Löschen
    /// fortzusetzen. `None`: hier gibt es sie gerade nicht oder ihr Verzeichnis fehlt.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn acting_as(&self, own: &ProjectScope, principal: &UiaPrincipal) -> Option<ProjectScope> {
        let found = self.hosted.as_ref()?.by_principal(principal).ok()??;
        Some(own.acting_for(found.principal, found.directory, found.key.instance_id))
    }

    /// Ohne Onion-Teil führt dieser Host keine UIA.
    #[cfg(not(all(target_os = "linux", feature = "onion")))]
    fn acting_as(&self, _: &ProjectScope, _: &UiaPrincipal) -> Option<ProjectScope> {
        None
    }

    /// # Errors
    /// `NotFound` für einen unbekannten Schlüssel oder eine unbekannte gehostete UIA.
    fn read_target(
        &self,
        target: &wire::ProjectMemoryTarget,
    ) -> Result<(Cow<'_, ProjectScope>, KnownProject), HostError> {
        let own = self.scope()?;
        let records = own.records().map_err(|_| registry_unreadable())?;
        let scope = self.acting(own, target.instance_id.as_ref())?;
        let known = self
            .known_project(&scope, &records, &target.project_key)?
            .ok_or(HostError::NotFound)?;
        Ok((scope, known))
    }

    /// Wie [`Self::read_target`]; `None` steht für jeden Grund, nichts zu ändern.
    fn change_target<'a>(
        &self,
        own: &'a ProjectScope,
        target: &wire::ProjectMemoryTarget,
    ) -> Result<Option<(Cow<'a, ProjectScope>, KnownProject)>, HostError> {
        let Ok(records) = own.records() else {
            return Ok(None);
        };
        let Ok(scope) = self.acting(own, target.instance_id.as_ref()) else {
            return Ok(None);
        };
        let known = self.known_project(&scope, &records, &target.project_key)?;
        Ok(known.map(|known| (scope, known)))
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

fn canonical_or_plain(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

fn denied() -> HostError {
    HostError::Denied(DENIED_PROJECT_MEMORY.into())
}

fn registry_unreadable() -> HostError {
    HostError::Storage("project registry unreadable".to_owned())
}

pub(crate) fn wire_project(id: &ProjectId) -> Option<wire::ProjectId> {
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
pub(crate) fn wire_label(label: &str, fallback: &str) -> String {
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

fn folder_time(folder: &Path) -> Timestamp {
    std::fs::metadata(folder)
        .and_then(|found| found.modified())
        .ok()
        .and_then(|modified| Timestamp::try_from(modified).ok())
        .unwrap_or(Timestamp::UNIX_EPOCH)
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

/// Ein Projekt der Liste, bevor gefiltert und geblättert wird.
struct ProjectGroup {
    label: String,
    root: Option<PathBuf>,
    count: u32,
    last: Timestamp,
    newest_root_at: Option<Timestamp>,
    memory: Option<ProjectMemoryBadge>,
}

/// Filtert, sortiert und blättert die gesammelten Projekte.
fn project_page(
    groups: BTreeMap<String, ProjectGroup>,
    params: &ProjectsParams,
) -> Result<ProjectPage, HostError> {
    let mut label_counts: HashMap<&str, usize> = HashMap::new();
    for group in groups.values() {
        *label_counts.entry(group.label.as_str()).or_default() += 1;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut summaries: Vec<ProjectSummary> = groups
        .iter()
        .map(|(key, group)| {
            let collides = label_counts.get(group.label.as_str()).copied().unwrap_or(0) > 1;
            ProjectSummary {
                project_key: key.clone(),
                label: group.label.clone(),
                path_hint: if collides {
                    group
                        .root
                        .as_deref()
                        .and_then(|root| path_hint(root, home.as_deref()))
                } else {
                    None
                },
                session_count: group.count,
                last_activity: group.last,
                active_count: 0,
                memory: group.memory.clone(),
            }
        })
        .collect();

    let query = params.query.as_deref().map(str::trim).unwrap_or_default();
    if !query.is_empty() {
        let needle = query.to_lowercase();
        summaries.retain(|summary| {
            summary.label.to_lowercase().contains(&needle)
                || summary
                    .path_hint
                    .as_deref()
                    .is_some_and(|hint| hint.to_lowercase().contains(&needle))
        });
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

/// Bedingungen einer Session-Seite außer der Auswahl nach Zweck.
struct PageFilter<'a> {
    params: &'a PageParams,
    cursor: Option<(Timestamp, String)>,
    needle: String,
}

impl<'a> PageFilter<'a> {
    fn new(params: &'a PageParams) -> Result<Self, HostError> {
        let cursor = params
            .cursor
            .as_deref()
            .map(|cursor| {
                decode_cursor(cursor)
                    .ok_or_else(|| HostError::Protocol("invalid cursor".to_owned()))
            })
            .transpose()?;
        let needle = params
            .query
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        Ok(Self {
            params,
            cursor,
            needle,
        })
    }

    fn accepts(&self, row: &ProfileRow) -> bool {
        if row.archived && !self.params.include_archived {
            return false;
        }
        if let Some(wanted) = self.params.project_key.as_deref()
            && row.project_key.as_deref().unwrap_or_default() != wanted
        {
            return false;
        }
        if let Some((at, key)) = &self.cursor {
            let ms = row.updated_at.as_millisecond();
            let cur_ms = at.as_millisecond();
            if ms > cur_ms || (ms == cur_ms && row.session_id.as_str() >= key.as_str()) {
                return false;
            }
        }
        self.needle.is_empty()
            || row.title.to_lowercase().contains(&self.needle)
            || row
                .first_message
                .as_deref()
                .is_some_and(|text| text.to_lowercase().contains(&self.needle))
    }
}

/// `rows` enthält höchstens eine Zeile mehr als `limit`; sie belegt eine weitere Seite.
fn cut_page(mut rows: Vec<ProfileRow>, limit: usize) -> ProfilePage {
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if has_more {
        rows.last()
            .map(|last| encode_cursor(last.updated_at, last.session_id.as_str()))
    } else {
        None
    };
    ProfilePage { rows, next_cursor }
}

// Erst nach allen Filtern die gewünschte Seite auswählen. Die Session-ID
// macht die Reihenfolge auch bei gleicher Cursor-Millisekunde eindeutig.
fn newest_rows(mut rows: Vec<&ProfileRow>, limit: usize) -> Vec<ProfileRow> {
    let newest_first = |a: &&ProfileRow, b: &&ProfileRow| {
        b.updated_at
            .as_millisecond()
            .cmp(&a.updated_at.as_millisecond())
            .then_with(|| b.session_id.as_str().cmp(a.session_id.as_str()))
    };
    if rows.len() > limit {
        rows.select_nth_unstable_by(limit, newest_first);
        rows.truncate(limit);
    }
    rows.sort_unstable_by(newest_first);
    rows.into_iter().cloned().collect()
}

fn clamp_limit(limit: Option<u32>) -> usize {
    match limit {
        None | Some(0) => DEFAULT_LIMIT,
        Some(n) => usize::try_from(n).unwrap_or(MAX_LIMIT).min(MAX_LIMIT),
    }
}

/// Nur ein einzelner, harmloser Dateiname (kein Pfadtrick).
fn is_plain_component(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains(['/', '\\', '\0'])
}

/// Anzeige-Name: Basename von `project_root`, sonst Teil vor dem letzten `-<12 hex>` im Schlüssel.
fn label_for(root: Option<&Path>, key: &str) -> String {
    if key.is_empty() {
        return NO_PROJECT_LABEL.to_owned();
    }
    if let Some(name) = root
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
    {
        return name;
    }
    key_prefix(key).unwrap_or(key).to_owned()
}

/// Namensteil eines Schlüssels in der Form von [`project_key`]: `<name>-<12 hex>`.
fn key_prefix(key: &str) -> Option<&str> {
    let (prefix, hash) = key.rsplit_once('-')?;
    let hashed = hash.len() == 12 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (hashed && !prefix.is_empty()).then_some(prefix)
}

/// `~/…/<eltern>/<name>` (HOME ersetzt) bzw. `…/<eltern>/<name>` außerhalb von HOME.
fn path_hint(root: &Path, home: Option<&Path>) -> Option<String> {
    let name = root.file_name()?.to_string_lossy().into_owned();
    let parent = root
        .parent()
        .and_then(Path::file_name)
        .map(|parent| parent.to_string_lossy().into_owned());
    if let Some(home) = home.filter(|home| !home.as_os_str().is_empty())
        && let Ok(rest) = root.strip_prefix(home)
    {
        if rest.components().count() <= 1 {
            return Some(format!("~/{name}"));
        }
        return Some(match parent {
            Some(parent) => format!("~/…/{parent}/{name}"),
            None => format!("~/…/{name}"),
        });
    }
    Some(match parent {
        Some(parent) => format!("…/{parent}/{name}"),
        None => format!("…/{name}"),
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::time::{Duration, Instant};

    use harw_session_store::record::{RecordKind, TranscriptRecord};
    use harw_session_store::store::TranscriptStore;
    use harw_session_store::{HolderKind, SessionLease, SessionPurpose};
    use harw_types::ThreadRef;

    use super::*;
    use crate::runtime_entry::memory_fixture::World;

    type TestResult = Result<(), Box<dyn Error>>;

    fn record_line(id: &str, thread: &str) -> String {
        format!(
            "{{\"session_id\":\"{id}\",\"thread\":\"{thread}\",\"sequence\":0,\
             \"recorded_at\":\"2026-01-01T00:00:00Z\",\"kind\":\"turn\",\"payload\":{{}}}}\n"
        )
    }

    #[derive(Default)]
    struct Spec<'a> {
        thread: &'a str,
        turns: u64,
        first: Option<&'a str>,
        title: Option<&'a str>,
        project: Option<(&'a str, &'a str)>,
        cwd: Option<&'a str>,
        archived: bool,
    }

    fn write_meta(root: &Path, id: &str, spec: &Spec<'_>) -> TestResult {
        let mut value = serde_json::json!({
            "version": 1,
            "session_id": id,
            "title": spec.title,
            "title_source": "none",
            "created_at": "2020-01-01T00:00:00Z",
            "last_opened_at": "2020-01-01T00:00:00Z",
            "cwd": spec.cwd,
            "project_root": spec.project.map(|(root, _)| root),
            "project_key": spec.project.map(|(_, key)| key),
            "first_user_message": spec.first,
            "turns": spec.turns,
        });
        if spec.archived
            && let Some(object) = value.as_object_mut()
        {
            object.insert("archived".to_owned(), serde_json::Value::Bool(true));
        }
        std::fs::write(
            root.join(format!("{id}.meta.json")),
            serde_json::to_vec(&value)?,
        )?;
        Ok(())
    }

    fn write_session(root: &Path, id: &str, spec: &Spec<'_>) -> TestResult {
        let thread = if spec.thread.is_empty() {
            "cli-session:synthetic"
        } else {
            spec.thread
        };
        std::fs::write(root.join(format!("{id}.jsonl")), record_line(id, thread))?;
        write_meta(root, id, spec)
    }

    fn visible_spec() -> Spec<'static> {
        Spec {
            turns: 1,
            first: Some("hallo welt"),
            ..Spec::default()
        }
    }

    #[test]
    fn typed_internal_sessions_are_not_in_pages_or_counts_but_legacy_stays_visible() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = TranscriptStore::new(root.path());
        let internal = SessionId::from_str("opaque-internal");
        let thread = ThreadRef::from_str("internal-typed-test");
        store.ensure_session_purpose(&internal, &thread, SessionPurpose::Dream)?;
        write_meta(root.path(), internal.as_str(), &visible_spec())?;

        let adversarial_looking = Spec {
            title: Some("Dream"),
            thread: "gateway-dream:legacy-history",
            ..visible_spec()
        };
        write_session(root.path(), "dream-looking-title", &adversarial_looking)?;
        write_session(root.path(), "regular-user-session", &visible_spec())?;

        let index = open(root.path());
        let rows = all(&index)?;
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.session_id.as_str() == "dream-looking-title")
        );
        assert!(
            rows.iter()
                .any(|row| row.session_id.as_str() == "regular-user-session")
        );
        assert!(index.row(&internal)?.is_none());
        assert_eq!(
            index.projects(&ProjectsParams::default())?.projects[0].session_count,
            2
        );
        Ok(())
    }

    #[test]
    fn dream_opt_in_accepts_only_typed_or_exact_legacy_provenance_before_pagination() -> TestResult
    {
        let root = tempfile::tempdir()?;
        let disk = TranscriptStore::new(root.path());
        let typed = SessionId::from_str("typed-dream");
        disk.ensure_session_purpose(&typed, &ThreadRef::from_str("typed"), SessionPurpose::Dream)?;
        let other = SessionId::from_str("typed-internal");
        disk.ensure_session_purpose(
            &other,
            &ThreadRef::from_str("typed"),
            SessionPurpose::Internal,
        )?;
        let legacy = SessionId::from_str("dream-20261123T193501-2");
        let lookalike = SessionId::from_str("dream-20261123T193502");
        let fake_content = SessionId::from_str("dream-20261123T193503");
        let prompt = format!(
            "Du träumst (manuell). Konsolidiere still, was zuletzt wichtig war, und schlage vor.\n--- letzter dauerhafter Gesprächskontext ---\n{}\n--- Ende Wissensstand ---",
            "private context ".repeat(750),
        );
        for (id, thread, text) in [
            (&legacy, format!("gateway-dream:{legacy}"), prompt.as_str()),
            (
                &lookalike,
                format!("gateway-dream:{legacy}"),
                prompt.as_str(),
            ),
            (
                &fake_content,
                format!("gateway-dream:{fake_content}"),
                "ordinary user content",
            ),
        ] {
            let record = TranscriptRecord::new(
                id.clone(),
                ThreadRef::from_str(thread),
                0,
                Timestamp::now(),
                RecordKind::Item,
                serde_json::json!({
                    "type": "user_message", "id": "first",
                    "content": [{"type": "text", "text": text}],
                }),
            );
            disk.append(&record)?;
            write_meta(
                root.path(),
                id.as_str(),
                &Spec {
                    title: Some("Dream"),
                    ..visible_spec()
                },
            )?;
        }
        let index = open(root.path());
        let defaults = index.page(&PageParams {
            limit: Some(2),
            ..PageParams::default()
        })?;
        assert_eq!(defaults.rows.len(), 2);
        assert!(defaults.next_cursor.is_none());
        assert!(defaults.rows.iter().all(|row| !row.is_dream()));
        assert!(index.row(&typed)?.is_none());
        assert!(index.row(&legacy)?.is_none());
        assert_eq!(index.newest(200)?.len(), 2);
        assert_eq!(
            index.projects(&ProjectsParams::default())?.projects[0].session_count,
            2
        );

        let mut cursor = None;
        let mut rows = Vec::new();
        loop {
            let next = index.page(&PageParams {
                limit: Some(1),
                include_dreams: true,
                cursor,
                ..PageParams::default()
            })?;
            rows.extend(next.rows);
            let Some(next) = next.next_cursor else {
                break;
            };
            assert!(rows.len() < 5, "page cursor did not advance");
            cursor = Some(next);
        }
        let dreams: Vec<_> = rows.iter().filter(|row| row.is_dream()).collect();
        assert_eq!(dreams.len(), 2);
        assert!(dreams.iter().any(|row| row.session_id == typed));
        assert!(dreams.iter().any(|row| row.session_id == legacy));
        assert!(
            dreams
                .iter()
                .all(|row| row.first_message.is_none() && row.title == "Dream")
        );
        assert!(!rows.iter().any(|row| row.session_id == other));
        let project = index.page(&PageParams {
            project_key: Some(String::new()),
            include_dreams: true,
            ..PageParams::default()
        })?;
        assert!(project.rows.iter().all(|row| !row.is_dream()));
        Ok(())
    }

    #[test]
    fn system_virtual_project_never_spends_a_page_on_ordinary_chats() -> TestResult {
        use harw_session_host::index::SystemSessionCategory;
        let root = tempfile::tempdir()?;
        let store = TranscriptStore::new(root.path());
        let categories = [
            (
                "typed-dream",
                SessionPurpose::Dream,
                SystemSessionCategory::Dream,
            ),
            (
                "typed-diary",
                SessionPurpose::Diary,
                SystemSessionCategory::Diary,
            ),
            (
                "typed-ledger",
                SessionPurpose::Ledger,
                SystemSessionCategory::Ledger,
            ),
            (
                "typed-reconciliation",
                SessionPurpose::MemoryReconciliation,
                SystemSessionCategory::MemoryReconciliation,
            ),
            (
                "typed-workbench",
                SessionPurpose::AutomaticWorkbench,
                SystemSessionCategory::AutomaticWorkbench,
            ),
        ];
        for (id, purpose, _) in categories {
            store.ensure_session_purpose(
                &SessionId::from_str(id),
                &ThreadRef::from_str("fixture-system"),
                purpose,
            )?;
        }
        let generic = SessionId::from_str("unclassified-internal");
        store.ensure_session_purpose(
            &generic,
            &ThreadRef::from_str("fixture-internal"),
            SessionPurpose::Internal,
        )?;
        let future = TranscriptRecord::new(
            SessionId::from_str("future-internal"),
            ThreadRef::from_str("fixture-future"),
            0,
            Timestamp::now(),
            RecordKind::Lifecycle,
            serde_json::json!({"marker": "harw_session_purpose", "version": 1, "purpose": "future"}),
        );
        store.append(&future)?;
        for index in 0..7 {
            write_session(
                root.path(),
                &format!("regular-{index}"),
                &Spec {
                    title: Some("Diary"),
                    ..visible_spec()
                },
            )?;
        }
        let index = open(root.path());
        let ordinary = index.page(&PageParams::default())?;
        assert_eq!(ordinary.rows.len(), 7);
        assert!(ordinary.rows.iter().all(|row| !row.is_system()));
        let old = index.page(&PageParams {
            include_dreams: true,
            ..PageParams::default()
        })?;
        assert_eq!(old.rows.len(), 8);
        assert_eq!(old.rows.iter().filter(|row| row.is_system()).count(), 1);
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = index.page(&PageParams {
                include_system: true,
                limit: Some(2),
                cursor,
                ..PageParams::default()
            })?;
            assert!(
                page.rows
                    .iter()
                    .all(|row| row.first_message.is_none() && row.is_system())
            );
            seen.extend(page.rows);
            let Some(next) = page.next_cursor else {
                break;
            };
            assert!(seen.len() < 5, "System cursor did not advance");
            cursor = Some(next);
        }
        assert_eq!(seen.len(), categories.len());
        for (id, _, category) in categories {
            assert!(seen.iter().any(
                |row| row.session_id.as_str() == id && row.system_category() == Some(category)
            ));
            assert!(index.row(&SessionId::from_str(id))?.is_none());
        }
        assert_eq!(
            index.projects(&ProjectsParams::default())?.projects[0].session_count,
            7
        );
        assert!(
            index
                .page(&PageParams {
                    include_system: true,
                    project_key: Some("system".into()),
                    ..PageParams::default()
                })
                .is_err()
        );
        Ok(())
    }

    fn open(root: &Path) -> FsProfileIndex {
        FsProfileIndex::open(root.to_path_buf(), IndexOptions::default())
    }

    fn all(index: &FsProfileIndex) -> Result<Vec<ProfileRow>, HostError> {
        index
            .page(&PageParams {
                limit: Some(200),
                ..PageParams::default()
            })
            .map(|page| page.rows)
    }

    #[test]
    fn three_thousand_metas_cold_under_300ms_warm_under_50ms() -> TestResult {
        let temp = tempfile::tempdir()?;
        for n in 0..3000 {
            let id = format!("sess-{n:04}");
            write_session(
                temp.path(),
                &id,
                &Spec {
                    turns: 2,
                    first: Some("synthetische Nachricht"),
                    project: Some(("/w/proj", "proj-0123456789ab")),
                    ..Spec::default()
                },
            )?;
        }
        let index = open(temp.path());
        let started = Instant::now();
        let rows = all(&index)?;
        let cold = started.elapsed();
        assert_eq!(rows.len(), 200);
        assert!(cold < Duration::from_millis(300), "cold {cold:?}");

        let started = Instant::now();
        let rows = all(&index)?;
        let warm = started.elapsed();
        assert_eq!(rows.len(), 200);
        assert!(warm < Duration::from_millis(50), "warm {warm:?}");
        Ok(())
    }

    #[test]
    fn deferred_candidates_do_not_count_as_visible_or_supply_unverified_previews() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let store = TranscriptStore::new(root);
        let hidden = SessionId::from_str("z-hidden");
        store.ensure_session_purpose(
            &hidden,
            &ThreadRef::from_str("typed"),
            SessionPurpose::Internal,
        )?;
        write_meta(root, hidden.as_str(), &visible_spec())?;
        write_session(
            root,
            "y-archived",
            &Spec {
                archived: true,
                ..visible_spec()
            },
        )?;
        write_session(root, "x-empty", &Spec::default())?;
        for id in ["a-active", "b-deferred", "c-next", "d-first"] {
            write_session(root, id, &visible_spec())?;
        }
        let active = SessionId::from_str("a-active");
        let mut saved = meta::load(root, &active)?.ok_or("missing fixture")?;
        saved.last_activity_at = Some("2035-01-01T00:00:00Z".parse()?);
        meta::save(root, &saved)?;
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for item in std::fs::read_dir(root)? {
            let path = item?.path();
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)?
                    .set_modified(stamp)?;
            }
        }
        let index = open(root);
        let page = index.page(&PageParams {
            limit: Some(1),
            ..PageParams::default()
        })?;
        assert_eq!(page.rows[0].session_id, active);
        assert!(page.next_cursor.is_some());
        let later = SessionId::from_str("b-deferred");
        {
            let cache = index.lock();
            let entry = cache.entries.get(&later).ok_or("candidate missing")?;
            assert!(entry.deferred_rank.is_some() && entry.row.is_none() && !entry.visible);
            assert!(
                cache
                    .entries
                    .get(&hidden)
                    .is_some_and(|entry| entry.row.is_none())
            );
        }
        let row = index
            .row(&later)?
            .ok_or("row lookup did not classify candidate")?;
        assert_eq!(row.origin, ThreadOrigin::Cli);
        let next = index.page(&PageParams {
            cursor: page.next_cursor,
            limit: Some(3),
            ..PageParams::default()
        })?;
        let ids: Vec<_> = next
            .rows
            .iter()
            .map(|row| row.session_id.as_str())
            .collect();
        assert_eq!(ids, ["d-first", "c-next", "b-deferred"]);
        assert!(next.next_cursor.is_none());
        assert_eq!(
            index.projects(&ProjectsParams::default())?.projects[0].session_count,
            4
        );
        Ok(())
    }

    #[test]
    fn corrupt_sidecar_cannot_supply_a_rank_or_a_preview() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_session(root, "older", &visible_spec())?;
        write_session(root, "derived", &visible_spec())?;
        let id = SessionId::from_str("derived");
        let sidecar = meta::meta_path(root, &id);
        let mut invalid: serde_json::Value = serde_json::from_slice(&std::fs::read(&sidecar)?)?;
        // A timestamps-only decoder would incorrectly place this row last.
        invalid["turns"] = serde_json::json!(-1);
        std::fs::write(&sidecar, serde_json::to_vec(&invalid)?)?;
        for (name, seconds) in [("older", 1_700_000_000), ("derived", 1_600_000_000)] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.join(format!("{name}.jsonl")))?
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))?;
        }
        let rows = open(root).newest(1)?;
        assert_eq!(rows[0].session_id, id);
        assert!(rows[0].first_message.is_none());
        assert_eq!(std::fs::read(&sidecar)?, serde_json::to_vec(&invalid)?);
        Ok(())
    }

    #[test]
    fn unbound_sidecar_cannot_supply_rank_preview_or_project() -> TestResult {
        for field in ["session_id", "version"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            write_session(root, "actual", &visible_spec())?;
            write_session(root, "other", &visible_spec())?;
            let id = SessionId::from_str("actual");
            let path = meta::meta_path(root, &id);
            let mut foreign: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            foreign[field] = match field {
                "session_id" => serde_json::json!("other"),
                _ => serde_json::json!(meta::SESSION_META_VERSION + 1),
            };
            foreign["last_opened_at"] = serde_json::json!("2035-01-01T00:00:00Z");
            foreign["first_user_message"] = serde_json::json!("foreign preview");
            foreign["project_root"] = serde_json::json!(root.canonicalize()?);
            foreign["project_key"] = serde_json::json!("foreign");
            let bytes = serde_json::to_vec(&foreign)?;
            std::fs::write(&path, &bytes)?;
            for (name, seconds) in [("actual", 1_700_000_000), ("other", 1_900_000_000)] {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(root.join(format!("{name}.jsonl")))?
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))?;
            }
            let index = open(root);
            assert_eq!(index.newest(1)?[0].session_id.as_str(), "other");
            let row = index
                .row(&id)?
                .ok_or("lost the transcript behind an invalid sidecar")?;
            assert!(row.first_message.is_none() && row.project_key.is_none());
            assert!(index.workdir(&id)?.is_none());
            assert_eq!(std::fs::read(path)?, bytes);
        }
        Ok(())
    }

    #[test]
    fn deferred_preview_is_repaired_in_memory_without_changing_the_sidecar() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let id = SessionId::from_str("missing-preview");
        TranscriptStore::new(root).append(&TranscriptRecord {
            session_id: id.clone(),
            thread: ThreadRef::from_str("cli-session:example"),
            sequence: 0,
            recorded_at: Timestamp::now(),
            kind: RecordKind::Item,
            payload: serde_json::json!({
                "type": "user_message",
                "content": [{"type": "text", "text": "restored"}],
            }),
        })?;
        write_meta(root, id.as_str(), &Spec::default())?;
        let path = meta::meta_path(root, &id);
        let before = std::fs::read(&path)?;
        let rows = open(root).newest(1)?;
        assert_eq!(rows[0].first_message.as_deref(), Some("restored"));
        assert_eq!(std::fs::read(path)?, before);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn changed_sidecar_between_ranking_and_opening_forces_reordering() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for id in ["a-changed", "z-first"] {
            write_session(root, id, &visible_spec())?;
            for suffix in [".jsonl", ".meta.json"] {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(root.join(format!("{id}{suffix}")))?
                    .set_modified(stamp)?;
            }
        }
        let id = SessionId::from_str("a-changed");
        let path = meta::meta_path(root, &id);
        let replacement = root.join("replacement");
        let bytes = std::fs::read(&path)?;
        let mut next: serde_json::Value = serde_json::from_slice(&bytes)?;
        next["last_opened_at"] = serde_json::json!("2035-01-01T00:00:00Z");
        next["first_user_message"] = serde_json::json!("neuer text");
        let data = serde_json::to_vec(&next)?;
        assert_eq!(bytes.len(), data.len());
        std::fs::write(&replacement, data)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&replacement)?
            .set_modified(stamp)?;

        // Change the next candidate deterministically after both were ranked.
        let swapped = std::cell::Cell::new(false);
        let index = open(root);
        let rows = index.list_rows(ProfileSessionSelection::Ordinary, 2, |row| {
            if row.session_id.as_str() == "z-first" && !swapped.get() {
                swapped.set(std::fs::rename(&replacement, &path).is_ok());
            }
            true
        })?;
        assert!(swapped.get());
        assert_eq!(rows[0].session_id, id);
        assert_eq!(rows[0].first_message.as_deref(), Some("neuer text"));
        assert_eq!(index.newest(1)?[0].session_id, id);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn linked_transcript_or_sidecar_cannot_supply_a_row_project_or_workdir() -> TestResult {
        for name in ["chat.jsonl", "chat.meta.json"] {
            for hard_link in [false, true] {
                let temp = tempfile::tempdir()?;
                let project = temp.path().canonicalize()?;
                let key = harw_home::project::project_key(&project);
                let root = project.join("shared");
                let private = project.join("private");
                std::fs::create_dir(&root)?;
                std::fs::create_dir(&private)?;
                let id = SessionId::from_str("chat");
                let spec = Spec {
                    project: Some((project.to_str().ok_or("invalid fixture path")?, &key)),
                    ..visible_spec()
                };
                write_session(&root, "chat", &spec)?;
                write_session(&root, "healthy", &visible_spec())?;
                write_session(
                    &private,
                    "chat",
                    &Spec {
                        first: Some("private"),
                        ..spec
                    },
                )?;
                let warm = open(&root);
                assert!(warm.row(&id)?.is_some());
                assert_eq!(warm.workdir(&id)?.as_ref(), Some(&project));
                assert!(warm.resolve_existing_project(&key)?.is_some());

                let target = root.join(name);
                std::fs::remove_file(&target)?;
                if hard_link {
                    std::fs::hard_link(private.join(name), &target)?;
                    if name == "chat.jsonl" {
                        let store = TranscriptStore::new(&root);
                        assert!(store.catalog_session_opening(&id, true).is_err());
                        assert!(store.reader(&id).is_err());
                    } else {
                        assert!(meta::load_for_catalog(&root, &id).is_err());
                    }
                } else {
                    std::os::unix::fs::symlink(private.join(name), &target)?;
                }
                let cold = open(&root);
                for index in [&warm, &cold] {
                    let rows = all(index)?;
                    assert_eq!(rows.len(), 1);
                    assert_eq!(rows[0].session_id.as_str(), "healthy");
                    assert!(!index.lock().entries.contains_key(&id));
                    assert!(index.row(&id)?.is_none());
                    assert!(index.workdir(&id)?.is_none());
                    assert!(index.resolve_project(&key)?.is_none());
                    assert!(index.resolve_existing_project(&key)?.is_none());
                    let projects = index.projects(&ProjectsParams::default())?.projects;
                    assert_eq!(projects.len(), 1);
                    assert!(projects[0].project_key.is_empty());
                }
                std::fs::remove_file(&target)?;
                write_session(&root, "chat", &visible_spec())?;
                assert!(warm.row(&id)?.is_some());
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_new_hard_link_invalidates_an_already_selected_cached_row() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_session(root, "chat", &visible_spec())?;
        let index = open(root);
        let id = SessionId::from_str("chat");
        for name in ["chat.jsonl", "chat.meta.json"] {
            assert_eq!(index.newest(1)?.len(), 1);
            let alias = root.join("alias");
            let linked = std::cell::Cell::new(false);
            let rows = index.list_rows(ProfileSessionSelection::Ordinary, 1, |_| {
                if !linked.get() {
                    linked.set(std::fs::hard_link(root.join(name), &alias).is_ok());
                }
                true
            })?;
            assert!(linked.get());
            assert!(rows.is_empty());
            assert!(!index.lock().entries.contains_key(&id));
            std::fs::remove_file(alias)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn workdir_allows_a_fresh_sidecar_but_rejects_a_replaced_sessions_directory() -> TestResult {
        let temp = tempfile::tempdir()?;
        let project = temp.path().canonicalize()?;
        let root = project.join("shared");
        std::fs::create_dir(&root)?;
        let spec = Spec {
            project: Some((project.to_str().ok_or("invalid fixture path")?, "project")),
            ..visible_spec()
        };
        write_meta(&root, "chat", &spec)?;
        let id = SessionId::from_str("chat");
        let index = open(&root);
        assert_eq!(index.workdir(&id)?.as_ref(), Some(&project));
        assert!(all(&index)?.is_empty());
        write_session(&root, "chat", &spec)?;
        assert!(index.row(&id)?.is_some());
        let moved = project.join("moved");
        let replaced = std::cell::Cell::new(false);
        let rows = index.list_rows(ProfileSessionSelection::Ordinary, 1, |_| {
            if !replaced.get() {
                let swap = std::fs::rename(&root, &moved)
                    .and_then(|()| std::os::unix::fs::symlink(&moved, &root));
                replaced.set(swap.is_ok());
            }
            true
        })?;
        assert!(replaced.get());
        assert!(rows.is_empty());
        assert!(index.row(&id)?.is_none());
        assert!(index.workdir(&id)?.is_none());
        assert!(all(&index)?.is_empty());
        assert!(index.lock().entries.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn warm_page_rechecks_a_selected_chat_replaced_by_an_internal_session() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let hidden = SessionId::from_str("z-first");
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for id in [hidden.as_str(), "a-second"] {
            write_session(root, id, &visible_spec())?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.join(format!("{id}.jsonl")))?
                .set_modified(stamp)?;
        }
        let index = open(root);
        assert_eq!(index.newest(2)?[0].session_id, hidden);
        let other = root.join("incoming");
        TranscriptStore::new(&other).ensure_session_purpose(
            &hidden,
            &ThreadRef::from_str("typed"),
            SessionPurpose::Internal,
        )?;
        let replaced = std::cell::Cell::new(false);
        let rows = index.list_rows(ProfileSessionSelection::Ordinary, 2, |row| {
            if row.session_id.as_str() == "a-second" && !replaced.get() {
                let name = "z-first.jsonl";
                replaced.set(std::fs::rename(other.join(name), root.join(name)).is_ok());
            }
            true
        })?;
        assert!(replaced.get());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id.as_str(), "a-second");
        assert!(index.row(&hidden)?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacing_an_equal_size_transcript_with_same_mtime_rechecks_origin() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let index = open(root);
        let id = SessionId::from_str("same");
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        write_meta(root, id.as_str(), &visible_spec())?;
        for (thread, expected) in [
            ("cli-session:test", ThreadOrigin::Cli),
            ("web:abcdefghijkl", ThreadOrigin::Web),
        ] {
            let path = root.join("replacement");
            std::fs::write(&path, record_line(id.as_str(), thread))?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_modified(stamp)?;
            std::fs::rename(path, root.join("same.jsonl"))?;
            assert_eq!(index.row(&id)?.ok_or("missing row")?.origin, expected);
        }
        Ok(())
    }

    #[test]
    fn append_changes_updated_at() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = TranscriptStore::new(temp.path());
        let id = SessionId::from_str("sess-append");
        let record = |sequence: u64| TranscriptRecord {
            session_id: id.clone(),
            thread: ThreadRef::from_str("cli-session:synthetic"),
            sequence,
            recorded_at: Timestamp::now(),
            kind: RecordKind::Turn,
            payload: serde_json::json!({}),
        };
        store.append(&record(0))?;
        write_meta(temp.path(), "sess-append", &visible_spec())?;
        let index = open(temp.path());
        let first = index.row(&id)?.ok_or("row missing")?.updated_at;
        std::thread::sleep(Duration::from_millis(60));
        store.append(&record(1))?;
        let second = index
            .row(&id)?
            .ok_or("row missing after append")?
            .updated_at;
        assert!(second > first, "{first} -> {second}");
        Ok(())
    }

    #[test]
    fn web_session_is_not_continuable() -> TestResult {
        let temp = tempfile::tempdir()?;
        write_session(
            temp.path(),
            "sess-web",
            &Spec {
                thread: "web:x",
                ..visible_spec()
            },
        )?;
        write_session(temp.path(), "sess-cli", &visible_spec())?;
        let index = open(temp.path());
        let web = index
            .row(&SessionId::from_str("sess-web"))?
            .ok_or("web missing")?;
        assert_eq!(web.origin, ThreadOrigin::Web);
        assert!(!web.origin.is_continuable());
        let cli = index
            .row(&SessionId::from_str("sess-cli"))?
            .ok_or("cli missing")?;
        assert_eq!(cli.origin, ThreadOrigin::Cli);
        assert!(cli.origin.is_continuable());
        Ok(())
    }

    #[test]
    fn corrupt_orphan_empty_archived_hidden() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_session(root, "sess-ok", &visible_spec())?;
        write_session(root, "sess-empty", &Spec::default())?;
        write_session(
            root,
            "sess-arch",
            &Spec {
                archived: true,
                ..visible_spec()
            },
        )?;
        write_meta(root, "sess-orphan", &visible_spec())?;
        std::fs::write(
            root.join("sess-bad.jsonl.corrupt-123"),
            record_line("sess-bad", "cli-session:x"),
        )?;
        std::fs::write(root.join("sess-ok.jsonl.lock"), b"")?;
        std::fs::write(root.join("sess-ok.meta.lock"), b"")?;
        let index = open(root);
        let ids: Vec<String> = all(&index)?
            .into_iter()
            .map(|row| row.session_id.as_str().to_owned())
            .collect();
        assert_eq!(ids, vec!["sess-ok".to_owned()]);
        assert!(index.row(&SessionId::from_str("sess-empty"))?.is_none());
        assert!(index.row(&SessionId::from_str("sess-orphan"))?.is_none());
        assert!(index.row(&SessionId::from_str("sess-bad"))?.is_none());
        // Archivierte nur auf Wunsch (und `row` liefert sie).
        let with_archived = index.page(&PageParams {
            include_archived: true,
            ..PageParams::default()
        })?;
        assert_eq!(with_archived.rows.len(), 2);
        assert!(index.row(&SessionId::from_str("sess-arch"))?.is_some());
        assert_eq!(index.newest(10)?.len(), 1);
        let projects = index.projects(&ProjectsParams::default())?;
        assert_eq!(
            projects
                .projects
                .iter()
                .map(|p| p.session_count)
                .sum::<u32>(),
            1
        );
        Ok(())
    }

    #[test]
    fn since_filters_older_sessions() -> TestResult {
        let temp = tempfile::tempdir()?;
        write_session(temp.path(), "sess-new", &visible_spec())?;
        let index = FsProfileIndex::open(
            temp.path().to_path_buf(),
            IndexOptions {
                since: Some("2999-01-01T00:00:00Z".parse()?),
                share_roots: Vec::new(),
                ..IndexOptions::default()
            },
        );
        assert!(all(&index)?.is_empty());
        Ok(())
    }

    #[test]
    fn name_collision_sets_path_hint() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let spec = |dir: &'static str, key: &'static str| Spec {
            project: Some((dir, key)),
            ..visible_spec()
        };
        write_session(root, "sess-a", &spec("/w/a/app", "app-aaaaaaaaaaaa"))?;
        write_session(root, "sess-b", &spec("/w/b/app", "app-bbbbbbbbbbbb"))?;
        write_session(root, "sess-c", &spec("/w/c/lib", "lib-cccccccccccc"))?;
        let projects = open(root).projects(&ProjectsParams::default())?.projects;
        let hint = |key: &str| {
            projects
                .iter()
                .find(|p| p.project_key == key)
                .and_then(|p| p.path_hint.clone())
        };
        assert_eq!(hint("app-aaaaaaaaaaaa").as_deref(), Some("…/a/app"));
        assert_eq!(hint("app-bbbbbbbbbbbb").as_deref(), Some("…/b/app"));
        assert_eq!(hint("lib-cccccccccccc"), None);
        assert!(projects.iter().all(|p| p.active_count == 0));
        Ok(())
    }

    #[test]
    fn path_hint_replaces_home() {
        let home = Path::new("/home/synthetic");
        assert_eq!(
            path_hint(Path::new("/home/synthetic/x/y/app"), Some(home)).as_deref(),
            Some("~/…/y/app")
        );
        assert_eq!(
            path_hint(Path::new("/home/synthetic/app"), Some(home)).as_deref(),
            Some("~/app")
        );
        assert_eq!(
            path_hint(Path::new("/srv/y/app"), Some(home)).as_deref(),
            Some("…/y/app")
        );
    }

    #[test]
    fn label_falls_back_to_key_prefix() {
        assert_eq!(label_for(None, "my-app-0123456789ab"), "my-app");
        assert_eq!(label_for(None, "plain"), "plain");
        assert_eq!(
            label_for(Some(Path::new("/w/proj")), "x-0123456789ab"),
            "proj"
        );
        assert_eq!(label_for(None, ""), "Ohne Projekt");
    }

    #[test]
    fn newest_and_cursor_pages_agree_when_timestamps_tie() -> TestResult {
        let temp = tempfile::tempdir()?;
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for id in ["bravo", "delta", "alpha", "charlie"] {
            write_session(temp.path(), id, &visible_spec())?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(temp.path().join(format!("{id}.jsonl")))?
                .set_modified(stamp)?;
        }
        let index = open(temp.path());
        let first = index.page(&PageParams {
            limit: Some(2),
            ..PageParams::default()
        })?;
        assert_eq!(first.rows, index.newest(2)?);
        assert!(index.newest(0)?.is_empty());
        let second = index.page(&PageParams {
            limit: Some(2),
            cursor: first.next_cursor,
            ..PageParams::default()
        })?;
        assert!(second.next_cursor.is_none());
        let ids: Vec<_> = first
            .rows
            .iter()
            .chain(&second.rows)
            .map(|row| row.session_id.as_str())
            .collect();
        assert_eq!(ids, ["delta", "charlie", "bravo", "alpha"]);
        Ok(())
    }

    #[test]
    fn page_cursor_walks_all_rows_once() -> TestResult {
        let temp = tempfile::tempdir()?;
        for n in 0..25 {
            write_session(temp.path(), &format!("sess-{n:02}"), &visible_spec())?;
        }
        let index = open(temp.path());
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = index.page(&PageParams {
                limit: Some(7),
                cursor: cursor.clone(),
                ..PageParams::default()
            })?;
            seen.extend(
                page.rows
                    .iter()
                    .map(|row| row.session_id.as_str().to_owned()),
            );
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(seen.len(), 25);
        let unique: HashSet<&String> = seen.iter().collect();
        assert_eq!(unique.len(), 25);
        let full: Vec<String> = all(&index)?
            .into_iter()
            .map(|row| row.session_id.as_str().to_owned())
            .collect();
        assert_eq!(seen, full);
        assert!(matches!(
            index.page(&PageParams {
                cursor: Some("garbage".to_owned()),
                ..PageParams::default()
            }),
            Err(HostError::Protocol(_))
        ));
        Ok(())
    }

    #[test]
    fn query_matches_title_and_first_message() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_session(
            root,
            "sess-t",
            &Spec {
                title: Some("Alpha Titel"),
                ..visible_spec()
            },
        )?;
        write_session(
            root,
            "sess-m",
            &Spec {
                turns: 1,
                first: Some("enthält BETA hier"),
                ..Spec::default()
            },
        )?;
        let index = open(root);
        let find = |query: &str| -> Result<Vec<String>, HostError> {
            Ok(index
                .page(&PageParams {
                    query: Some(format!("  {query} ")),
                    ..PageParams::default()
                })?
                .rows
                .into_iter()
                .map(|row| row.session_id.as_str().to_owned())
                .collect())
        };
        assert_eq!(find("alpha")?, vec!["sess-t".to_owned()]);
        assert_eq!(find("beta")?, vec!["sess-m".to_owned()]);
        assert!(find("gamma")?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn workdir_rejects_symlink_and_unknown_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let base = std::fs::canonicalize(temp.path())?;
        let sessions = base.join("sessions");
        std::fs::create_dir_all(&sessions)?;
        let real = base.join("real");
        let sub = real.join("sub");
        let other = base.join("other");
        std::fs::create_dir_all(&sub)?;
        std::fs::create_dir_all(&other)?;
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let (real_s, sub_s, other_s, link_s) = (s(&real), s(&sub), s(&other), s(&link));

        write_session(
            &sessions,
            "sess-known",
            &Spec {
                project: Some((&real_s, "real-0123456789ab")),
                ..visible_spec()
            },
        )?;
        write_session(
            &sessions,
            "sess-link",
            &Spec {
                cwd: Some(&link_s),
                ..visible_spec()
            },
        )?;
        write_session(
            &sessions,
            "sess-other",
            &Spec {
                cwd: Some(&other_s),
                ..visible_spec()
            },
        )?;
        write_session(
            &sessions,
            "sess-sub",
            &Spec {
                cwd: Some(&sub_s),
                ..visible_spec()
            },
        )?;
        write_session(&sessions, "sess-none", &visible_spec())?;
        let index = open(&sessions);
        let wd = |id: &str| index.workdir(&SessionId::from_str(id));
        assert_eq!(wd("sess-known")?, Some(real.clone()));
        assert_eq!(wd("sess-link")?, None);
        assert_eq!(wd("sess-other")?, None);
        assert_eq!(wd("sess-sub")?, Some(sub));
        assert_eq!(wd("sess-none")?, None);
        assert_eq!(wd("sess-missing")?, None);
        assert_eq!(wd("../escape")?, None);
        Ok(())
    }

    #[test]
    fn share_roots_narrow_workdir() -> TestResult {
        let temp = tempfile::tempdir()?;
        let base = std::fs::canonicalize(temp.path())?;
        let sessions = base.join("sessions");
        std::fs::create_dir_all(&sessions)?;
        let p1 = base.join("p1");
        let p2 = base.join("p2");
        std::fs::create_dir_all(&p1)?;
        std::fs::create_dir_all(&p2)?;
        let (p1_s, p2_s) = (
            p1.to_string_lossy().into_owned(),
            p2.to_string_lossy().into_owned(),
        );
        write_session(
            &sessions,
            "sess-1",
            &Spec {
                project: Some((&p1_s, "p1-0123456789ab")),
                ..visible_spec()
            },
        )?;
        write_session(
            &sessions,
            "sess-2",
            &Spec {
                project: Some((&p2_s, "p2-0123456789ab")),
                ..visible_spec()
            },
        )?;
        let open_with = |roots: Vec<PathBuf>| {
            FsProfileIndex::open(
                sessions.clone(),
                IndexOptions {
                    since: None,
                    share_roots: roots,
                    ..IndexOptions::default()
                },
            )
        };
        let narrow = open_with(vec![p1.clone(), base.join("does-not-exist")]);
        assert_eq!(
            narrow.workdir(&SessionId::from_str("sess-1"))?,
            Some(p1.clone())
        );
        assert_eq!(narrow.workdir(&SessionId::from_str("sess-2"))?, None);
        assert!(narrow.resolve_project("p1-0123456789ab")?.is_some());
        assert!(narrow.resolve_project("p2-0123456789ab")?.is_none());
        // Nur ungültige Wurzeln: nichts erlaubt.
        let none = open_with(vec![base.join("does-not-exist")]);
        assert_eq!(none.workdir(&SessionId::from_str("sess-1"))?, None);
        // Ohne Einschränkung beide.
        let wide = open_with(Vec::new());
        let resolved = wide
            .resolve_project("p2-0123456789ab")?
            .ok_or("p2 unresolved")?;
        assert_eq!(resolved.project_root, p2);
        assert_eq!(resolved.label, "p2");
        assert!(wide.resolve_project("unknown-key")?.is_none());
        assert!(wide.resolve_project("")?.is_none());
        Ok(())
    }

    #[test]
    fn no_project_pseudo_key() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        write_session(root, "sess-np", &visible_spec())?;
        write_session(
            root,
            "sess-p",
            &Spec {
                project: Some(("/w/proj", "proj-0123456789ab")),
                ..visible_spec()
            },
        )?;
        let index = open(root);
        let projects = index.projects(&ProjectsParams::default())?.projects;
        let none = projects
            .iter()
            .find(|p| p.project_key.is_empty())
            .ok_or("pseudo project missing")?;
        assert_eq!(none.label, "Ohne Projekt");
        assert_eq!(none.session_count, 1);
        let only_none = index.page(&PageParams {
            project_key: Some(String::new()),
            ..PageParams::default()
        })?;
        assert_eq!(only_none.rows.len(), 1);
        assert_eq!(only_none.rows[0].session_id.as_str(), "sess-np");
        let only_proj = index.page(&PageParams {
            project_key: Some("proj-0123456789ab".to_owned()),
            ..PageParams::default()
        })?;
        assert_eq!(only_proj.rows.len(), 1);
        assert_eq!(only_proj.rows[0].project_label.as_deref(), Some("proj"));
        assert_eq!(index.page(&PageParams::default())?.rows.len(), 2);
        Ok(())
    }

    #[test]
    fn missing_sessions_root_is_empty() -> TestResult {
        let temp = tempfile::tempdir()?;
        let index = open(&temp.path().join("absent"));
        assert!(all(&index)?.is_empty());
        assert!(index.newest(5)?.is_empty());
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Projekte mit eigenem Gedächtnis
    // -----------------------------------------------------------------------

    /// Ein Home, dessen Host den Ordner `projects` teilt.
    struct Shared {
        world: World,
        parent: PathBuf,
        sessions: PathBuf,
        index: FsProfileIndex,
    }

    impl Shared {
        fn new() -> Result<Self, Box<dyn Error>> {
            let world = World::new()?;
            let parent = world.folder("projects")?;
            let sessions = world.sessions()?;
            std::fs::create_dir_all(&sessions)?;
            let index =
                Self::plain(&sessions, &parent).with_project_memory(&world.home, Vec::new());
            assert!(index.project_memory().is_some());
            Ok(Self {
                world,
                parent,
                sessions,
                index,
            })
        }

        /// Derselbe Ordner für einen Index, der das Home nicht kennt.
        fn plain(sessions: &Path, parent: &Path) -> FsProfileIndex {
            FsProfileIndex::open(
                sessions.to_path_buf(),
                IndexOptions {
                    new_project_root: Some(parent.to_path_buf()),
                    ..IndexOptions::default()
                },
            )
        }

        fn create(
            &self,
            params: &wire::ProjectCreateParams,
            confirmed: bool,
        ) -> Result<ProjectMemoryOutcome<ProjectCreateResult>, HostError> {
            self.index.create(params, confirmed, &admit)
        }

        /// Ein neues isoliertes Projekt, über den Host angelegt.
        fn isolated(&self, name: &str) -> Result<ProjectMemoryView, Box<dyn Error>> {
            let request = request(name, name, wire::ProjectMemoryChoice::Isolated);
            created_view(self.create(&request, false)?)
        }

        fn view(&self, key: &str) -> Result<ProjectMemoryView, HostError> {
            self.index.view(&target(key))
        }

        fn update(
            &self,
            view: &ProjectMemoryView,
            change: PolicyChange,
            sources: Option<Vec<wire::ProjectSourceSelection>>,
            confirmed: bool,
        ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
            let params = wire::ProjectMemoryUpdateParams {
                target: target(&view.project_key),
                project_id: view.project_id.clone(),
                expected_revision: view.revision,
                read_general: change.read_general,
                include_unknown_origin: change.include_unknown_origin,
                read_projects: change.read_projects,
                released: change.released,
                sources,
                confirmation: None,
            };
            self.index.update(&params, confirmed, &admit)
        }

        /// Eine Session, wie der Host sie in `folder` anlegt.
        fn session(&self, folder: &Path, id: &str) -> Result<SessionId, Box<dyn Error>> {
            let session = SessionId::from_str(id);
            let key = project_key(folder);
            self.index.bind_new_session(
                &session,
                &ResolvedProject {
                    project_key: key.clone(),
                    label: String::new(),
                    project_root: folder.to_path_buf(),
                },
            )?;
            let transcript = TranscriptStore::new(&self.sessions).transcript_path(&session)?;
            let directory = transcript.parent().ok_or("session directory missing")?;
            let folder = folder.to_str().ok_or("folder is not UTF-8")?;
            write_session(
                directory,
                id,
                &Spec {
                    project: Some((folder, &key)),
                    cwd: Some(folder),
                    ..visible_spec()
                },
            )?;
            Ok(session)
        }
    }

    fn admit() -> Result<(), HostError> {
        Ok(())
    }

    fn request(
        id: &str,
        name: &str,
        memory: wire::ProjectMemoryChoice,
    ) -> wire::ProjectCreateParams {
        wire::ProjectCreateParams {
            request_id: id.to_owned(),
            name: name.to_owned(),
            memory,
            read_general: false,
            read_projects: false,
            released: false,
            instance_id: None,
            confirmation: None,
        }
    }

    fn target(key: &str) -> wire::ProjectMemoryTarget {
        wire::ProjectMemoryTarget {
            project_key: key.to_owned(),
            instance_id: None,
        }
    }

    fn created_view(
        outcome: ProjectMemoryOutcome<ProjectCreateResult>,
    ) -> Result<ProjectMemoryView, Box<dyn Error>> {
        match outcome {
            ProjectMemoryOutcome::Done(ProjectCreateResult::Created { memory, .. }) => Ok(*memory),
            _ => Err("the project was not created".into()),
        }
    }

    fn applied(
        outcome: ProjectMemoryOutcome<ProjectMemoryChange>,
    ) -> Result<ProjectMemoryView, Box<dyn Error>> {
        match outcome {
            ProjectMemoryOutcome::Done(ProjectMemoryChange::Applied { memory }) => Ok(*memory),
            _ => Err("the change was not applied".into()),
        }
    }

    fn is_refused(
        outcome: &ProjectMemoryOutcome<ProjectCreateResult>,
        expected: ProjectCreateRefusal,
    ) -> bool {
        matches!(
            outcome,
            ProjectMemoryOutcome::Done(ProjectCreateResult::Refused { reason, .. })
                if *reason == expected
        )
    }

    fn is_unavailable(outcome: &ProjectMemoryOutcome<ProjectMemoryChange>) -> bool {
        matches!(
            outcome,
            ProjectMemoryOutcome::Done(ProjectMemoryChange::Unavailable)
        )
    }

    fn release(on: bool) -> PolicyChange {
        PolicyChange {
            released: Some(on),
            ..PolicyChange::default()
        }
    }

    fn children(folder: &Path) -> Result<usize, Box<dyn Error>> {
        Ok(std::fs::read_dir(folder)?.count())
    }

    #[test]
    fn ordinary_methods_never_show_or_open_an_isolated_project() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let folder = shared.parent.join("garden");
        let id = shared.session(&folder, "sess-garden")?;
        let index = &shared.index;

        assert!(all(index)?.is_empty());
        assert!(index.newest(5)?.is_empty());
        assert!(index.row(&id)?.is_none());
        assert!(
            index
                .projects(&ProjectsParams::default())?
                .projects
                .is_empty()
        );
        for key in ["garden", view.project_key.as_str()] {
            assert!(index.resolve_project(key)?.is_none());
            assert!(index.resolve_existing_project(key)?.is_none());
        }
        assert_eq!(children(&shared.parent)?, 1);
        assert_eq!(index.workdir(&id)?, Some(folder));
        Ok(())
    }

    #[test]
    fn without_a_known_home_a_marker_alone_refuses_the_folder() -> TestResult {
        let shared = Shared::new()?;
        shared.isolated("Garden")?;
        let folder = shared.parent.join("garden");
        let id = shared.session(&folder, "sess-garden")?;
        let index = Shared::plain(&shared.sessions, &shared.parent);

        assert!(index.project_memory().is_none());
        for key in ["garden", "orchard-0123456789ab"] {
            assert!(index.resolve_project(key)?.is_none());
        }
        assert_eq!(children(&shared.parent)?, 1);
        assert!(index.workdir(&id)?.is_none());
        assert!(index.row_with_isolated(&id)?.is_none());
        assert!(index.session_badge(&id)?.is_none());
        let page = index.projects_with_isolated(&ProjectsParams::default())?;
        assert!(page.projects.is_empty());
        let project = ResolvedProject {
            project_key: project_key(&folder),
            label: String::new(),
            project_root: folder,
        };
        assert!(matches!(
            index.bind_new_session(&SessionId::from_str("sess-new"), &project),
            Err(HostError::Denied(_))
        ));
        Ok(())
    }

    #[test]
    fn isolated_projects_are_listed_and_paged_with_ordinary_ones() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let empty = shared.isolated("Empty")?;
        let garden = shared.parent.join("garden");
        let notes = shared.world.folder("projects/notes")?;
        for number in 0..3 {
            shared.session(&garden, &format!("sess-g{number}"))?;
            shared.session(&notes, &format!("sess-n{number}"))?;
        }

        let projects = shared
            .index
            .projects_with_isolated(&ProjectsParams::default())?
            .projects;
        assert_eq!(projects.len(), 3);
        let summary = |key: &str| projects.iter().find(|project| project.project_key == key);
        let listed = summary(&view.project_key).ok_or("isolated project missing")?;
        assert_eq!((listed.label.as_str(), listed.session_count), ("Garden", 3));
        let badge = listed.memory.as_ref().ok_or("badge missing")?;
        assert_eq!(badge.state, ProjectMemoryState::Isolated);
        assert_eq!(badge.part_id, view.part_id);
        let listed = summary(&empty.project_key).ok_or("empty project missing")?;
        assert_eq!(listed.session_count, 0);
        let listed = summary(&project_key(&notes)).ok_or("ordinary project missing")?;
        assert!(listed.memory.is_none());

        let mut params = PageParams {
            limit: Some(2),
            ..PageParams::default()
        };
        let mut rows = Vec::new();
        loop {
            let page = shared.index.page_with_isolated(&params)?;
            rows.extend(page.rows);
            params.cursor = page.next_cursor;
            if params.cursor.is_none() {
                break;
            }
        }
        let distinct: HashSet<&str> = rows.iter().map(|row| row.session_id.as_str()).collect();
        assert_eq!((rows.len(), distinct.len()), (6, 6));
        assert!(rows.windows(2).all(|pair| {
            pair[0].updated_at.as_millisecond() >= pair[1].updated_at.as_millisecond()
        }));

        let page = shared.index.page_with_isolated(&PageParams {
            project_key: Some(view.project_key.clone()),
            ..PageParams::default()
        })?;
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0].project_label.as_deref(), Some("Garden"));
        Ok(())
    }

    #[test]
    fn a_session_of_another_assistant_stays_hidden() -> TestResult {
        let shared = Shared::new()?;
        shared.isolated("Garden")?;
        let folder = shared.parent.join("garden");
        let foreign = shared.world.session(&folder, "sess-foreign")?;
        let index = &shared.index;

        assert!(index.row_with_isolated(&foreign)?.is_none());
        assert!(index.session_badge(&foreign)?.is_none());
        assert!(index.workdir(&foreign)?.is_none());
        assert!(
            index
                .page_with_isolated(&PageParams::default())?
                .rows
                .is_empty()
        );
        assert!(matches!(
            index.bind_fork(&foreign, &SessionId::from_str("sess-copy")),
            Err(HostError::Denied(_))
        ));
        Ok(())
    }

    #[test]
    fn a_fork_stays_in_the_part_of_its_source() -> TestResult {
        let shared = Shared::new()?;
        shared.isolated("Garden")?;
        let source = shared.session(&shared.parent.join("garden"), "sess-source")?;
        let copy = SessionId::from_str("sess-copy");

        shared.index.bind_fork(&source, &copy)?;
        assert!(session_part(&shared.sessions, &copy)? == session_part(&shared.sessions, &source)?);
        Ok(())
    }

    #[test]
    fn a_reader_of_a_released_project_is_named_and_not_forked() -> TestResult {
        let shared = Shared::new()?;
        let notes = shared.world.folder("projects/notes")?;
        let chat = shared.session(&notes, "sess-reader")?;
        let mut record = register_ordinary(&shared.world.home, &notes, "Notes")?;
        let principal = UiaPrincipal::profile_root("default")?;
        let parts = ProjectPartStore::new(harw_home::project_parts_dir(
            &shared.world.home.join("profiles/default"),
        ));
        let reading = harw_memory::ProjectId::parse(record.id.as_str())?;
        let index = &shared.index;
        assert!(index.session_badge(&chat)?.is_none());
        index.bind_fork(&chat, &SessionId::from_str("sess-copy"))?;

        for (name, named) in [("Garden", true), ("Cellar", false)] {
            let view = shared.isolated(name)?;
            applied(shared.update(&view, release(true), None, true)?)?;
            let RegistryState::Present(registry) = ProjectRegistry::load(&shared.world.home)?
            else {
                return Err("registry missing".into());
            };
            let source = registry
                .records()
                .iter()
                .find(|source| source.project_key() == view.project_key)
                .ok_or("source missing")?;
            record = select_source(
                &shared.world.home,
                &record.id,
                &principal,
                record.revision,
                &source.id,
            )?;
            let part = harw_memory::PartId::parse(source.part_id(&principal).as_str())?;
            parts.create(&part, &harw_memory::ProjectId::parse(source.id.as_str())?)?;
            parts.record_reader(&part, chat.as_str(), &reading)?;

            // Zwei Quellen haben keinen gemeinsamen Ort für Gelerntes.
            let badge = index.session_badge(&chat)?;
            assert_eq!(badge.is_some(), named);
            if let Some(badge) = badge {
                assert_eq!(badge.state, ProjectMemoryState::Ordinary);
                assert!(badge.part_id.is_none() && badge.settings.is_none());
                let learned = badge.learned_in.ok_or("learned_in missing")?;
                assert_eq!(learned.label, name);
                assert_eq!(learned.project_key, view.project_key);
            }
            assert!(matches!(
                index.bind_fork(&chat, &SessionId::from_str("sess-copy")),
                Err(HostError::Denied(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn a_normal_project_is_created_once_and_can_be_opened() -> TestResult {
        let shared = Shared::new()?;
        let params = request("r1", "My Notes!", wire::ProjectMemoryChoice::Normal);
        let view = created_view(shared.create(&params, false)?)?;
        assert!(view.state == ProjectMemoryState::Ordinary && view.settings.is_none());
        let opened = shared
            .index
            .resolve_project(&view.project_key)?
            .ok_or("new project is not reachable")?;
        assert_eq!(opened.project_root, shared.parent.join("my-notes"));

        let again = created_view(shared.create(&params, false)?)?;
        assert!(again.project_id == view.project_id);
        let other = request("r1", "Other", wire::ProjectMemoryChoice::Normal);
        assert!(is_refused(
            &shared.create(&other, false)?,
            ProjectCreateRefusal::RequestMismatch
        ));
        let known = request("r2", "My Notes!", wire::ProjectMemoryChoice::Normal);
        assert!(is_refused(
            &shared.create(&known, false)?,
            ProjectCreateRefusal::KnownProject
        ));
        assert_eq!(children(&shared.parent)?, 1);
        Ok(())
    }

    #[test]
    fn an_isolated_project_needs_consent_for_switches_and_is_created_once() -> TestResult {
        let shared = Shared::new()?;
        let params = wire::ProjectCreateParams {
            released: true,
            ..request("r1", "Garden", wire::ProjectMemoryChoice::Isolated)
        };
        assert!(matches!(
            shared.create(&params, false)?,
            ProjectMemoryOutcome::ConfirmFirst
        ));
        assert_eq!(children(&shared.parent)?, 0);
        let view = created_view(shared.create(&params, true)?)?;
        assert!(view.settings.is_some_and(|settings| settings.released));

        // Eine Wiederholung ändert nichts und fragt nicht noch einmal.
        let again = created_view(shared.create(&params, false)?)?;
        assert!(again == view);
        let other = request("r1", "Garden", wire::ProjectMemoryChoice::Isolated);
        assert!(is_refused(
            &shared.create(&other, false)?,
            ProjectCreateRefusal::RequestMismatch
        ));
        Ok(())
    }

    #[test]
    fn a_used_folder_never_becomes_an_isolated_project() -> TestResult {
        let shared = Shared::new()?;
        let notes = shared.world.folder("projects/notes")?;
        shared.session(&notes, "sess-notes")?;
        let params = request("r1", "Notes", wire::ProjectMemoryChoice::Isolated);
        let ProjectMemoryOutcome::Done(ProjectCreateResult::Refused { reason, existing }) =
            shared.create(&params, true)?
        else {
            return Err("a known folder was accepted".into());
        };
        assert_eq!(reason, ProjectCreateRefusal::KnownProject);
        assert_eq!(
            existing.map(|name| name.project_key),
            Some(project_key(&notes))
        );
        assert!(
            shared
                .index
                .resolve_project(&project_key(&notes))?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn an_unreadable_session_stops_the_creation_without_a_trace() -> TestResult {
        let shared = Shared::new()?;
        std::fs::write(shared.sessions.join("sess-broken.meta.json"), "{")?;
        let params = request("r1", "Garden", wire::ProjectMemoryChoice::Isolated);
        assert!(is_refused(
            &shared.create(&params, true)?,
            ProjectCreateRefusal::Unavailable
        ));
        assert_eq!(children(&shared.parent)?, 0);
        Ok(())
    }

    #[test]
    fn a_creation_that_lost_its_admission_is_uncertain_and_can_be_repeated() -> TestResult {
        let shared = Shared::new()?;
        let params = request("r1", "Garden", wire::ProjectMemoryChoice::Isolated);
        let steps = std::cell::Cell::new(0);
        // Ordner und Eintrag entstehen noch, der nächste Schritt nicht mehr.
        let admitted = || {
            steps.set(steps.get() + 1);
            if steps.get() > 2 {
                Err(HostError::Revoked)
            } else {
                Ok(())
            }
        };
        assert!(matches!(
            shared.index.create(&params, false, &admitted)?,
            ProjectMemoryOutcome::Done(ProjectCreateResult::Unknown)
        ));
        let key = project_key(&shared.parent.join("garden"));
        assert!(shared.view(&key)?.state == ProjectMemoryState::Locked);
        assert!(shared.index.resolve_isolated_project(&key)?.is_none());

        let view = created_view(shared.create(&params, false)?)?;
        assert_eq!(view.project_key, key);
        assert!(shared.index.resolve_isolated_project(&key)?.is_some());
        Ok(())
    }

    #[test]
    fn a_source_is_pinned_to_the_release_the_owner_saw() -> TestResult {
        let shared = Shared::new()?;
        let source = shared.isolated("Source")?;
        let reader = shared.isolated("Reader")?;
        assert!(matches!(
            shared.update(&source, release(true), None, false)?,
            ProjectMemoryOutcome::ConfirmFirst
        ));
        assert!(shared.view(&source.project_key)? == source);
        let source = applied(shared.update(&source, release(true), None, true)?)?;

        let offered = shared.index.sources(&target(&reader.project_key))?.sources;
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].release_epoch.get(), 1);
        assert!(
            shared
                .index
                .sources(&target(&source.project_key))?
                .sources
                .is_empty()
        );
        let pin = wire::ProjectSourceSelection {
            project_id: offered[0].project_id.clone(),
            release_epoch: offered[0].release_epoch,
        };
        let select = PolicyChange::default();

        // Beendet und neu freigegeben: die alte Zusage gilt nicht mehr.
        let source = applied(shared.update(&source, release(false), None, false)?)?;
        applied(shared.update(&source, release(true), None, true)?)?;
        assert!(is_unavailable(&shared.update(
            &reader,
            select,
            Some(vec![pin.clone()]),
            true
        )?));
        assert!(shared.view(&reader.project_key)? == reader);

        let current = shared.index.sources(&target(&reader.project_key))?.sources;
        assert_eq!(current[0].release_epoch.get(), 2);
        let pin = wire::ProjectSourceSelection {
            release_epoch: current[0].release_epoch,
            ..pin
        };
        assert!(matches!(
            shared.update(&reader, select, Some(vec![pin.clone()]), false)?,
            ProjectMemoryOutcome::ConfirmFirst
        ));
        let chosen = applied(shared.update(&reader, select, Some(vec![pin.clone()]), true)?)?;
        assert!(chosen.selected == vec![pin.clone()] && chosen.revision > reader.revision);

        // Veraltete Revision, dann eine Änderung ohne Inhalt.
        assert!(matches!(
            shared.update(&reader, select, Some(Vec::new()), true)?,
            ProjectMemoryOutcome::Done(ProjectMemoryChange::Conflict { revision })
                if revision == chosen.revision
        ));
        assert!(matches!(
            shared.update(&chosen, select, Some(vec![pin]), false),
            Err(HostError::Protocol(_))
        ));
        let cleared = applied(shared.update(&chosen, select, Some(Vec::new()), false)?)?;
        assert!(cleared.selected.is_empty());
        Ok(())
    }

    #[test]
    fn an_ordinary_project_gets_a_source_but_never_a_switch() -> TestResult {
        let shared = Shared::new()?;
        let source = shared.isolated("Source")?;
        applied(shared.update(&source, release(true), None, true)?)?;
        let notes = shared.world.folder("projects/notes")?;
        shared.session(&notes, "sess-notes")?;
        let view = shared.view(&project_key(&notes))?;
        assert!(view.revision == 0 && view.project_id.is_none());

        assert!(matches!(
            shared.update(&view, release(true), None, true),
            Err(HostError::Protocol(_))
        ));
        let offered = shared.index.sources(&target(&view.project_key))?.sources;
        let pins = offered
            .iter()
            .map(|source| wire::ProjectSourceSelection {
                project_id: source.project_id.clone(),
                release_epoch: source.release_epoch,
            })
            .collect();
        let chosen = applied(shared.update(&view, PolicyChange::default(), Some(pins), true)?)?;
        assert!(chosen.state == ProjectMemoryState::Ordinary);
        assert!(chosen.selected.len() == 1 && chosen.part_id.is_none());
        Ok(())
    }

    #[test]
    fn deleting_needs_the_exact_name_and_closes_the_part() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let folder = shared.parent.join("garden");
        let id = shared.session(&folder, "sess-garden")?;
        let mut params = wire::ProjectMemoryDeleteParams {
            target: target(&view.project_key),
            project_id: view.project_id.clone().ok_or("project id missing")?,
            part_id: view.part_id.clone().ok_or("part id missing")?,
            expected_revision: view.revision,
            name: "garden".to_owned(),
            delete_chats: false,
            confirmation: None,
        };
        assert!(is_unavailable(&shared.index.delete(&params, true, &admit)?));
        params.name = "Garden".to_owned();
        for delete_chats in [true, false] {
            params.delete_chats = delete_chats;
            assert!(matches!(
                shared.index.delete(&params, false, &admit)?,
                ProjectMemoryOutcome::ConfirmFirst
            ));
        }
        assert!(shared.view(&view.project_key)? == view);

        let deleted = applied(shared.index.delete(&params, true, &admit)?)?;
        assert!(deleted.state == ProjectMemoryState::Deleted);
        assert!(deleted.revision > view.revision);
        assert!(shared.index.workdir(&id)?.is_none());
        assert!(shared.index.resolve_project("garden")?.is_none());
        assert!(folder.is_dir());
        // Nicht mitgewählt, also noch da.
        let transcript = TranscriptStore::new(&shared.sessions).transcript_path(&id)?;
        assert!(transcript.is_file());
        Ok(())
    }

    /// Löschen des Projekts `view` samt seiner Chats.
    fn deletion_with_chats(
        view: &ProjectMemoryView,
    ) -> Result<wire::ProjectMemoryDeleteParams, Box<dyn Error>> {
        Ok(wire::ProjectMemoryDeleteParams {
            target: target(&view.project_key),
            project_id: view.project_id.clone().ok_or("project id missing")?,
            part_id: view.part_id.clone().ok_or("part id missing")?,
            expected_revision: view.revision,
            name: view.label.clone(),
            delete_chats: true,
            confirmation: None,
        })
    }

    #[test]
    fn the_chats_of_a_project_go_with_it_when_chosen() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let gone = shared.session(&shared.parent.join("garden"), "sess-garden")?;
        shared.isolated("Orchard")?;
        let other = shared.session(&shared.parent.join("orchard"), "sess-orchard")?;
        let notes = shared.world.folder("projects/notes")?;
        let ordinary = shared.session(&notes, "sess-notes")?;
        let store = TranscriptStore::new(&shared.sessions);
        let path = store.transcript_path(&gone)?;

        let params = deletion_with_chats(&view)?;
        let deleted = applied(shared.index.delete(&params, true, &admit)?)?;
        assert!(deleted.state == ProjectMemoryState::Deleted);
        assert!(!path.exists());
        assert!(!path.with_file_name("sess-garden.meta.json").exists());
        // Der Chat bleibt seinem Teil zugeordnet und wird nie zu einem gewöhnlichen.
        assert!(session_part(&shared.sessions, &gone)?.is_some());
        for kept in [&other, &ordinary] {
            assert!(store.transcript_path(kept)?.is_file());
            assert!(shared.index.workdir(kept)?.is_some());
        }
        Ok(())
    }

    #[test]
    fn a_chat_in_use_keeps_the_project_unchanged() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let id = shared.session(&shared.parent.join("garden"), "sess-garden")?;
        let lease = SessionLease::acquire(&shared.sessions, &id, HolderKind::Gateway)?;
        let params = deletion_with_chats(&view)?;
        for confirmed in [false, true] {
            assert!(matches!(
                shared.index.delete(&params, confirmed, &admit),
                Err(HostError::Busy(_))
            ));
        }
        assert!(shared.view(&view.project_key)? == view);
        drop(lease);
        applied(shared.index.delete(&params, true, &admit)?)?;
        Ok(())
    }

    #[test]
    fn an_interrupted_deletion_with_chats_is_finished_at_the_next_start() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let id = shared.session(&shared.parent.join("garden"), "sess-garden")?;
        let path = TranscriptStore::new(&shared.sessions).transcript_path(&id)?;
        // Verliert die Zulassung, sobald das Löschen beschlossen ist.
        let begun = || {
            shared
                .view(&view.project_key)
                .is_ok_and(|now| now.state != ProjectMemoryState::Isolated)
        };
        let admitted = || {
            if begun() {
                Err(HostError::Revoked)
            } else {
                Ok(())
            }
        };
        let params = deletion_with_chats(&view)?;
        assert!(matches!(
            shared.index.delete(&params, true, &admitted)?,
            ProjectMemoryOutcome::Done(ProjectMemoryChange::Unknown)
        ));
        assert!(begun());
        assert!(path.is_file());

        // Noch in Benutzung: der nächste Start lässt alles stehen.
        let lease = SessionLease::acquire(&shared.sessions, &id, HolderKind::Tui)?;
        shared.index.resume_project_memory();
        assert!(path.is_file());
        assert!(shared.view(&view.project_key)?.state != ProjectMemoryState::Deleted);
        drop(lease);

        shared.index.resume_project_memory();
        assert!(!path.exists());
        assert!(shared.view(&view.project_key)?.state == ProjectMemoryState::Deleted);
        Ok(())
    }

    #[test]
    fn a_moved_project_takes_its_sessions_along() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let old = shared.parent.join("garden");
        let new = shared.parent.join("orchard");
        let id = shared.session(&old, "sess-garden")?;
        std::fs::rename(&old, &new)?;
        assert!(shared.index.workdir(&id)?.is_none());
        assert!(shared.index.resolve_project("orchard")?.is_none());

        let locked = shared.view(&project_key(&new))?;
        assert!(locked.state == ProjectMemoryState::Locked);
        assert!(locked.project_id == view.project_id);
        assert!(shared.index.resolve_project(&locked.project_key)?.is_none());
        let mut params = wire::ProjectMemoryRelinkParams {
            project_key: view.project_key.clone(),
            project_id: locked.project_id.clone().ok_or("project id missing")?,
            expected_revision: locked.revision,
            decision: ProjectFolderDecision::Moved,
            confirmation: None,
        };
        // Nur ein gelisteter gesperrter Ordner ist ein Ziel.
        assert!(is_unavailable(&shared.index.relink(&params, true, &admit)?));
        params.project_key = locked.project_key.clone();
        assert!(matches!(
            shared.index.relink(&params, false, &admit)?,
            ProjectMemoryOutcome::ConfirmFirst
        ));
        let moved = applied(shared.index.relink(&params, true, &admit)?)?;
        assert!(moved.state == ProjectMemoryState::Isolated);
        assert_eq!(moved.project_key, params.project_key);
        assert_eq!(shared.index.workdir(&id)?, Some(new));
        // Der alte Schlüssel eines Clients legt keinen gewöhnlichen Ordner an.
        assert!(shared.index.resolve_project(&view.project_key)?.is_none());
        assert_eq!(children(&shared.parent)?, 1);
        Ok(())
    }

    #[test]
    fn a_nested_folder_can_join_the_project_around_it() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let nested = shared.parent.join("garden/tools");
        std::fs::create_dir_all(nested.join(harw_home::project_dir_name()))?;
        let key = project_key(&nested);
        let locked = shared.view(&key)?;
        assert!(locked.state == ProjectMemoryState::Locked);
        assert!(shared.index.resolve_project(&key)?.is_none());
        assert_eq!(children(&shared.parent)?, 1);
        let params = wire::ProjectMemoryRelinkParams {
            project_key: key.clone(),
            project_id: view.project_id.clone().ok_or("project id missing")?,
            expected_revision: locked.revision,
            decision: ProjectFolderDecision::PartOf,
            confirmation: None,
        };
        let joined = applied(shared.index.relink(&params, true, &admit)?)?;
        assert_eq!(joined.project_key, key);
        assert!(joined.project_id == view.project_id);
        assert_eq!(joined.label, "Garden");
        Ok(())
    }

    #[test]
    fn a_bound_session_without_its_folder_has_no_workdir() -> TestResult {
        let shared = Shared::new()?;
        shared.isolated("Garden")?;
        let folder = shared.parent.join("garden");
        let id = shared.session(&folder, "sess-garden")?;
        std::fs::remove_dir_all(&folder)?;
        assert!(shared.index.workdir(&id)?.is_none());
        std::fs::create_dir(&folder)?;
        assert!(shared.index.workdir(&id)?.is_none());
        Ok(())
    }

    #[test]
    fn a_damaged_registry_opens_nothing_isolated() -> TestResult {
        let shared = Shared::new()?;
        let view = shared.isolated("Garden")?;
        let folder = shared.parent.join("garden");
        let id = shared.session(&folder, "sess-garden")?;
        shared.world.damage_registry()?;
        let index = &shared.index;

        assert!(index.row_with_isolated(&id)?.is_none());
        assert!(index.workdir(&id)?.is_none());
        for key in ["garden", "brand-new", view.project_key.as_str()] {
            assert!(index.resolve_project(key)?.is_none());
        }
        assert_eq!(children(&shared.parent)?, 1);
        assert!(matches!(
            shared.view(&view.project_key),
            Err(HostError::Storage(_))
        ));
        assert!(is_refused(
            &shared.create(
                &request("r2", "Second", wire::ProjectMemoryChoice::Isolated),
                true
            )?,
            ProjectCreateRefusal::Unavailable
        ));
        Ok(())
    }

    impl Shared {
        /// Der Teil des Hosts im Projekt `view` und der Name seiner Jobs.
        fn part(&self, view: &ProjectMemoryView) -> Result<(PathBuf, LedgerId), Box<dyn Error>> {
            let part = view.part_id.as_ref().ok_or("part id missing")?.as_str();
            self.part_named(part)
        }

        fn part_named(&self, part: &str) -> Result<(PathBuf, LedgerId), Box<dyn Error>> {
            let dir = self
                .index
                .scope()?
                .part_store()
                .part_dir(&harw_memory::PartId::parse(part)?);
            Ok((dir, LedgerId::of_part(part)))
        }

        /// Ein benutztes Projekt, dessen Teil ein leeres Job-Verzeichnis hat.
        fn working(
            &self,
            name: &str,
        ) -> Result<(ProjectMemoryView, PathBuf, LedgerId), Box<dyn Error>> {
            let view = self.isolated(name)?;
            let slug = folder_slug(name);
            self.session(&self.parent.join(&slug), &format!("sess-{slug}"))?;
            let (dir, id) = self.part(&view)?;
            std::fs::create_dir(dir.join("jobs"))?;
            Ok((view, dir, id))
        }

        fn ledgers(&self) -> &dyn ProjectJobLedgers {
            &self.index
        }
    }

    /// Nichts gelistet, und ob Arbeit eines Projekts fehlt.
    fn nothing_listed(ledgers: &dyn ProjectJobLedgers, unread: bool) -> bool {
        let list = ledgers.list();
        list.open.is_empty() && list.unread == unread
    }

    #[test]
    fn the_jobs_of_active_projects_are_found_without_creating_anything() -> TestResult {
        let shared = Shared::new()?;
        let ledgers = shared.ledgers();
        assert!(nothing_listed(ledgers, false));
        let (_, garden_dir, garden) = shared.working("Garden")?;
        let empty = shared.isolated("Empty")?;
        shared.session(&shared.parent.join("empty"), "sess-empty")?;
        let (empty_dir, empty) = shared.part(&empty)?;
        assert!(empty_dir.is_dir());

        let list = ledgers.list();
        assert!(!list.unread);
        assert_eq!(list.open.len(), 1);
        assert!(list.open[0].0 == garden);
        assert_eq!(list.open[0].1.root(), garden_dir.join("jobs"));
        assert!(matches!(
            ledgers.open(&garden),
            ProjectLedger::Open(store) if store.root() == garden_dir.join("jobs")
        ));
        assert!(matches!(ledgers.open(&empty), ProjectLedger::Empty));
        assert!(!empty_dir.join("jobs").exists());

        // Jeder Name führt nur zu seinem eigenen Projekt.
        let (_, orchard_dir, orchard) = shared.working("Orchard")?;
        assert_eq!(ledgers.list().open.len(), 2);
        assert!(matches!(
            ledgers.open(&orchard),
            ProjectLedger::Open(store) if store.root() == orchard_dir.join("jobs")
        ));
        assert!(matches!(
            ledgers.open(&LedgerId::of_part("nowhere")),
            ProjectLedger::Unknown
        ));
        Ok(())
    }

    #[test]
    fn a_moved_or_deleted_project_opens_no_jobs() -> TestResult {
        let shared = Shared::new()?;
        let ledgers = shared.ledgers();
        let (garden_view, _, garden) = shared.working("Garden")?;
        let (_, _, orchard) = shared.working("Orchard")?;
        let params = deletion_with_chats(&garden_view)?;
        applied(shared.index.delete(&params, true, &admit)?)?;
        assert!(matches!(ledgers.open(&garden), ProjectLedger::Empty));
        let list = ledgers.list();
        assert!(!list.unread);
        assert_eq!(list.open.len(), 1);
        assert!(list.open[0].0 == orchard);

        std::fs::rename(
            shared.parent.join("orchard"),
            shared.parent.join("elsewhere"),
        )?;
        assert!(nothing_listed(ledgers, true));
        assert!(matches!(ledgers.open(&orchard), ProjectLedger::Unread));
        Ok(())
    }

    #[test]
    fn a_damaged_registry_reports_unread_work() -> TestResult {
        let shared = Shared::new()?;
        let (_, _, garden) = shared.working("Garden")?;
        shared.world.damage_registry()?;
        assert!(nothing_listed(shared.ledgers(), true));
        assert!(matches!(
            shared.ledgers().open(&garden),
            ProjectLedger::Unread
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_job_directory_is_never_followed() -> TestResult {
        let shared = Shared::new()?;
        let (_, dir, garden) = shared.working("Garden")?;
        let target = shared.world.folder("elsewhere")?;
        std::fs::remove_dir(dir.join("jobs"))?;
        std::os::unix::fs::symlink(target, dir.join("jobs"))?;
        assert!(nothing_listed(shared.ledgers(), true));
        assert!(matches!(
            shared.ledgers().open(&garden),
            ProjectLedger::Unread
        ));
        Ok(())
    }

    #[test]
    fn the_jobs_of_another_assistant_do_not_exist_here() -> TestResult {
        let shared = Shared::new()?;
        shared.isolated("Garden")?;
        let foreign = shared
            .world
            .session(&shared.parent.join("garden"), "sess-foreign")?;
        let part = session_part(&shared.sessions, &foreign)?.ok_or("part missing")?;
        let (dir, id) = shared.part_named(part.as_str())?;
        std::fs::create_dir_all(dir.join("jobs"))?;
        assert!(nothing_listed(shared.ledgers(), false));
        assert!(matches!(shared.ledgers().open(&id), ProjectLedger::Unknown));
        Ok(())
    }

    #[test]
    fn an_index_without_the_project_knows_no_jobs() -> TestResult {
        let shared = Shared::new()?;
        let (_, _, garden) = shared.working("Garden")?;
        // Einer kennt das Home nicht, der andere teilt nur einen anderen Ordner.
        let plain = Shared::plain(&shared.sessions, &shared.parent);
        let elsewhere = FsProfileIndex::open(
            shared.sessions.clone(),
            IndexOptions {
                share_roots: vec![shared.world.folder("elsewhere")?],
                ..IndexOptions::default()
            },
        )
        .with_project_memory(&shared.world.home, Vec::new());
        for index in [&plain, &elsewhere] {
            let ledgers: &dyn ProjectJobLedgers = index;
            assert!(nothing_listed(ledgers, false));
            assert!(matches!(ledgers.open(&garden), ProjectLedger::Unknown));
        }
        Ok(())
    }

    /// Verwaltung im Namen gehosteter UIAs.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    mod hosted {
        use harw_session_host::uia_catalog::PersonalUiaRecord;

        use super::*;
        use crate::personal_uia_project::tests::{Hosted, hosted_delete_open};
        use crate::runtime_entry::memory_fixture::tree;

        /// [`Shared`] mit zwei gehosteten UIAs des Besitzers.
        struct Both {
            shared: Shared,
            hosted: Hosted,
        }

        fn id(record: &PersonalUiaRecord) -> Option<AssistantInstanceId> {
            Some(record.instance.instance_id.clone())
        }

        fn of(record: &PersonalUiaRecord, key: &str) -> wire::ProjectMemoryTarget {
            wire::ProjectMemoryTarget {
                instance_id: id(record),
                ..target(key)
            }
        }

        impl Both {
            fn new() -> Result<Self, Box<dyn Error>> {
                let mut shared = Shared::new()?;
                let hosted = Hosted::install(&shared.world.home)?;
                shared.index = shared
                    .index
                    .with_hosted_assistants(hosted.remote.clone(), hosted.tenant.clone());
                Ok(Self { shared, hosted })
            }

            fn index(&self) -> &FsProfileIndex {
                &self.shared.index
            }

            /// Löschen des Teils von `record`, wie ihn sein `view` zeigt.
            fn deletion(
                &self,
                record: &PersonalUiaRecord,
                view: &ProjectMemoryView,
                delete_chats: bool,
            ) -> Result<wire::ProjectMemoryDeleteParams, Box<dyn Error>> {
                Ok(wire::ProjectMemoryDeleteParams {
                    target: of(record, &view.project_key),
                    delete_chats,
                    ..deletion_with_chats(view)?
                })
            }
        }

        fn release_for(
            record: &PersonalUiaRecord,
            view: &ProjectMemoryView,
        ) -> wire::ProjectMemoryUpdateParams {
            wire::ProjectMemoryUpdateParams {
                target: of(record, &view.project_key),
                project_id: view.project_id.clone(),
                expected_revision: view.revision,
                read_general: None,
                include_unknown_origin: None,
                read_projects: None,
                released: Some(true),
                sources: None,
                confirmation: None,
            }
        }

        fn names_an_instance(view: &ProjectMemoryView) -> Result<bool, Box<dyn Error>> {
            Ok(serde_json::to_value(view)?.get("instance_id").is_some())
        }

        #[test]
        fn an_assistant_has_its_own_part_and_policy() -> TestResult {
            let both = Both::new()?;
            let (index, first) = (both.index(), &both.hosted.first);
            let local = both.shared.isolated("Garden")?;
            let reader = both.shared.isolated("Reader")?;
            let key = local.project_key.as_str();
            assert!(!names_an_instance(&local)?);

            let own = index.view(&of(first, key))?;
            assert!(names_an_instance(&own)? && own.instance_id == id(first));
            assert!(own.state == ProjectMemoryState::Isolated);
            assert!(own.project_id == local.project_id && own.part_id != local.part_id);
            let other = index.view(&of(&both.hosted.second, key))?;
            assert!(other.part_id != own.part_id && other.part_id != local.part_id);

            let params = release_for(first, &own);
            assert!(matches!(
                index.update(&params, false, &admit)?,
                ProjectMemoryOutcome::ConfirmFirst
            ));
            let released = applied(index.update(&params, true, &admit)?)?;
            assert!(released.instance_id == id(first));
            assert!(released.settings.is_some_and(|settings| settings.released));
            let after = both.shared.view(key)?;
            assert!(after.settings == local.settings && after.part_id == local.part_id);
            assert!(!names_an_instance(&after)?);

            // Die Freigabe gilt nur für die UIA, die sie erteilt hat.
            let offered = index.sources(&of(first, &reader.project_key))?.sources;
            assert_eq!(offered.len(), 1);
            assert!(local.project_id.as_ref() == Some(&offered[0].project_id));
            assert!(
                index
                    .sources(&target(&reader.project_key))?
                    .sources
                    .is_empty()
            );
            Ok(())
        }

        #[test]
        fn a_created_project_belongs_to_the_named_assistant() -> TestResult {
            let both = Both::new()?;
            let (index, first, second) = (both.index(), &both.hosted.first, &both.hosted.second);
            for (request_id, memory) in [
                ("r1", wire::ProjectMemoryChoice::Isolated),
                ("r2", wire::ProjectMemoryChoice::Normal),
            ] {
                let mut params = request(request_id, request_id, memory);
                params.instance_id = id(first);
                let view = created_view(index.create(&params, false, &admit)?)?;
                assert!(view.instance_id == id(first));
                let again = created_view(index.create(&params, false, &admit)?)?;
                assert!(again == view);
                for instance_id in [id(second), None] {
                    params.instance_id = instance_id;
                    assert!(is_refused(
                        &index.create(&params, false, &admit)?,
                        ProjectCreateRefusal::RequestMismatch
                    ));
                }
            }
            Ok(())
        }

        #[test]
        fn an_unknown_or_unconfigured_assistant_never_becomes_the_host() -> TestResult {
            let both = Both::new()?;
            let view = both.shared.isolated("Garden")?;
            let first = &both.hosted.first;
            let plain = Shared::plain(&both.shared.sessions, &both.shared.parent)
                .with_project_memory(&both.shared.world.home, Vec::new());
            let mut unknown = first.clone();
            unknown.instance.instance_id = AssistantInstanceId::parse("assistant-c")?;
            for (index, record) in [(&plain, first), (both.index(), &unknown)] {
                let named = of(record, &view.project_key);
                assert!(matches!(index.view(&named), Err(HostError::NotFound)));
                assert!(matches!(index.sources(&named), Err(HostError::NotFound)));
                let mut params = request("r1", "Orchard", wire::ProjectMemoryChoice::Isolated);
                params.instance_id = id(record);
                assert!(is_refused(
                    &index.create(&params, true, &admit)?,
                    ProjectCreateRefusal::Unavailable
                ));
                let release = release_for(record, &view);
                assert!(is_unavailable(&index.update(&release, true, &admit)?));
                let deletion = both.deletion(record, &view, true)?;
                assert!(is_unavailable(&index.delete(&deletion, true, &admit)?));
            }
            assert!(both.shared.view(&view.project_key)? == view);
            assert_eq!(children(&both.shared.parent)?, 1);
            Ok(())
        }

        #[test]
        fn deleting_an_unused_part_leaves_the_part_of_the_host() -> TestResult {
            let both = Both::new()?;
            let (index, second) = (both.index(), &both.hosted.second);
            let local = both.shared.isolated("Garden")?;
            let chat = both
                .shared
                .session(&both.shared.parent.join("garden"), "sess-garden")?;
            let own = index.view(&of(second, &local.project_key))?;
            // Der Teil der UIA, aber ohne ihren Namen.
            let mut params = both.deletion(second, &own, true)?;
            params.target.instance_id = None;
            assert!(is_unavailable(&index.delete(&params, true, &admit)?));

            params.target.instance_id = id(second);
            let deleted = applied(index.delete(&params, true, &admit)?)?;
            assert!(deleted.state == ProjectMemoryState::Deleted);
            assert!(deleted.instance_id == id(second));
            let after = both.shared.view(&local.project_key)?;
            assert!(after.state == ProjectMemoryState::Isolated);
            assert!(index.workdir(&chat)?.is_some());
            Ok(())
        }

        #[test]
        fn a_running_chat_of_the_assistant_keeps_its_part() -> TestResult {
            let both = Both::new()?;
            let (index, first) = (both.index(), &both.hosted.first);
            let local = both.shared.isolated("Garden")?;
            let project = local.project_id.as_ref().ok_or("project id missing")?;
            let chat = both.hosted.conversation(first, project)?.session;
            let transcripts = both.hosted.transcripts(first)?;
            let own = index.view(&of(first, &local.project_key))?;
            let lease = SessionLease::acquire(&transcripts, &chat, HolderKind::Gateway)?;
            for (delete_chats, confirmed) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let params = both.deletion(first, &own, delete_chats)?;
                assert!(matches!(
                    index.delete(&params, confirmed, &admit),
                    Err(HostError::Busy(_))
                ));
            }
            assert!(index.view(&of(first, &local.project_key))? == own);
            drop(lease);
            let params = both.deletion(first, &own, false)?;
            applied(index.delete(&params, true, &admit)?)?;
            let kept = TranscriptStore::new(&transcripts).transcript_path(&chat)?;
            assert!(kept.is_file());
            Ok(())
        }

        #[test]
        fn an_interrupted_deletion_waits_for_the_directory_of_its_assistant() -> TestResult {
            let both = Both::new()?;
            let (index, second) = (both.index(), &both.hosted.second);
            let home = &both.shared.world.home;
            let local = both.shared.isolated("Garden")?;
            let project = local.project_id.as_ref().ok_or("project id missing")?;
            let chat = both.hosted.conversation(second, project)?.session;
            let path =
                TranscriptStore::new(&both.hosted.transcripts(second)?).transcript_path(&chat)?;
            let own = index.view(&of(second, &local.project_key))?;
            let admitted = || match hosted_delete_open(home) {
                Ok(false) => Ok(()),
                _ => Err(HostError::Revoked),
            };
            let params = both.deletion(second, &own, true)?;
            assert!(matches!(
                index.delete(&params, true, &admitted)?,
                ProjectMemoryOutcome::Done(ProjectMemoryChange::Unknown)
            ));
            assert!(hosted_delete_open(home)? && path.is_file());

            let directory = both.hosted.directory(second)?;
            let away = directory.with_extension("away");
            std::fs::rename(&directory, &away)?;
            index.resume_project_memory();
            assert!(hosted_delete_open(home)? && !directory.exists());
            std::fs::rename(&away, &directory)?;

            // Ohne die gehosteten UIAs bleibt es ebenfalls offen.
            Shared::plain(&both.shared.sessions, &both.shared.parent)
                .with_project_memory(home, Vec::new())
                .resume_project_memory();
            assert!(hosted_delete_open(home)? && path.is_file());

            index.resume_project_memory();
            assert!(!hosted_delete_open(home)? && !path.exists());
            let deleted = index.view(&of(second, &local.project_key))?;
            assert!(deleted.state == ProjectMemoryState::Deleted);
            assert!(both.shared.view(&local.project_key)?.state == ProjectMemoryState::Isolated);
            Ok(())
        }

        #[test]
        fn moving_a_project_does_not_touch_the_chats_of_an_assistant() -> TestResult {
            let both = Both::new()?;
            let (index, first) = (both.index(), &both.hosted.first);
            let local = both.shared.isolated("Garden")?;
            let project = local.project_id.as_ref().ok_or("project id missing")?;
            let thread = both.hosted.conversation(first, project)?.session;
            let transcripts = both.hosted.transcripts(first)?;
            let before = tree(&transcripts)?;
            let old = both.shared.parent.join("garden");
            let new = both.shared.parent.join("orchard");
            let chat = both.shared.session(&old, "sess-garden")?;
            std::fs::rename(&old, &new)?;

            let locked = both.shared.view(&project_key(&new))?;
            let params = wire::ProjectMemoryRelinkParams {
                project_key: locked.project_key.clone(),
                project_id: locked.project_id.clone().ok_or("project id missing")?,
                expected_revision: locked.revision,
                decision: ProjectFolderDecision::Moved,
                confirmation: None,
            };
            let moved = applied(index.relink(&params, true, &admit)?)?;
            assert!(moved.state == ProjectMemoryState::Isolated);
            assert_eq!(index.workdir(&chat)?, Some(new));
            assert_eq!(tree(&transcripts)?, before);
            assert!(
                !before
                    .iter()
                    .any(|path| { path.to_str().is_none_or(|path| path.ends_with(META_SUFFIX)) })
            );
            let again = both.hosted.conversation(first, project)?;
            assert_eq!(again.session, thread);
            Ok(())
        }

        #[test]
        fn a_lost_registry_with_only_a_hosted_part_is_not_empty() -> TestResult {
            let both = Both::new()?;
            let index = both.index();
            let local = both.shared.isolated("Garden")?;
            let project = local.project_id.as_ref().ok_or("project id missing")?;
            both.hosted.conversation(&both.hosted.first, project)?;
            let world = &both.shared.world;
            std::fs::remove_file(harw_home::project_registry_path(&world.home))?;
            std::fs::remove_dir_all(harw_home::project_parts_dir(&world.profile_dir()))?;
            assert!(matches!(
                ProjectRegistry::load(&world.home)?,
                RegistryState::Missing
            ));

            assert!(matches!(
                index.view(&target(&local.project_key)),
                Err(HostError::Storage(_))
            ));
            let request = request("r2", "Second", wire::ProjectMemoryChoice::Isolated);
            assert!(is_refused(
                &index.create(&request, true, &admit)?,
                ProjectCreateRefusal::Unavailable
            ));
            assert!(nothing_listed(both.shared.ledgers(), true));
            Ok(())
        }
    }

    #[test]
    fn folder_names_are_plain_and_never_empty() {
        assert_eq!(folder_slug("My  Garden!"), "my-garden");
        assert_eq!(folder_slug("--A--"), "a");
        assert!(folder_slug(&"x".repeat(80)).len() <= MAX_SLUG);
        let fallback = folder_slug("\u{5ead}");
        assert_eq!(fallback.len(), "project-".len() + 8);
        assert_ne!(fallback, folder_slug("\u{82b1}"));
    }
}
