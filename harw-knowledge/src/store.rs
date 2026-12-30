//! Filesystem layout, atomic write, and frontmatter parsing (§1.1 `store`).
//!
//! Spec: `docs/design/knowledge-surfaces.md` §1.2 (on-disk layout). This module
//! owns the three functions every surface persists through: `write_atomic`
//! (crash-safe temp-write + rename), `read_artifact` (fence split + YAML
//! parse), and path derivation for each surface. Pure logic is implemented
//! fully with `std::fs`; nothing here needs an external crate. Workspace-root
//! resolution via `etcetera` is deferred to the caller (the root is supplied).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::artifact::{
    ArtifactId, ArtifactKind, Frontmatter, KnowledgeArtifact, KnowledgeOrigin, OriginFilter,
    RecallQuery,
};
use crate::dream::DreamReport;
use crate::error::{KnowledgeError, KnowledgeResult};
use crate::index::KnowledgeIndex;
use crate::memory::recall::RecallResult;
use crate::visibility::AgentId;

/// Markdown frontmatter fence marker.
const FENCE: &str = "---";

/// Process-local sequence used to make sibling staging paths collision-resistant.
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Number of unique staging paths reserved for one atomic write attempt.
const TEMP_FILE_ATTEMPTS: u64 = 32;

/// Root-anchored knowledge store; mirrors `harw-session-store`'s rooting (§1.2).
#[derive(Debug, Clone)]
pub struct KnowledgeStore {
    /// `<workspace_root>/knowledge` directory.
    root: PathBuf,
    /// Origin stamped on everything written through this handle.
    write_origin: KnowledgeOrigin,
}

impl KnowledgeStore {
    /// Create a store rooted at `knowledge_root` (not created eagerly).
    #[must_use]
    pub fn new(knowledge_root: &Path) -> Self {
        Self {
            root: knowledge_root.to_path_buf(),
            write_origin: KnowledgeOrigin::Unknown,
        }
    }

    /// Bind the origin that is stamped on everything written through this
    /// handle. An unbound store writes no label.
    ///
    /// Only trusted runtime code may call this, never with a value taken from
    /// user, model or repository input. Bind an origin only when everything
    /// written through the handle has that single origin; a dream over several
    /// projects, for example, stays unbound.
    #[must_use]
    pub fn with_write_origin(mut self, origin: KnowledgeOrigin) -> Self {
        self.write_origin = origin;
        self
    }

    /// The origin bound by [`Self::with_write_origin`].
    #[must_use]
    pub fn write_origin(&self) -> &KnowledgeOrigin {
        &self.write_origin
    }

    /// Borrow the store's root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path to the single core-memory file (`core/MEMORY.md`).
    #[must_use]
    pub fn core_memory_path(&self) -> PathBuf {
        self.root.join("core").join("MEMORY.md")
    }

    /// Path to a topic-memory file (`topics/<slug>.md`).
    #[must_use]
    pub fn topic_path(&self, slug: &str) -> PathBuf {
        self.root.join("topics").join(format!("{slug}.md"))
    }

    /// Path to a palace node file (`palace/<node-id>.md`).
    #[must_use]
    pub fn palace_path(&self, node_id: &ArtifactId) -> PathBuf {
        self.root.join("palace").join(format!("{node_id}.md"))
    }

    /// Path to a diary day file (`diary/<agent-id>/<YYYY-MM-DD>.md`).
    #[must_use]
    pub fn diary_path(&self, agent_id: &AgentId, date: &str) -> PathBuf {
        self.root
            .join("diary")
            .join(agent_id.as_str())
            .join(format!("{date}.md"))
    }

    /// Strukturierte Seitendatei eines Diary-Tages
    /// (`diary/<agent-id>/<YYYY-MM-DD>.jsonl`): eine JSON-Zeile je Eintrag
    /// ([`crate::diary::DiaryRecord`]), geschrieben neben der Markdown-Datei.
    #[must_use]
    pub fn diary_log_path(&self, agent_id: &AgentId, date: &str) -> PathBuf {
        self.root
            .join("diary")
            .join(agent_id.as_str())
            .join(format!("{date}.jsonl"))
    }

    /// Strukturierte Seitendatei eines Monats-Rollups
    /// (`diary/<agent-id>/rollup/<YYYY-MM>.jsonl`).
    #[must_use]
    pub fn diary_rollup_log_path(&self, agent_id: &AgentId, year_month: &str) -> PathBuf {
        self.root
            .join("diary")
            .join(agent_id.as_str())
            .join("rollup")
            .join(format!("{year_month}.jsonl"))
    }

    /// Pfad zu einer monatlichen Diary-Rollup-Datei
    /// (`diary/<agent-id>/rollup/<YYYY-MM>.md`, §3.3), in die `diary::gc`
    /// Tages-Dateien komprimiert, die älter als `retention_days` sind.
    #[must_use]
    pub fn diary_rollup_path(&self, agent_id: &AgentId, year_month: &str) -> PathBuf {
        self.root
            .join("diary")
            .join(agent_id.as_str())
            .join("rollup")
            .join(format!("{year_month}.md"))
    }

    /// Path to a dream output file (`dreams/<YYYY-MM-DD>/<job-id>.md`).
    #[must_use]
    pub fn dream_path(&self, date: &str, job_id: &str) -> PathBuf {
        self.root
            .join("dreams")
            .join(date)
            .join(format!("{job_id}.md"))
    }

    /// Strukturierte Seitendatei eines Traumberichts
    /// (`dreams/<YYYY-MM-DD>/<job-id>.json`, [`crate::dream::DreamReportData`]).
    #[must_use]
    pub fn dream_data_path(&self, date: &str, job_id: &str) -> PathBuf {
        self.root
            .join("dreams")
            .join(date)
            .join(format!("{job_id}.json"))
    }

    /// Directory for a workbench scope (`workbench/<scope-id>/`).
    #[must_use]
    pub fn workbench_dir(&self, scope_id: &str) -> PathBuf {
        self.root.join("workbench").join(scope_id)
    }

    /// Directory for a kanban board (`kanban/boards/<board-id>/`).
    #[must_use]
    pub fn kanban_board_dir(&self, board_id: &str) -> PathBuf {
        self.root.join("kanban").join("boards").join(board_id)
    }

    /// Path to a kanban card file (`kanban/boards/<board-id>/cards/<card-id>.md`).
    #[must_use]
    pub fn kanban_card_path(&self, board_id: &str, card_id: &str) -> PathBuf {
        self.kanban_board_dir(board_id)
            .join("cards")
            .join(format!("{card_id}.md"))
    }

    /// Path to the rebuildable index cache (`.index/knowledge.idx`).
    #[must_use]
    pub fn index_cache_path(&self) -> PathBuf {
        self.root.join(".index").join("knowledge.idx")
    }

    /// Path to a context-proposal file (`context-proposals/<slug>.md`, AW5-09).
    ///
    /// Mirrors [`Self::palace_path`]'s convention exactly: `slug` is the
    /// **bare** local name, not the full, surface-prefixed
    /// [`crate::context_proposal::ContextProposal::id`] (which carries the
    /// `context-proposal/` prefix once indexed — see
    /// [`crate::index::KnowledgeIndex::rebuild`]). For example,
    /// `store.context_proposal_path(&ArtifactId::new("promote-history-tail"))`
    /// yields `<root>/context-proposals/promote-history-tail.md`, while the
    /// artifact stored there carries
    /// `id == ArtifactId::new("context-proposal/promote-history-tail")`.
    #[must_use]
    pub fn context_proposal_path(&self, slug: &ArtifactId) -> PathBuf {
        self.root
            .join("context-proposals")
            .join(format!("{slug}.md"))
    }

    /// Read a stored markdown artifact: split its frontmatter fence and parse.
    ///
    /// The origin metadata lines of a diary file are left out of the body, so
    /// they reach neither output nor ranking.
    ///
    /// # Errors
    /// [`KnowledgeError::Io`] on read failure, [`KnowledgeError::MalformedFrontmatter`]
    /// on a missing/broken fence, [`KnowledgeError::Frontmatter`] on YAML errors.
    pub fn read_artifact(
        &self,
        path: &Path,
        id: ArtifactId,
        kind: ArtifactKind,
    ) -> KnowledgeResult<KnowledgeArtifact> {
        let mut artifact = self.read_artifact_raw(path, id, kind)?;
        if kind == ArtifactKind::DiaryEntry {
            artifact.body = crate::diary::without_origin_lines(artifact.body);
        }
        Ok(artifact)
    }

    /// [`Self::read_artifact`] with the body exactly as stored, including the
    /// origin metadata lines of a diary file.
    pub(crate) fn read_artifact_raw(
        &self,
        path: &Path,
        id: ArtifactId,
        kind: ArtifactKind,
    ) -> KnowledgeResult<KnowledgeArtifact> {
        let content = std::fs::read_to_string(path)?;
        let (frontmatter, body) = parse_frontmatter(&content)?;
        Ok(KnowledgeArtifact::new(id, kind, frontmatter, body))
    }

    /// Read an artifact only if `filter` allows its origin; of a diary file,
    /// only the allowed entries.
    ///
    /// # Returns
    /// `None` both for a missing file and for a hidden origin, so the two
    /// cannot be told apart. A file whose frontmatter cannot be parsed has no
    /// verifiable origin and counts as hidden unless `filter.unknown` is set.
    ///
    /// # Errors
    /// Like [`Self::read_artifact`], apart from the cases above.
    pub fn read_artifact_from_origins(
        &self,
        path: &Path,
        id: ArtifactId,
        kind: ArtifactKind,
        filter: &OriginFilter,
    ) -> KnowledgeResult<Option<KnowledgeArtifact>> {
        let read = if filter.is_unrestricted() {
            self.read_artifact(path, id, kind).map(Some)
        } else {
            self.read_artifact_raw(path, id, kind).map(|artifact| {
                if kind == ArtifactKind::DiaryEntry {
                    crate::diary::retain_origins(artifact, filter)
                } else {
                    filter
                        .allows(&artifact.frontmatter.origin())
                        .then_some(artifact)
                }
            })
        };
        hide_unverifiable_origin(read, filter)
    }

    /// An index that holds only what `filter` allows.
    ///
    /// Hidden artifacts are absent, so ranking, counts, backlinks and lookups
    /// on the result are filtered as well. Use it with
    /// [`crate::memory::recall::search_with`] for listings or another ranker;
    /// with only `unknown` allowed, its length is the number of artifacts
    /// without a reliable label.
    ///
    /// The structured `.json` side files of dream reports carry no label and
    /// are not covered. An older binary that edits a labelled non-diary
    /// artifact keeps its label.
    ///
    /// # Errors
    /// Like [`KnowledgeIndex::cached`].
    pub fn index_for_origins(&self, filter: &OriginFilter) -> KnowledgeResult<Arc<KnowledgeIndex>> {
        let cached = KnowledgeIndex::cached(self)?;
        if filter.is_unrestricted() {
            return Ok(cached);
        }
        // Sorted, so the backlink order does not depend on hash iteration.
        let mut artifacts: Vec<&KnowledgeArtifact> = cached.iter().collect();
        artifacts.sort_by(|a, b| a.id.cmp(&b.id));
        let mut index = KnowledgeIndex::new();
        for artifact in artifacts {
            if artifact.kind == ArtifactKind::DiaryEntry {
                // The cached body no longer has the entry labels; the id of a
                // diary file is its path below the root.
                let path = self.root.join(format!("{}.md", artifact.id));
                if let Ok(Some(visible)) = self.read_artifact_from_origins(
                    &path,
                    artifact.id.clone(),
                    artifact.kind,
                    filter,
                ) {
                    index.insert(visible);
                }
            } else if filter.allows(&artifact.frontmatter.origin()) {
                index.insert(artifact.clone());
            }
        }
        Ok(Arc::new(index))
    }

    /// [`crate::memory::recall::search`] over [`Self::index_for_origins`]: the
    /// filter applies before ranking and counting.
    ///
    /// # Errors
    /// Like [`Self::index_for_origins`] and [`crate::memory::recall::search`].
    pub fn search_from_origins(
        &self,
        query: &RecallQuery,
        filter: &OriginFilter,
    ) -> KnowledgeResult<RecallResult> {
        let index = self.index_for_origins(filter)?;
        crate::memory::recall::search(&index, query)
    }

    /// Render and atomically write an artifact to `path`.
    ///
    /// An origin label in `artifact` is ignored; the file gets the origin bound
    /// by [`Self::with_write_origin`], or none when an existing file had
    /// another or no label.
    ///
    /// # Errors
    /// [`KnowledgeError::Frontmatter`] on YAML encode failure, [`KnowledgeError::Io`]
    /// on write/rename failure.
    pub fn write_artifact(&self, path: &Path, artifact: &KnowledgeArtifact) -> KnowledgeResult<()> {
        let mut frontmatter = artifact.frontmatter.clone();
        frontmatter.set_origin(&self.origin_for_write(path, artifact.kind));
        let rendered = render_frontmatter(&frontmatter, &artifact.body)?;
        // Diary and Workbench surfaces can carry explicitly granted or
        // self-only material even inside a shared knowledge store. New
        // canonical files must not inherit permissive creation bits.
        let private=matches!(artifact.kind,ArtifactKind::DiaryEntry
            |ArtifactKind::WorkbenchNote|ArtifactKind::WorkbenchHypothesis);
        write_atomic_with_mode(path, &rendered, private)
    }

    /// The label a write to `path` may carry.
    ///
    /// A rewrite may mix old and new content, so the bound origin holds only
    /// for a new file or one that already has the same label. Everything else,
    /// including an unreadable file, is unknown.
    fn origin_for_write(&self, path: &Path, kind: ArtifactKind) -> KnowledgeOrigin {
        // Diary files are labelled per entry: older binaries keep `extra` while
        // appending unlabelled entries, which a file label would then cover.
        if kind == ArtifactKind::DiaryEntry || self.write_origin.is_unknown() {
            return KnowledgeOrigin::Unknown;
        }
        let same_origin = match std::fs::read_to_string(path) {
            Ok(content) => parse_frontmatter(&content)
                .is_ok_and(|(existing, _)| existing.origin() == self.write_origin),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if same_origin {
            self.write_origin.clone()
        } else {
            KnowledgeOrigin::Unknown
        }
    }

    /// Schreibt einen [`DreamReport`] mit gültigem YAML-Frontmatter nach
    /// `dreams/<YYYY-MM-DD>/<work-id>.md` (Datum = UTC-Tag von `created_at`)
    /// und daneben die strukturierte Seitendatei `<work-id>.json`
    /// ([`DreamReport::to_data`], [`crate::dream::write_report_data`]).
    ///
    /// Nutzt denselben Frontmatter-Writer wie [`Self::write_artifact`], sodass
    /// [`crate::index::KnowledgeIndex::rebuild`] den Bericht als
    /// `ArtifactKind::DreamReport` mit Id [`DreamReport::artifact_id`] einliest.
    ///
    /// # Returns
    /// Den Pfad der geschriebenen Datei.
    ///
    /// # Errors
    /// [`KnowledgeError::Io`] (`InvalidInput`), wenn die `work_id` keine
    /// sichere einzelne Pfadkomponente ist (leer, `.`/`..`, Pfadtrenner,
    /// Steuerzeichen); sonst [`KnowledgeError::Frontmatter`]/[`KnowledgeError::Io`]
    /// beim Rendern bzw. Schreiben.
    pub fn write_dream_report(&self, report: &DreamReport) -> KnowledgeResult<PathBuf> {
        self.write_dream_with_data(report, &report.to_data())
    }

    /// Compare the complete on-disk projection, including the bound origin.
    ///
    /// # Errors
    /// Refuses missing, unreadable or inconsistent Markdown.
    pub fn check_dream_markdown(&self, report: &DreamReport) -> KnowledgeResult<()> {
        let id = report.work_id.as_str();
        ensure_path_component(id)?;
        let path = self.dream_path(&report.report_date(), id);
        let mut meta = report.frontmatter();
        meta.set_origin(self.write_origin());
        if std::fs::read_to_string(path)? != render_frontmatter(&meta, &report.render_body())? {
            return Err(KnowledgeError::Io(std::io::Error::other("dream projection changed")));
        }
        Ok(())
    }

    /// Idempotent projection of an already committed report. The sidecar
    /// precedes the index-visible file. Recovery never resets a human decision.
    ///
    /// # Errors
    /// Refuses conflicts, including a different origin or an altered proposal.
    pub fn project_committed_dream(
        &self,
        report: &DreamReport,
        data: &crate::dream::DreamReportData,
    ) -> KnowledgeResult<()> {
        let id = report.work_id.as_str();
        ensure_path_component(id)?;
        let date = report.report_date();
        crate::dream::validate_report_binding(data, &date, id)?;
        let path = self.dream_path(&date, id);
        let _lock = crate::lock::KnowledgeLock::for_target(&self.dream_data_path(&date, id))?;
        if data.created_at != report.created_at || data.summary != report.summary
            || data.original() != *data
        {
            return Err(KnowledgeError::Io(std::io::Error::other("invalid dream projection")));
        }
        let visible = path.try_exists()?;
        if visible {
            self.check_dream_markdown(report)?;
        }
        match crate::dream::read_report_data(self, &date, id)? {
            Some(stored) if stored.original() == *data => {}
            None if !visible => {
                crate::dream::write_report_data(self, &date, id, data)?;
            }
            _ => return Err(KnowledgeError::Io(std::io::Error::other("dream sidecar conflict"))),
        }
        if !visible {
            self.write_artifact(&path, &report.to_artifact())?;
        }
        self.check_dream_markdown(report)
    }

    /// Publish only the final typed suggestions. A temporary inferred sidecar
    /// would let a concurrent reviewer decide against different content.
    ///
    /// # Errors
    /// Propagates identity, serialization and filesystem errors.
    pub fn write_dream_with_data(
        &self,
        report: &DreamReport,
        data: &crate::dream::DreamReportData,
    ) -> KnowledgeResult<PathBuf> {
        let job_id = report.work_id.as_str();
        ensure_path_component(job_id)?;
        crate::dream::validate_report_binding(data, &report.report_date(), job_id)?;
        if data.created_at != report.created_at || data.summary != report.summary {
            return Err(KnowledgeError::Io(std::io::Error::other("dream report mismatch")));
        }
        let date = report.report_date();
        let path = self.dream_path(&date, job_id);
        let _lock = crate::lock::KnowledgeLock::for_target(&self.dream_data_path(&date, job_id))?;
        self.write_artifact(&path, &report.to_artifact())?;
        crate::dream::write_report_data(self, &date, job_id, data)?;
        Ok(path)
    }
}

/// Error rules of every origin-filtered read: a missing file is `None`, and so
/// is one whose frontmatter cannot be parsed unless unknown origins are allowed.
pub(crate) fn hide_unverifiable_origin<T>(
    read: KnowledgeResult<Option<T>>,
    filter: &OriginFilter,
) -> KnowledgeResult<Option<T>> {
    match read {
        Err(KnowledgeError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(KnowledgeError::MalformedFrontmatter { .. } | KnowledgeError::Frontmatter(_))
            if !filter.unknown =>
        {
            Ok(None)
        }
        other => other,
    }
}

/// Lehnt Werte ab, die als einzelne Pfadkomponente unter dem Store-Root
/// entkommen oder unlesbare Dateinamen erzeugen könnten.
pub(crate) fn ensure_path_component(component: &str) -> KnowledgeResult<()> {
    let unsafe_component = component.is_empty()
        || component == "."
        || component == ".."
        || component
            .chars()
            .any(|c| c == '/' || c == '\\' || c == ':' || c.is_control());
    if unsafe_component {
        return Err(KnowledgeError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsafe knowledge path component: {component:?}"),
        )));
    }
    Ok(())
}

/// Atomically write `contents` to `path` via a sibling temp file + rename.
///
/// The rename is atomic on the same filesystem; the temp file is synced before
/// rename so a crash never leaves a partially-written live file. The directory
/// is synced last so the rename itself survives a crash.
///
/// # Errors
/// [`KnowledgeError::Io`] on any create/write/sync/rename failure. If only the
/// final directory sync fails, the new contents are already visible but their
/// durability is unknown.
pub fn write_atomic(path: &Path, contents: &str) -> KnowledgeResult<()> {
    write_atomic_with_mode(path, contents, false)
}

fn write_atomic_with_mode(path: &Path, contents: &str, private: bool) -> KnowledgeResult<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Reserve a block so concurrent writers never select the same initial
    // staging path. `create_new` below remains the authority: it refuses a
    // pre-existing regular file, hard link, or symlink rather than following it.
    let first_sequence = TEMP_FILE_SEQUENCE.fetch_add(TEMP_FILE_ATTEMPTS, Ordering::Relaxed);
    let (tmp, file) = create_temp_sibling(path, first_sequence, private)?;
    let write_result = {
        let mut file = file;
        (|| -> std::io::Result<()> {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)?;
            Ok(())
        })()
    };

    if let Err(error) = write_result {
        // This path was created exclusively by us. Do not remove a path when
        // creation itself failed, since that could delete a caller's artifact.
        let _ = std::fs::remove_file(&tmp);
        return Err(KnowledgeError::Io(error));
    }

    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    sync_directory(directory)?;
    Ok(())
}

/// Persists the directory entry of a completed rename. A file system that
/// cannot sync directories (`EINVAL`) is not an error.
#[cfg(unix)]
fn sync_directory(directory: &Path) -> std::io::Result<()> {
    match std::fs::File::open(directory)?.sync_all() {
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Create a new hidden sibling staging file without following existing entries.
fn create_temp_sibling(
    path: &Path,
    first_sequence: u64,
    private: bool,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::fs::OpenOptions;

    for offset in 0..TEMP_FILE_ATTEMPTS {
        let tmp = tmp_sibling(path, first_sequence.wrapping_add(offset));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match options.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique knowledge staging file",
    ))
}

/// Derive a hidden sibling temp path used for an atomic-write staging attempt.
fn tmp_sibling(path: &Path, sequence: u64) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".to_owned());
    let tmp_name = format!(".{name}.knowledge-tmp-{}-{sequence}", std::process::id());
    match path.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

/// Split a `---`-fenced markdown document into `(frontmatter_yaml, body)`.
///
/// # Errors
/// [`KnowledgeError::MalformedFrontmatter`] when the leading fence or the
/// closing fence is absent.
pub fn split_frontmatter(content: &str) -> KnowledgeResult<(&str, &str)> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let after_open = stripped
        .strip_prefix("---\n")
        .or_else(|| stripped.strip_prefix("---\r\n"))
        .ok_or_else(|| KnowledgeError::MalformedFrontmatter {
            detail: "missing opening '---' frontmatter fence".to_owned(),
        })?;

    // Find a line that is exactly the fence, terminating the frontmatter block.
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == FENCE {
            let yaml = &after_open[..offset];
            let body = &after_open[offset + line.len()..];
            return Ok((yaml, body));
        }
        offset += line.len();
    }
    Err(KnowledgeError::MalformedFrontmatter {
        detail: "missing closing '---' frontmatter fence".to_owned(),
    })
}

/// Parse a fenced markdown document into typed [`Frontmatter`] plus its body.
///
/// # Errors
/// [`KnowledgeError::MalformedFrontmatter`] on a bad fence,
/// [`KnowledgeError::Frontmatter`] on a YAML decode error.
pub fn parse_frontmatter(content: &str) -> KnowledgeResult<(Frontmatter, String)> {
    let (yaml, body) = split_frontmatter(content)?;
    let frontmatter: Frontmatter = serde_norway::from_str(yaml)?;
    Ok((frontmatter, body.to_owned()))
}

/// Render typed [`Frontmatter`] and a body back into a `---`-fenced document.
///
/// # Errors
/// [`KnowledgeError::Frontmatter`] on a YAML encode error.
pub fn render_frontmatter(frontmatter: &Frontmatter, body: &str) -> KnowledgeResult<String> {
    let yaml = serde_norway::to_string(frontmatter)?;
    let mut out = String::with_capacity(yaml.len() + body.len() + 8);
    out.push_str(FENCE);
    out.push('\n');
    out.push_str(&yaml);
    if !yaml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(FENCE);
    out.push('\n');
    out.push_str(body);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{ORIGIN_LABEL_KEY, OriginProjectId, OriginProjects};
    use crate::test_support::{TestError, TestResult};
    use crate::visibility::VisibilityScope;

    fn temporary_root(label: &str) -> TestResult<PathBuf> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(crate::test_support::ctx("system clock is after epoch"))?
            .as_nanos();
        let root = std::env::temp_dir().join(format!("{label}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root)
            .map_err(crate::test_support::ctx("create temporary root"))?;
        Ok(root)
    }

    #[test]
    fn write_atomic_replaces_an_existing_regular_file() -> TestResult {
        let root = temporary_root("harw-knowledge-atomic-replace")?;
        let path = root.join("artifact.md");
        std::fs::write(&path, "old contents")
            .map_err(crate::test_support::ctx("write original artifact"))?;

        write_atomic(&path, "new contents")
            .map_err(crate::test_support::ctx("replace regular artifact"))?;

        assert_eq!(
            std::fs::read_to_string(&path)
                .map_err(crate::test_support::ctx("read replaced artifact"))?,
            "new contents"
        );
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sync_directory_reports_a_missing_directory() -> TestResult {
        let root = temporary_root("harw-knowledge-sync-directory")?;
        sync_directory(&root).map_err(crate::test_support::ctx("sync existing directory"))?;
        assert!(sync_directory(&root.join("missing")).is_err());
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn temp_creation_skips_preexisting_files_and_symlinks_without_writing_through_them()
    -> TestResult {
        let root = temporary_root("harw-knowledge-atomic-symlink")?;
        let path = root.join("artifact.md");
        let redirected = root.join("redirected.md");
        let first_sequence = 41;
        let existing_temp = tmp_sibling(&path, first_sequence);
        let linked_temp = tmp_sibling(&path, first_sequence + 1);
        std::fs::write(&existing_temp, "must remain unchanged")
            .map_err(crate::test_support::ctx("write pre-existing staging file"))?;
        std::fs::write(&redirected, "must remain unchanged")
            .map_err(crate::test_support::ctx("write redirected artifact"))?;
        std::os::unix::fs::symlink(&redirected, &linked_temp)
            .map_err(crate::test_support::ctx("create staging symlink"))?;

        let (created_temp, file) = create_temp_sibling(&path, first_sequence, false).map_err(
            crate::test_support::ctx("allocate staging file after symlink collision"),
        )?;
        drop(file);

        assert_ne!(created_temp, existing_temp);
        assert_ne!(created_temp, linked_temp);
        assert_eq!(
            std::fs::read_to_string(&existing_temp)
                .map_err(crate::test_support::ctx("read pre-existing staging file"))?,
            "must remain unchanged"
        );
        assert_eq!(
            std::fs::read_to_string(&redirected)
                .map_err(crate::test_support::ctx("read redirected artifact"))?,
            "must remain unchanged"
        );
        assert!(
            std::fs::symlink_metadata(&linked_temp)
                .map_err(crate::test_support::ctx("inspect staging symlink"))?
                .file_type()
                .is_symlink()
        );

        std::fs::remove_file(created_temp)
            .map_err(crate::test_support::ctx("remove owned staging file"))?;
        std::fs::remove_file(existing_temp)
            .map_err(crate::test_support::ctx("remove pre-existing staging file"))?;
        std::fs::remove_file(linked_temp)
            .map_err(crate::test_support::ctx("remove staging symlink"))?;
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_removes_its_staging_file_when_rename_fails() -> TestResult {
        let root = temporary_root("harw-knowledge-atomic-cleanup")?;
        let destination_directory = root.join("artifact.md");
        std::fs::create_dir(&destination_directory)
            .map_err(crate::test_support::ctx("create destination directory"))?;

        assert!(write_atomic(&destination_directory, "new contents").is_err());

        let temporary_entries = std::fs::read_dir(&root)
            .map_err(crate::test_support::ctx("read temporary root"))?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".knowledge-tmp-")
            })
            .count();
        assert_eq!(temporary_entries, 0);

        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    fn project(digit: &str) -> TestResult<KnowledgeOrigin> {
        OriginProjectId::parse(&digit.repeat(32))
            .map(KnowledgeOrigin::Project)
            .ok_or(TestError::Missing("project id"))
    }

    fn only_project(digit: &str) -> TestResult<OriginFilter> {
        let id =
            OriginProjectId::parse(&digit.repeat(32)).ok_or(TestError::Missing("project id"))?;
        Ok(OriginFilter {
            projects: OriginProjects::Only([id].into()),
            ..OriginFilter::default()
        })
    }

    fn only_unknown() -> OriginFilter {
        OriginFilter {
            unknown: true,
            ..OriginFilter::default()
        }
    }

    fn topic(slug: &str, body: &str, links: &[&str]) -> KnowledgeArtifact {
        let mut frontmatter = Frontmatter::new(
            AgentId::new("agent"),
            VisibilityScope::OperatorOnly,
            jiff::Timestamp::UNIX_EPOCH,
        );
        frontmatter.links = links.iter().map(|link| ArtifactId::new(*link)).collect();
        KnowledgeArtifact::new(
            ArtifactId::new(format!("topic/{slug}")),
            ArtifactKind::TopicMemory,
            frontmatter,
            body,
        )
    }

    fn stored_origin(store: &KnowledgeStore, slug: &str) -> TestResult<KnowledgeOrigin> {
        let artifact = store.read_artifact(
            &store.topic_path(slug),
            ArtifactId::new(format!("topic/{slug}")),
            ArtifactKind::TopicMemory,
        )?;
        Ok(artifact.frontmatter.origin())
    }

    #[test]
    fn unbound_write_drops_a_supplied_label_and_changes_nothing_else() -> TestResult {
        let root = temporary_root("harw-knowledge-origin-unbound")?;
        let store = KnowledgeStore::new(&root);
        let mut artifact = topic("t", "body", &[]);
        artifact
            .frontmatter
            .extra
            .insert("origin".to_owned(), serde_json::json!({"kind": "fact"}));
        let expected = render_frontmatter(&artifact.frontmatter, &artifact.body)?;

        artifact.frontmatter.extra.insert(
            ORIGIN_LABEL_KEY.to_owned(),
            serde_json::json!("project:none"),
        );
        store.write_artifact(&store.topic_path("t"), &artifact)?;

        assert_eq!(std::fs::read_to_string(store.topic_path("t"))?, expected);
        assert!(stored_origin(&store, "t")?.is_unknown());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn bound_write_labels_new_files_and_keeps_the_same_origin() -> TestResult {
        let root = temporary_root("harw-knowledge-origin-bound")?;
        let store = KnowledgeStore::new(&root).with_write_origin(project("a")?);
        let mut artifact = topic("t", "body", &[]);
        artifact.frontmatter.extra.insert(
            ORIGIN_LABEL_KEY.to_owned(),
            serde_json::json!("project:none"),
        );
        artifact
            .frontmatter
            .extra
            .insert("origin".to_owned(), serde_json::json!({"kind": "fact"}));

        store.write_artifact(&store.topic_path("t"), &artifact)?;
        assert_eq!(stored_origin(&store, "t")?, project("a")?);
        // The passed artifact is not modified.
        assert_eq!(artifact.frontmatter.origin(), KnowledgeOrigin::General);

        store.write_artifact(&store.topic_path("t"), &artifact)?;
        let stored = store.read_artifact(
            &store.topic_path("t"),
            artifact.id.clone(),
            ArtifactKind::TopicMemory,
        )?;
        assert_eq!(stored.frontmatter.origin(), project("a")?);
        assert_eq!(
            stored.frontmatter.extra.get("origin"),
            artifact.frontmatter.extra.get("origin")
        );
        assert!(!format!("{store:?}").contains(&"a".repeat(32)));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rewriting_a_file_of_another_or_unknown_origin_leaves_no_label() -> TestResult {
        let root = temporary_root("harw-knowledge-origin-mixed")?;
        let unbound = KnowledgeStore::new(&root);
        let general = unbound.clone().with_write_origin(KnowledgeOrigin::General);
        let in_project = unbound.clone().with_write_origin(project("a")?);

        unbound.write_artifact(&unbound.topic_path("old"), &topic("old", "x", &[]))?;
        in_project.write_artifact(&unbound.topic_path("a"), &topic("a", "x", &[]))?;
        std::fs::write(unbound.topic_path("broken"), "no frontmatter")?;
        for slug in ["old", "a", "broken"] {
            general.write_artifact(&general.topic_path(slug), &topic(slug, "y", &[]))?;
            assert!(stored_origin(&unbound, slug)?.is_unknown(), "{slug}");
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn filtered_read_cannot_tell_hidden_from_missing() -> TestResult {
        let root = temporary_root("harw-knowledge-origin-read")?;
        let store = KnowledgeStore::new(&root).with_write_origin(project("a")?);
        store.write_artifact(&store.topic_path("mine"), &topic("mine", "x", &[]))?;
        std::fs::write(store.topic_path("broken"), "no frontmatter")?;
        let read = |slug: &str, filter: &OriginFilter| {
            store.read_artifact_from_origins(
                &store.topic_path(slug),
                ArtifactId::new(format!("topic/{slug}")),
                ArtifactKind::TopicMemory,
                filter,
            )
        };

        assert!(read("mine", &only_project("a")?)?.is_some());
        assert!(read("mine", &OriginFilter::any())?.is_some());
        assert!(read("mine", &only_project("b")?)?.is_none());
        assert!(read("mine", &only_unknown())?.is_none());
        for filter in [only_project("a")?, only_unknown(), OriginFilter::any()] {
            assert!(read("missing", &filter)?.is_none());
        }
        assert!(read("broken", &only_project("a")?)?.is_none());
        assert!(read("broken", &only_unknown()).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn filtered_search_ranks_and_counts_only_allowed_artifacts() -> TestResult {
        let root = temporary_root("harw-knowledge-origin-search")?;
        let unbound = KnowledgeStore::new(&root);
        let mine = unbound.clone().with_write_origin(project("a")?);
        let other = unbound.clone().with_write_origin(project("b")?);
        mine.write_artifact(&mine.topic_path("mine"), &topic("mine", "deploy", &[]))?;
        other.write_artifact(&other.topic_path("other"), &topic("other", "deploy", &[]))?;
        // Reachable only through its link to a visible hit.
        other.write_artifact(
            &other.topic_path("linking"),
            &topic("linking", "elsewhere", &["topic/mine"]),
        )?;
        unbound.write_artifact(&unbound.topic_path("old"), &topic("old", "deploy", &[]))?;

        let mut query = RecallQuery::new("deploy", VisibilityScope::OperatorOnly);
        query.max_artifacts = 1;
        let result = unbound.search_from_origins(&query, &only_project("a")?)?;
        assert!(!result.truncated);
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].artifact.id.as_str(), "topic/mine");

        query.max_artifacts = 10;
        let result = unbound.search_from_origins(&query, &only_project("a")?)?;
        assert_eq!(result.hits.len(), 1);
        let result = unbound.search_from_origins(&query, &OriginFilter::any())?;
        assert_eq!(result.hits.len(), 4);
        let result = unbound.search_from_origins(&query, &OriginFilter::default())?;
        assert!(result.hits.is_empty());

        // The unlabelled file parses as before and is unknown, not general.
        assert_eq!(unbound.index_for_origins(&only_unknown())?.len(), 1);
        let general = OriginFilter {
            general: true,
            ..OriginFilter::default()
        };
        assert!(unbound.index_for_origins(&general)?.is_empty());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
