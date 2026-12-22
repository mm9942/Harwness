//! Profil-Index für das Teilen (Plan §3.2 Schritt 3/4). Nur lesen.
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
//! Der Index schreibt nie.

// Wird erst von der Verdrahtung (S4a) benutzt.
#![allow(dead_code)]

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use harw_protocol::session_wire::{PageParams, ProjectSummary, ProjectsParams};
use harw_session_host::HostError;
use harw_session_host::index::{
    ProfileIndex, ProfilePage, ProfileRow, ProfileSessionSelection, ProjectPage, ResolvedProject,
    ThreadOrigin, decode_cursor, encode_cursor,
};
use harw_session_store::{TranscriptStore, meta};
use harw_types::SessionId;
use jiff::Timestamp;

const JSONL_SUFFIX: &str = ".jsonl";
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const NO_PROJECT_LABEL: &str = "Ohne Projekt";
const PARALLEL_COLD_SCAN_MIN_SESSIONS: usize = 1024;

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
}

impl FsProfileIndex {
    /// Kein I/O außer `canonicalize` der `share_roots` (nicht existierende Wurzeln werden mit
    /// `warn!` ohne Pfad verworfen).
    pub(crate) fn open(sessions_root: PathBuf, options: IndexOptions) -> Self {
        let mut share_roots = Vec::with_capacity(options.share_roots.len());
        for root in &options.share_roots {
            match std::fs::canonicalize(root) {
                Ok(canonical) => share_roots.push(canonical),
                Err(_) => tracing::warn!("share root does not exist; ignoring it"),
            }
        }
        // Waren Wurzeln konfiguriert, aber keine gültig, bleibt die Einschränkung bestehen
        // (nichts ist erlaubt) statt stillschweigend aufzuheben.
        let restrict_all = !options.share_roots.is_empty() && share_roots.is_empty();
        let options = IndexOptions {
            since: options.since,
            share_roots,
            new_project_root: options.new_project_root,
        };
        let index = Self {
            sessions_root,
            options,
            cache: Mutex::new(Cache::default()),
        };
        if restrict_all {
            return index.with_deny_all_roots();
        }
        index
    }

    // Ein leerer Pfad markiert eine gesperrte Wurzel in `within_share_roots`.
    fn with_deny_all_roots(mut self) -> Self {
        self.options.share_roots = vec![PathBuf::new()];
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
        {
            return None;
        }
        Some(ResolvedProject {
            project_key: harw_home::project::project_key(&canonical),
            label: slug.to_owned(),
            project_root: canonical,
        })
    }

    fn within_share_roots(&self, path: &Path) -> bool {
        self.options.share_roots.is_empty()
            || self
                .options
                .share_roots
                .iter()
                .any(|root| !root.as_os_str().is_empty() && path.starts_with(root))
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
        let entries = self.scan()?;
        struct Group {
            label: String,
            root: Option<PathBuf>,
            count: u32,
            last: Timestamp,
            newest_root_at: Option<Timestamp>,
        }
        let mut groups: BTreeMap<String, Group> = BTreeMap::new();
        for (_, entry) in &entries {
            let Some(row) = entry.row.as_ref().filter(|_| entry.visible) else {
                continue;
            };
            if row.archived || row.is_system() {
                continue;
            }
            let key = row.project_key.clone().unwrap_or_default();
            let group = groups.entry(key.clone()).or_insert_with(|| Group {
                label: if key.is_empty() {
                    NO_PROJECT_LABEL.to_owned()
                } else {
                    label_for(None, &key)
                },
                root: None,
                count: 0,
                last: row.updated_at,
                newest_root_at: None,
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
                    memory: None,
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

    fn page(&self, params: &PageParams) -> Result<ProfilePage, HostError> {
        let selection = ProfileSessionSelection::from_page(params)?;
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
        let limit = clamp_limit(params.limit);
        // Verify one extra visible row before issuing a continuation cursor.
        let mut rows = self.list_rows(selection, limit + 1, |row| {
            if row.archived && !params.include_archived {
                return false;
            }
            if let Some(wanted) = params.project_key.as_deref()
                && row.project_key.as_deref().unwrap_or_default() != wanted
            {
                return false;
            }
            if let Some((at, key)) = &cursor {
                let ms = row.updated_at.as_millisecond();
                let cur_ms = at.as_millisecond();
                if ms > cur_ms || (ms == cur_ms && row.session_id.as_str() >= key.as_str()) {
                    return false;
                }
            }
            needle.is_empty()
                || row.title.to_lowercase().contains(&needle)
                || row
                    .first_message
                    .as_deref()
                    .is_some_and(|text| text.to_lowercase().contains(&needle))
        })?;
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
            return Ok(self.create_new_project(project_key));
        };
        let Some(root) = entry.project_root.as_deref() else {
            return Ok(None);
        };
        let Ok(canonical) = std::fs::canonicalize(root) else {
            return Ok(None);
        };
        if !canonical.is_dir() || !self.within_share_roots(&canonical) {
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
        Ok(selected_root.map(|root| ResolvedProject {
            project_key: project_key.to_owned(),
            label: label_for(Some(&root), project_key),
            project_root: root,
        }))
    }

    fn workdir(&self, id: &SessionId) -> Result<Option<PathBuf>, HostError> {
        if !is_plain_component(id.as_str()) || !self.directory_available()? {
            return Ok(None);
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
        if !self.within_share_roots(&canonical) {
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
    match key.rsplit_once('-') {
        Some((prefix, hash))
            if hash.len() == 12
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && !prefix.is_empty() =>
        {
            prefix.to_owned()
        }
        _ => key.to_owned(),
    }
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

    use harw_session_store::SessionPurpose;
    use harw_session_store::record::{RecordKind, TranscriptRecord};
    use harw_session_store::store::TranscriptStore;
    use harw_types::ThreadRef;

    use super::*;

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
}
