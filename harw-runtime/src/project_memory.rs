//! The one resolved project memory context of a runtime, and what it opens.
//!
//! Spec: `docs/planning/pr180-persistent-uia/24-project-memory.md`, K3 to K5
//! and K10. The rules themselves live in [`harw_home::ProjectMemoryContext`];
//! this module connects them with the stores of `harw-memory`,
//! `harw-knowledge` and `harw-session-store`.
//!
//! # Order of use
//! 1. [`open_home_context`] once per request, with the binding of the session
//!    ([`session_binding`]). [`resolve_home_context`] is the same without any
//!    write.
//! 2. [`bind_new_session`] before anything is stored for a new session.
//! 3. The stores: [`knowledge_store`], [`job_store_root`], [`open_tier_store`]
//!    and [`crate::memory_wiring::open_session_fact_stores`].
//! 4. [`recheck`] before every write.
//!
//! Keep the context that was resolved at the start. Do not build a new request
//! with a binding read after the first record.
//!
//! # Rules
//! - **One write root.** An isolated project writes to its part only. There is
//!   no fallback to the project folder, the profile or the profile's ledger.
//! - **`part.v1` first.** A part directory with content but without `part.v1`
//!   counts as damaged for good. Every function here that creates something in a
//!   part runs [`prepare_project_home`] before.
//! - **No write root, no project memory.** With a damaged registry a turn may
//!   still run, but nothing is opened and all writers stay silent. The
//!   `project_home` of the context names today's folder even then and proves
//!   nothing.
//! - **Unknown is never general.** A label that cannot be established is left
//!   out.
//! - Errors and log lines name neither parts nor project ids nor part paths.
//!
//! # Released parts of other projects
//! `reads().sources` are delivered on demand only, by the memory tools of the
//! main chat. Automatic facts never contain them. [`ReleasedReads`] notes in the
//! transcript positions of the chat what may contain them, before the first
//! delivery; from then on the chat learns into the reader area of the source, or
//! nowhere. When the release ends, the running chat gets no further model answer
//! (`ReleasedModelGate`), and its history is rebuilt without that part when it is
//! opened again (`ReleasedHistoryStore`).
//!
//! The facts in folders of trusted ordinary projects are not read here.
//!
//! # Ids
//! `harw-home`, `harw-memory`, `harw-knowledge` and `harw-session-store` have
//! their own id types. They are converted through their identical text form.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use harw_core::ConversationHistory;
use harw_core::capture::{ToolOutcome, ToolOutcomeObserver};
use harw_core::compaction::{CompactionObserver, CompactionOutcome};
use harw_core::model::{ActiveModelLimits, ModelError, ModelFuture, ModelProvider, ModelRequest};
use harw_core::state_store::{
    SessionStateSnapshot, StateStore, StateStoreError, StateStoreResult, UsageRound,
    repair_open_tool_calls,
};
use harw_extension_api::ExtFuture;
use harw_home::project_registry::{PartState, register_ordinary};
use harw_home::{
    EntryOrigin, HomeError, MemoryRequest, ProjectMemoryContext, ProjectMemoryState, ProjectRecord,
    ProjectRegistry, ProjectRoot, RegistryState, ReleasedSource, ResolvedHomeContext,
    SessionBinding, project_parts_dir, resolve_project_memory,
};
use harw_knowledge::{
    KnowledgeOrigin, KnowledgeStore, OriginFilter, OriginProjectId, OriginProjects,
};
use harw_memory::capture::ProjectMemoryCapture;
use harw_memory::{
    Fact, FactScope, FactStore, FileMemoryStore, MemoryError, MemoryResult, Origin, OriginLabel,
    ProjectPartStore,
};
use harw_protocol::AgentOrchestrationEvent;
use harw_protocol::items::TurnItem;
use harw_registry_defaults::memory_tools::ReleasedDelivery;
use harw_session_store::title_seed::TitleSeedLocation;
use harw_session_store::{
    InjectionRecord, JobStore, RecordKind, SessionStoreError, SessionStoreResult, TranscriptRecord,
    TranscriptStore,
};
use harw_types::{ContentDigest, ItemId, SessionId, ThreadRef, TurnId};
use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};

/// Most entries from outside the project that one turn may receive.
pub const MAX_FOREIGN_HITS: usize = 8;
/// Most tokens those entries may take in one turn.
pub const MAX_FOREIGN_TOKENS: usize = 1024;

/// Replaces an error text that could contain a part path.
const WITHHELD: &str = "details withheld for an isolated project";

fn store_error(detail: impl Into<String>) -> RuntimeError {
    RuntimeError::Store {
        detail: detail.into(),
    }
}

fn config_error(error: impl Display) -> RuntimeError {
    RuntimeError::Config {
        detail: error.to_string(),
    }
}

// ---------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------

/// The project of `cwd` with the configured root markers. Every entry point
/// uses this function, so that all of them see the same project.
///
/// # Errors
/// [`RuntimeError::Discovery`] if `cwd` cannot be examined.
pub fn discover_memory_project(
    cwd: &Path,
    config: &harw_config::HarnessConfig,
) -> RuntimeResult<ProjectRoot> {
    let markers = config.project_root_markers.as_deref().unwrap_or(&[]);
    harw_home::discover_project(cwd, markers).map_err(|error| RuntimeError::Discovery {
        detail: format!("could not discover the project home below the cwd: {error}"),
    })
}

/// What `session` itself says about its memory. Call it before the first record
/// of a new session.
#[must_use]
pub fn session_binding(sessions_root: &Path, session: &SessionId) -> SessionBinding {
    match harw_session_store::session_part(sessions_root, session) {
        Ok(Some(part)) => part
            .as_str()
            .parse::<harw_home::PartId>()
            .map_or(SessionBinding::Unverifiable, SessionBinding::Part),
        Ok(None) => {
            let Ok(transcript) = TranscriptStore::new(sessions_root).transcript_path(session)
            else {
                return SessionBinding::Unverifiable;
            };
            match std::fs::symlink_metadata(transcript) {
                Ok(_) => SessionBinding::Ordinary,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => SessionBinding::New,
                Err(_) => SessionBinding::Unverifiable,
            }
        }
        Err(_) => SessionBinding::Unverifiable,
    }
}

/// Resolves the project memory of `request` once and binds it. Writes nothing.
///
/// # Errors
/// [`RuntimeError::Config`] if the project or session must not be used (the
/// text names the folder and the reason) or cannot be resolved. An error never
/// means "ordinary".
pub fn resolve_home_context(
    request: &MemoryRequest,
    profile_name: &str,
) -> RuntimeResult<ResolvedHomeContext> {
    let memory = resolve_project_memory(request).map_err(config_error)?;
    ResolvedHomeContext::new_bound(
        &request.home,
        profile_name.to_owned(),
        request.project.clone(),
        memory,
    )
    .and_then(|context| context.with_config_discovery_cwd(&request.cwd))
    .map_err(config_error)
}

/// [`resolve_home_context`] for a session that is about to work: registers an
/// ordinary project, so that its entries get an origin label, and prepares the
/// project home.
///
/// Registering is best effort. Without it new entries stay unlabelled, which
/// means unknown origin.
///
/// # Errors
/// As [`resolve_home_context`] and [`prepare_project_home`].
///
/// # Concurrency
/// Waits up to ten seconds for the lock of the registry.
pub fn open_home_context(
    request: &MemoryRequest,
    profile_name: &str,
) -> RuntimeResult<ResolvedHomeContext> {
    let mut context = resolve_home_context(request, profile_name)?;
    if let Some(name) = name_to_register(request, &context.memory) {
        let registered = register_ordinary(&request.home, context.memory.project_root(), &name);
        if registered.is_ok() {
            context = resolve_home_context(request, profile_name)?;
        } else {
            tracing::warn!("runtime.project_memory.register_failed");
        }
    }
    prepare_project_home(&context)?;
    Ok(context)
}

/// Name for the record of an ordinary project that has none yet. `None` if there
/// is nothing to register: folders shared by unrelated projects never get one,
/// and a missing home is not created for a label.
fn name_to_register(request: &MemoryRequest, memory: &ProjectMemoryContext) -> Option<String> {
    if memory.state() != ProjectMemoryState::Ordinary
        || memory.project().is_some()
        || !request.home.is_dir()
    {
        return None;
    }
    let root = std::fs::canonicalize(memory.project_root()).ok()?;
    let shared = is_user_home(&root)
        || std::fs::canonicalize(std::env::temp_dir()).is_ok_and(|temp| temp == root);
    // `/` has no name.
    let name = root.file_name()?.to_str()?;
    (!shared).then(|| name.to_owned())
}

/// Whether the canonical folder `root` is the home directory of the user.
fn is_user_home(root: &Path) -> bool {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .is_some_and(|home| std::fs::canonicalize(&home).unwrap_or(home) == root)
}

/// The part of an isolated context as `harw-memory` names it.
struct BoundPart {
    store: ProjectPartStore,
    part: harw_memory::PartId,
    project: harw_memory::ProjectId,
}

/// `None` unless the project is isolated.
fn bound_part(memory: &ProjectMemoryContext) -> RuntimeResult<Option<BoundPart>> {
    if memory.state() != ProjectMemoryState::Isolated {
        return Ok(None);
    }
    let incomplete = || store_error("the isolated project memory cannot be identified");
    let parts = memory
        .write_root()
        .and_then(Path::parent)
        .ok_or_else(incomplete)?;
    let part = memory.part().ok_or_else(incomplete)?;
    let project = memory.project().ok_or_else(incomplete)?;
    Ok(Some(BoundPart {
        store: ProjectPartStore::new(parts),
        part: harw_memory::PartId::parse(part.as_str()).map_err(|_| incomplete())?,
        project: harw_memory::ProjectId::parse(project.as_str()).map_err(|_| incomplete())?,
    }))
}

/// The part of an isolated context as the session store names it; `None` unless
/// the project is isolated.
pub(crate) fn session_store_part(
    context: &ResolvedHomeContext,
) -> RuntimeResult<Option<harw_session_store::PartId>> {
    if context.memory.state() != ProjectMemoryState::Isolated {
        return Ok(None);
    }
    context
        .memory
        .part()
        .and_then(|part| harw_session_store::PartId::parse(part.as_str()).ok())
        .map(Some)
        .ok_or_else(|| store_error("the isolated project memory cannot be identified"))
}

/// Creates the directories project memory is written to. Idempotent.
///
/// For an isolated project `part.v1` is written before anything else, and every
/// failure is an error. For an ordinary project a failure is only logged, as
/// before. Without a write root nothing happens.
///
/// # Errors
/// [`RuntimeError::Store`] if the memory of an isolated project changed since it
/// was resolved, or its part cannot be created.
pub fn prepare_project_home(context: &ResolvedHomeContext) -> RuntimeResult<()> {
    let Some(bound) = bound_part(&context.memory)? else {
        if context.memory.write_root().is_some()
            && let Err(error) = context.project_home.ensure()
        {
            tracing::warn!(
                root = %context.memory.project_root().display(),
                %error,
                "runtime.project_home.ensure_failed"
            );
        }
        return Ok(());
    };
    recheck(context)?;
    bound
        .store
        .create(&bound.part, &bound.project)
        .map_err(|error| store_error(format!("could not open the isolated memory: {error}")))?;
    context.project_home.ensure().map_err(|error| {
        // The path in the error names the part.
        let cause = match error {
            HomeError::Io { source, .. } => source.kind().to_string(),
            _ => WITHHELD.to_owned(),
        };
        store_error(format!(
            "could not create the directories of the isolated memory: {cause}"
        ))
    })
}

/// Binds a new session to the part of an isolated project; otherwise a no-op.
/// Idempotent.
///
/// Call it before the first record, metadata, title or lease of the session: a
/// session that already has ordinary data is never converted.
///
/// # Errors
/// [`RuntimeError::Store`] if the project memory changed, or the session belongs
/// elsewhere, already has records or cannot be verified.
pub fn bind_new_session(
    context: &ResolvedHomeContext,
    sessions_root: &Path,
    session: &SessionId,
) -> RuntimeResult<()> {
    let Some(bound) = bound_part(&context.memory)? else {
        return Ok(());
    };
    let route = session_store_part(context)?
        .ok_or_else(|| store_error("the isolated project memory cannot be identified"))?;
    recheck(context)?;
    // The list in `part.v1` is authoritative, so a session that cannot be bound
    // must not get into it.
    match session_binding(sessions_root, session) {
        SessionBinding::New => {}
        SessionBinding::Part(part) if context.memory.part() == Some(&part) => {}
        SessionBinding::Part(_) | SessionBinding::Ordinary => {
            return Err(store_error(
                "the conversation already exists outside this isolated project",
            ));
        }
        SessionBinding::Unverifiable => {
            return Err(store_error(
                "the project of the conversation cannot be verified",
            ));
        }
    }
    bound
        .store
        .bind_session(&bound.part, session.as_str())
        .map_err(|error| {
            store_error(format!(
                "could not record the conversation in the isolated memory: {error}"
            ))
        })?;
    harw_session_store::bind_session(sessions_root, session, &route)
        .map_err(|_| store_error("could not bind the conversation to its isolated project"))
}

// ---------------------------------------------------------------------
// Checks before a write
// ---------------------------------------------------------------------

/// Resolves the project memory again and compares. Call it before a start, a
/// model call and a write.
///
/// # Errors
/// [`RuntimeError::Store`] if there is no write root, or if state, part, write
/// root changed or a read right was withdrawn.
pub fn recheck(context: &ResolvedHomeContext) -> RuntimeResult<()> {
    if context.memory.write_root().is_none() {
        return Err(store_error("the project memory cannot be used"));
    }
    context
        .memory
        .recheck()
        .map_err(|_| store_error("the project memory changed or can no longer be verified"))
}

/// Whether a background writer may write now; a refusal is logged with `what`
/// only. `None` is a composition without a resolved context and keeps its
/// behaviour.
pub(crate) fn may_write(context: Option<&ResolvedHomeContext>, what: &'static str) -> bool {
    let allowed = context.is_none_or(|context| recheck(context).is_ok());
    if !allowed {
        tracing::warn!(what, "runtime.project_memory.write_refused");
    }
    allowed
}

/// Like [`may_write`], for opening a store that creates directories: a part is
/// prepared before, so that `part.v1` exists first.
pub(crate) fn may_create(context: &ResolvedHomeContext, what: &'static str) -> bool {
    if context.memory.state() != ProjectMemoryState::Isolated {
        return may_write(Some(context), what);
    }
    match prepare_project_home(context) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(what, %error, "runtime.project_memory.prepare_failed");
            false
        }
    }
}

/// `error` for a log line. Store errors name paths, and in an isolated project a
/// path names the part.
pub(crate) fn loggable(context: Option<&ResolvedHomeContext>, error: &dyn Display) -> String {
    if context.is_some_and(|context| context.memory.state() == ProjectMemoryState::Isolated) {
        WITHHELD.to_owned()
    } else {
        error.to_string()
    }
}

// ---------------------------------------------------------------------
// Origin
// ---------------------------------------------------------------------

/// Origin of everything the session writes into its stores.
///
/// General only if the session runs directly in the home directory of the user,
/// outside any project. A project without a record is unknown.
#[must_use]
pub fn write_origin(context: &ResolvedHomeContext) -> EntryOrigin {
    let memory = &context.memory;
    if memory.write_root().is_none() {
        return EntryOrigin::Unknown;
    }
    match memory.project() {
        Some(project) => EntryOrigin::Project(project.clone()),
        None if std::fs::canonicalize(memory.project_root())
            .is_ok_and(|root| is_user_home(&root)) =>
        {
            EntryOrigin::General
        }
        None => EntryOrigin::Unknown,
    }
}

/// `origin` as a label for facts and tier lines; `None` for unknown.
#[must_use]
pub fn fact_label(origin: &EntryOrigin) -> Option<OriginLabel> {
    match origin {
        EntryOrigin::General => Some(OriginLabel::General),
        EntryOrigin::Project(project) => harw_memory::ProjectId::parse(project.as_str())
            .ok()
            .map(OriginLabel::Project),
        EntryOrigin::Unknown => None,
    }
}

/// `origin` as the write origin of a knowledge store.
#[must_use]
pub fn knowledge_origin(origin: &EntryOrigin) -> KnowledgeOrigin {
    match origin {
        EntryOrigin::General => KnowledgeOrigin::General,
        EntryOrigin::Project(project) => OriginProjectId::parse(project.as_str())
            .map_or(KnowledgeOrigin::Unknown, KnowledgeOrigin::Project),
        EntryOrigin::Unknown => KnowledgeOrigin::Unknown,
    }
}

/// What may be read from a knowledge store **shared** by the profile.
///
/// Not for the part's own store: everything in it belongs to the project.
#[must_use]
pub fn knowledge_filter(memory: &ProjectMemoryContext) -> OriginFilter {
    OriginFilter {
        general: memory.allows_origin(&EntryOrigin::General),
        projects: if memory.reads().project_entries {
            OriginProjects::Any
        } else {
            OriginProjects::None
        },
        unknown: memory.allows_origin(&EntryOrigin::Unknown),
    }
}

/// Whether a fact or tier line of this origin in a shared store may be shown.
/// Project knowledge without a known project id is project knowledge.
#[must_use]
pub fn allows_fact_origin(memory: &ProjectMemoryContext, origin: &Origin) -> bool {
    match origin {
        Origin::General => memory.allows_origin(&EntryOrigin::General),
        Origin::Project(_) => memory.reads().project_entries,
        Origin::Unknown => memory.allows_origin(&EntryOrigin::Unknown),
    }
}

// ---------------------------------------------------------------------
// Stores
// ---------------------------------------------------------------------

/// The knowledge store of the session, with the origin of its entries: the one
/// of the part, or of the profile for an ordinary project. Creates nothing.
/// `None` without a write root.
#[must_use]
pub fn knowledge_store(context: &ResolvedHomeContext) -> Option<KnowledgeStore> {
    let root = match context.memory.part_layout() {
        Some(layout) => layout.knowledge,
        None => {
            context.memory.write_root()?;
            harw_home::knowledge_dir(&context.profile_dir)
        }
    };
    Some(KnowledgeStore::new(&root).with_write_origin(knowledge_origin(&write_origin(context))))
}

/// Whether `store` may serve this context: any store for an ordinary project,
/// only the one of the part for an isolated one, none without a write root.
#[must_use]
pub fn knowledge_matches(context: &ResolvedHomeContext, store: &KnowledgeStore) -> bool {
    match context.memory.part_layout() {
        Some(layout) => store.root() == layout.knowledge,
        None => context.memory.write_root().is_some(),
    }
}

/// Where the job ledger of the session lies, as argument for
/// [`JobStore::new`]: the part, otherwise the profile.
///
/// Jobs are not project memory, so the profile's ledger is also used without a
/// write root. Memory jobs are stopped by the recheck.
#[must_use]
pub fn job_store_root(context: &ResolvedHomeContext) -> Option<PathBuf> {
    if context.memory.state() == ProjectMemoryState::Isolated {
        context.memory.part_layout().map(|layout| layout.root)
    } else {
        Some(context.profile_dir.clone())
    }
}

/// Whether `jobs` may serve this context. An isolated project uses only the
/// ledger of its part.
#[must_use]
pub fn ledger_matches(context: &ResolvedHomeContext, jobs: &JobStore) -> bool {
    job_store_root(context).is_some_and(|root| jobs.root() == root.join("jobs"))
}

/// Opens the HOT/WARM/COLD tier: the one of the part, or `ordinary_root` for an
/// ordinary project. Best effort; `None` without a write root.
#[must_use]
pub fn open_tier_store(
    context: &ResolvedHomeContext,
    ordinary_root: &Path,
) -> Option<Arc<FileMemoryStore>> {
    if !may_create(context, "tier") {
        return None;
    }
    let part_tier = context.memory.part_layout().map(|layout| layout.tier);
    match FileMemoryStore::open(part_tier.as_deref().unwrap_or(ordinary_root)) {
        Ok(store) => Some(Arc::new(match fact_label(&write_origin(context)) {
            Some(label) => store.with_origin(label),
            None => store,
        })),
        Err(error) => {
            tracing::warn!(
                error = %loggable(Some(context), &error),
                "runtime.project_memory.tier_open_failed"
            );
            None
        }
    }
}

/// Read-only view of the profile's facts for an isolated project.
///
/// It shows only entries whose origin the project may read. There is no access
/// to the store itself, because its usage and feedback counters would write into
/// the profile.
pub struct SharedFactReader {
    store: Arc<FactStore>,
    context: Arc<ResolvedHomeContext>,
}

impl SharedFactReader {
    /// `None` if the project may read neither general nor project entries, or if
    /// the profile has no facts yet. Creates nothing.
    #[must_use]
    pub fn open(context: &Arc<ResolvedHomeContext>) -> Option<Self> {
        let reads = context.memory.reads();
        if !reads.general && !reads.project_entries {
            return None;
        }
        match FactStore::open_existing(context.profile_dir.join("memories"), FactScope::Global) {
            Ok(store) => Some(Self {
                store: Arc::new(store),
                context: Arc::clone(context),
            }),
            Err(MemoryError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                None
            }
            Err(error) => {
                tracing::warn!(%error, "runtime.project_memory.shared_facts_open_failed");
                None
            }
        }
    }

    /// Recheck both sides of selection. Automatic context never borrows the
    /// looser explicit list/search path or records usage in a foreign store.
    pub(crate) fn auto_recall(&self) -> RuntimeResult<Vec<(Fact, harw_types::ContentDigest)>> {
        recheck(&self.context)?;
        let mut selected = self.store.auto_recall_facts(FactScope::Global)
            .map_err(|_| store_error("shared recall unavailable"))?;
        selected.retain(|(fact, _)| {
            allows_fact_origin(&self.context.memory, &self.store.origin_of(fact, |_| false))
        });
        recheck(&self.context)?;
        Ok(selected)
    }

    /// All visible facts, newest first. Empty if the rights changed.
    #[must_use]
    pub fn list(&self) -> Vec<Fact> {
        self.visible(FactStore::list)
    }

    /// The best `limit` visible facts for `keywords`. Empty if the rights
    /// changed.
    #[must_use]
    pub fn search(&self, keywords: &[&str], limit: usize) -> Vec<Fact> {
        // The store cuts after sorting. A limit there would let hidden facts
        // displace visible ones and so reveal how many there are.
        let mut facts = self.visible(|store| store.search(keywords, usize::MAX));
        facts.truncate(limit);
        facts
    }

    fn visible(&self, read: impl FnOnce(&FactStore) -> MemoryResult<Vec<Fact>>) -> Vec<Fact> {
        if recheck(&self.context).is_err() {
            tracing::warn!("runtime.project_memory.shared_facts_refused");
            return Vec::new();
        }
        let mut facts = match read(&self.store) {
            Ok(facts) => facts,
            Err(error) => {
                tracing::warn!(%error, "runtime.project_memory.shared_facts_failed");
                return Vec::new();
            }
        };
        facts.retain(|fact| {
            allows_fact_origin(&self.context.memory, &self.store.origin_of(fact, |_| false))
        });
        facts
    }
}

// ---------------------------------------------------------------------
// Released parts of other projects
// ---------------------------------------------------------------------

const RELEASED_READS_DIR: &str = "released-reads";
const LEDGER_VERSION: u8 = 1;
const MAX_LEDGER_BYTES: u64 = 256 * 1024;
const MAX_LEDGER_ENTRIES: usize = 512;

/// The records of a chat from `from` up to `until` were written while the chat
/// knew something of this release. Without an end it still does. Positions are
/// `sequence` values of the transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadEntry {
    project: harw_home::ProjectId,
    part: harw_home::PartId,
    epoch: u64,
    from: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<u64>,
}

impl ReadEntry {
    fn is_of(&self, source: &ReleasedSource) -> bool {
        self.epoch == source.epoch && self.part == source.part && self.project == source.project
    }
}

/// Which records of a chat may contain knowledge of released parts. Names
/// projects and positions only, never a text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadLedger {
    version: u8,
    session: String,
    /// Everything before this position is withheld, because nothing is known
    /// about it.
    withheld_before: u64,
    entries: Vec<ReadEntry>,
}

impl ReadLedger {
    fn new(session: &SessionId, withheld_before: u64) -> Self {
        Self {
            version: LEDGER_VERSION,
            session: session.as_str().to_owned(),
            withheld_before,
            entries: Vec::new(),
        }
    }

    fn valid(&self, session: &SessionId) -> bool {
        self.version == LEDGER_VERSION
            && self.session == session.as_str()
            && self.entries.len() <= MAX_LEDGER_ENTRIES
            && self.entries.iter().all(|entry| {
                entry.from >= self.withheld_before
                    && entry.until.is_none_or(|until| until > entry.from)
            })
    }

    /// Whether every position lies within a transcript that ends at `head`.
    fn fits(&self, head: u64) -> bool {
        self.withheld_before <= head
            && self
                .entries
                .iter()
                .all(|entry| entry.until.unwrap_or(entry.from) <= head)
    }

    fn is_empty(&self) -> bool {
        self.withheld_before == 0 && self.entries.is_empty()
    }

    fn knows(&self, source: &ReleasedSource) -> bool {
        self.open_entries().any(|entry| entry.is_of(source))
    }

    fn open_entries(&self) -> impl Iterator<Item = &ReadEntry> {
        self.entries.iter().filter(|entry| entry.until.is_none())
    }

    /// Ends the use of every source that is not in `current`. An interval
    /// without any record hides nothing and is dropped.
    fn close(&mut self, current: &[ReleasedSource], head: u64) {
        for entry in &mut self.entries {
            if entry.until.is_none() && !current.iter().any(|source| entry.is_of(source)) {
                entry.until = Some(head);
            }
        }
        self.entries
            .retain(|entry| entry.until.is_none_or(|until| until > entry.from));
    }

    /// The positions no model may see, sorted and without overlaps.
    fn withheld(&self) -> Vec<Range<u64>> {
        let mut ranges: Vec<Range<u64>> = std::iter::once(0..self.withheld_before)
            .chain(
                self.entries
                    .iter()
                    .filter_map(|entry| Some(entry.from..entry.until?)),
            )
            .filter(|range| !range.is_empty())
            .collect();
        ranges.sort_by_key(|range| (range.start, range.end));
        let mut merged: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        merged
    }
}

/// `part_root` is the own part of an isolated reader; an ordinary one keeps the
/// ledger in the state of the profile.
fn ledger_dir(profile_dir: &Path, part_root: Option<&Path>) -> PathBuf {
    let base = part_root.map_or_else(|| profile_dir.join("state"), Path::to_path_buf);
    base.join(RELEASED_READS_DIR)
}

fn ledger_name(session: &SessionId) -> String {
    format!("{}.json", session.as_str())
}

fn ledger_path(profile_dir: &Path, part_root: Option<&Path>, session: &SessionId) -> PathBuf {
    ledger_dir(profile_dir, part_root).join(ledger_name(session))
}

fn ledger_error() -> RuntimeError {
    store_error("the record of released project knowledge in this chat cannot be verified")
}

fn reader_error() -> RuntimeError {
    store_error("it cannot be verified whether this chat contains released project knowledge")
}

/// The stored ledger. A damaged one is an error and is never replaced, because
/// it may have held a restriction.
fn read_ledger(path: &Path, session: &SessionId) -> RuntimeResult<Option<ReadLedger>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ledger_error()),
    };
    if !metadata.is_file() || metadata.len() > MAX_LEDGER_BYTES {
        return Err(ledger_error());
    }
    let bytes = std::fs::read(path).map_err(|_| ledger_error())?;
    serde_json::from_slice::<ReadLedger>(&bytes)
        .ok()
        .filter(|ledger| ledger.valid(session))
        .map(Some)
        .ok_or_else(ledger_error)
}

fn write_ledger(path: &Path, ledger: &ReadLedger) -> RuntimeResult<()> {
    let failed = || store_error("could not record the use of released project knowledge");
    let bytes = serde_json::to_vec(ledger).map_err(|_| failed())?;
    if ledger.entries.len() > MAX_LEDGER_ENTRIES || bytes.len() as u64 > MAX_LEDGER_BYTES {
        return Err(failed());
    }
    let directory = path.parent().ok_or_else(failed)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(directory).map_err(|_| failed())?;
    harw_fsutil::write_atomic(path, &bytes, harw_fsutil::AtomicWriteOptions::private())
        .map_err(|_| failed())
}

fn transcript_head(transcripts: &TranscriptStore, session: &SessionId) -> RuntimeResult<u64> {
    harw_session_store::lease::head(transcripts, session)
        .map(|head| head.next_sequence)
        .map_err(|_| store_error("the transcript of this chat cannot be read"))
}

/// Whether any part of the profile records `session` as its reader. The error of
/// one damaged part is an error here.
fn is_recorded_reader(parts: &ProjectPartStore, session: &SessionId) -> RuntimeResult<bool> {
    let records = parts.list().map_err(|_| reader_error())?;
    Ok(records
        .iter()
        .flat_map(|record| record.readers())
        .any(|reader| reader.session() == session.as_str()))
}

/// Whether `session` was ever given something of a released part. `part_root` is
/// the own part of a chat in an isolated project.
///
/// # Errors
/// [`RuntimeError::Store`] if the parts of the profile or the ledger cannot be
/// examined. That never means "no".
pub fn has_released_reads(
    profile_dir: &Path,
    part_root: Option<&Path>,
    session: &SessionId,
) -> RuntimeResult<bool> {
    match std::fs::symlink_metadata(ledger_path(profile_dir, part_root, session)) {
        Ok(_) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(ledger_error()),
    }
    is_recorded_reader(
        &ProjectPartStore::new(project_parts_dir(profile_dir)),
        session,
    )
}

/// Removes the ledger of a deleted chat from the state of the profile. That of
/// an isolated reader goes with its part.
///
/// Call it only after the files of the chat are gone: a chat that still exists
/// would treat released content as its own afterwards. A missing ledger is a
/// success, and a damaged one goes too. The lists of readers in the parts stay.
///
/// # Errors
/// [`RuntimeError::Store`] if the entry is not a regular file, its directory is
/// a symlink, or it cannot be removed. No symlink is followed.
pub fn remove_released_reads(profile_dir: &Path, session: &SessionId) -> RuntimeResult<()> {
    use std::os::fd::AsFd as _;

    let missing = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let directory = match harw_fsutil::open_dir_nofollow(&ledger_dir(profile_dir, None)) {
        Ok(directory) => directory,
        Err(error) if missing(&error) => return Ok(()),
        Err(_) => return Err(ledger_error()),
    };
    // The helpers accept a single component only, so no id leaves the directory.
    let name = ledger_name(session);
    let name = Path::new(&name);
    match harw_fsutil::entry_type_at(directory.as_fd(), name) {
        Ok(None) => return Ok(()),
        Ok(Some(harw_fsutil::EntryType::File)) => {}
        Ok(Some(_)) | Err(_) => return Err(ledger_error()),
    }
    match harw_fsutil::unlink_at(directory.as_fd(), name) {
        Ok(()) => {}
        Err(error) if missing(&error) => {}
        Err(_) => return Err(ledger_error()),
    }
    std::fs::File::from(directory)
        .sync_all()
        .map_err(|_| ledger_error())
}

/// Whether `session` was ever given something of the part `source`, no matter
/// whether that release still holds. `part_root` is the own part of a chat in an
/// isolated project. Other parts are not examined.
///
/// # Errors
/// [`RuntimeError::Store`] if the ledger or the part cannot be examined. That
/// never means "no".
pub fn reads_released_part(
    profile_dir: &Path,
    part_root: Option<&Path>,
    session: &SessionId,
    source: &harw_home::PartId,
) -> RuntimeResult<bool> {
    // The ledger is written before the list of readers, so it may know more.
    let ledger = read_ledger(&ledger_path(profile_dir, part_root, session), session)?;
    if ledger.is_some_and(|ledger| ledger.entries.iter().any(|entry| entry.part == *source)) {
        return Ok(true);
    }
    let part = harw_memory::PartId::parse(source.as_str()).map_err(|_| reader_error())?;
    let record = ProjectPartStore::new(project_parts_dir(profile_dir))
        .load(&part)
        .map_err(|_| reader_error())?;
    Ok(record.is_some_and(|record| {
        record
            .readers()
            .iter()
            .any(|reader| reader.session() == session.as_str())
    }))
}

/// An ordinary chat whose new knowledge belongs to another project.
#[derive(Clone, Debug)]
pub struct ReleasedReader {
    /// The project of the chat.
    pub reading: ProjectRecord,
    /// The isolated project whose part the chat reads.
    pub source: ProjectRecord,
}

/// The project in whose part `session` learns, for lists and headers. The caller
/// has checked that the session is not bound to a part of its own.
///
/// `None` if the session is no reader, reads several parts, or the source is no
/// longer released to and selected by the project of the session, and also if any
/// of that cannot be verified. The assistant does not have to be known: a part
/// belongs to exactly one.
#[must_use]
pub fn released_reader(
    home: &Path,
    profile_dir: &Path,
    session: &SessionId,
) -> Option<ReleasedReader> {
    let RegistryState::Present(registry) = ProjectRegistry::load(home).ok()? else {
        return None;
    };
    if !registry.records().iter().any(ProjectRecord::is_isolated) {
        return None;
    }
    let parts = ProjectPartStore::new(project_parts_dir(profile_dir))
        .list()
        .ok()?;
    let id = session.as_str();
    let mut reads = parts.iter().flat_map(|part| {
        part.readers()
            .iter()
            .filter(move |reader| reader.session() == id)
            .map(move |reader| (part, reader))
    });
    let (part, reader) = reads.next()?;
    if reads.next().is_some() || part.state() != harw_memory::PartState::Active {
        return None;
    }
    let usable = |id: &harw_memory::ProjectId| {
        registry
            .records()
            .iter()
            .find(|record| record.id.as_str() == id.as_str() && record.pending.is_none())
    };
    let source = usable(part.project()).filter(|record| record.is_isolated())?;
    let reading = usable(reader.project()).filter(|record| !record.is_isolated())?;
    let policy = source
        .policies
        .iter()
        .find(|policy| source.part_id(&policy.principal).as_str() == part.part().as_str())?;
    let selected = reading.policy(&policy.principal).is_some_and(|own| {
        own.selected
            .iter()
            .any(|entry| entry.project == source.id && entry.epoch == policy.release_epoch)
    });
    (selected && policy.released && policy.part_state == PartState::Active).then(|| {
        ReleasedReader {
            reading: reading.clone(),
            source: source.clone(),
        }
    })
}

/// What the main chat of an assembly knows of released parts of other projects,
/// one per assembly.
///
/// Before the first delivery of a source the ledger notes the position of the
/// transcript ([`ReleasedDelivery::admit`]). When a release has ended, the next
/// [`Self::open`] closes its interval, and `ReleasedHistoryStore` rebuilds the
/// model history without it.
pub struct ReleasedReads {
    context: Arc<ResolvedHomeContext>,
    sessions_root: PathBuf,
    session: SessionId,
    /// The reading project; `None` admits nothing.
    own: Option<harw_memory::ProjectId>,
    parts: ProjectPartStore,
    path: PathBuf,
    state: Mutex<ReadState>,
    /// Shared by the observer that fills it and the hook that flushes it.
    capture: Mutex<Option<Arc<ProjectMemoryCapture>>>,
}

struct ReadState {
    ledger: ReadLedger,
    /// Whether `ledger` is what the file holds; otherwise there is no file.
    stored: bool,
    /// Whether the chat was ever given something.
    reader: bool,
    /// Children announced in this process. They may receive messages of the chat.
    children: BTreeSet<String>,
}

impl ReleasedReads {
    /// `None` if the project selected no released source and the chat never read
    /// one: then nothing has to be watched.
    ///
    /// Ends the use of every source that is no longer released and selected.
    ///
    /// # Errors
    /// [`RuntimeError::Store`] if the ledger is damaged or does not match the
    /// transcript, or if the readers cannot be examined.
    pub fn open(
        context: &Arc<ResolvedHomeContext>,
        sessions_root: &Path,
        session: &SessionId,
    ) -> RuntimeResult<Option<Arc<Self>>> {
        let transcripts = TranscriptStore::new(sessions_root);
        // Such an id has no records and therefore no positions.
        if matches!(
            transcripts.transcript_path(session),
            Err(SessionStoreError::UnsafeTranscriptPath(_))
        ) {
            return Ok(None);
        }
        let part_root = context.memory.part_layout().map(|layout| layout.root);
        let path = ledger_path(&context.profile_dir, part_root.as_deref(), session);
        let parts = ProjectPartStore::new(project_parts_dir(&context.profile_dir));
        let stored = read_ledger(&path, session)?;
        let head = transcript_head(&transcripts, session)?;
        // Nothing is delivered to a chat without a record, see `admit`.
        let reader = head > 0 && is_recorded_reader(&parts, session)?;
        let sources = &context.memory.reads().sources;
        if sources.is_empty() && stored.is_none() && !reader {
            return Ok(None);
        }
        let mut ledger = stored
            .clone()
            .unwrap_or_else(|| ReadLedger::new(session, if reader { head } else { 0 }));
        if !ledger.fits(head) {
            return Err(ledger_error());
        }
        ledger.close(sources, head);
        let keep = stored.is_some() || reader;
        if keep && stored.as_ref() != Some(&ledger) {
            write_ledger(&path, &ledger)?;
        }
        Ok(Some(Arc::new(Self {
            context: Arc::clone(context),
            sessions_root: sessions_root.to_path_buf(),
            session: session.clone(),
            own: context
                .memory
                .project()
                .and_then(|project| harw_memory::ProjectId::parse(project.as_str()).ok()),
            parts,
            path,
            state: Mutex::new(ReadState {
                reader: reader || !ledger.is_empty(),
                ledger,
                stored: keep,
                children: BTreeSet::new(),
            }),
            capture: Mutex::new(None),
        })))
    }

    fn state(&self) -> MutexGuard<'_, ReadState> {
        // Every change is one assignment, so a panic leaves no half state.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the chat was ever given something of a released part. It stays a
    /// reader when the release ends.
    #[must_use]
    pub fn is_reader(&self) -> bool {
        self.state().reader
    }

    /// The transcript positions no model may see, sorted and without overlaps.
    #[must_use]
    pub fn withheld(&self) -> Vec<Range<u64>> {
        self.state().ledger.withheld()
    }

    /// Whether every source the visible history depends on is still released to
    /// and selected by this project.
    ///
    /// # Errors
    /// One is not, or this cannot be verified.
    pub fn check(&self) -> Result<(), String> {
        self.check_sources(&self.used_sources())
    }

    fn check_sources(&self, used: &[ReleasedSource]) -> Result<(), String> {
        if used.is_empty() {
            return Ok(());
        }
        self.context
            .memory
            .narrowed(&harw_home::ReadGrant {
                sources: used.to_vec(),
                ..harw_home::ReadGrant::default()
            })
            .recheck()
            .map_err(|_| "a source of this chat is no longer released".to_owned())
    }

    fn used_sources(&self) -> Vec<ReleasedSource> {
        let state = self.state();
        self.context
            .memory
            .reads()
            .sources
            .iter()
            .filter(|source| state.ledger.knows(source))
            .cloned()
            .collect()
    }

    /// Records a child of the chat, whose instructions may contain what the chat
    /// knows, as a reader of every source in use. Call it before the child gets a
    /// transcript.
    ///
    /// # Errors
    /// The child must not start.
    pub fn announce_child(&self, child: &SessionId) -> Result<(), String> {
        let mut state = self.state();
        for entry in state.ledger.open_entries() {
            self.record_reader(&entry.part, child.as_str())?;
        }
        state.children.insert(child.as_str().to_owned());
        Ok(())
    }

    fn record_reader(&self, part: &harw_home::PartId, session: &str) -> Result<(), String> {
        let refused = || "the use of released project knowledge could not be recorded".to_owned();
        let own = self.own.as_ref().ok_or_else(refused)?;
        let part = harw_memory::PartId::parse(part.as_str()).map_err(|_| refused())?;
        self.parts
            .record_reader(&part, session, own)
            .map(|_| ())
            .map_err(|_| refused())
    }

    /// The only source in use, if an ordinary project may keep in its reader area
    /// what the chat learns.
    fn learning_source(&self) -> Option<ReleasedSource> {
        if self.context.memory.state() != ProjectMemoryState::Ordinary {
            return None;
        }
        let used = self.used_sources();
        let [source] = used.as_slice() else {
            return None;
        };
        self.check().ok()?;
        Some(source.clone())
    }

    /// Where facts learned by this chat belong now. `None` means nowhere: an
    /// isolated reader, several sources or an ended release have no area.
    #[must_use]
    pub fn learning_area(&self) -> Option<PathBuf> {
        let source = self.learning_source()?;
        let part = harw_memory::PartId::parse(source.part.as_str()).ok()?;
        let area = self.parts.reader_area(&part, self.own.as_ref()?).ok()?;
        Some(area.join("memories"))
    }

    /// The capture of [`Self::learning_area`], opened once.
    pub(crate) fn area_capture(&self) -> Option<Arc<ProjectMemoryCapture>> {
        let area = self.learning_area()?;
        let mut capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        if capture.is_none() {
            match ProjectMemoryCapture::open(&area) {
                Ok(opened) => *capture = Some(Arc::new(opened)),
                Err(_) => tracing::warn!("memory.capture.reader_area_unavailable"),
            }
        }
        capture.clone()
    }

    /// Name of the project whose reader area the chat learns into.
    #[must_use]
    pub fn learned_in(&self) -> Option<String> {
        let source = self.learning_source()?;
        match ProjectRegistry::load(&self.context.home).ok()? {
            RegistryState::Present(registry) => registry
                .get(&source.project)
                .map(|record| record.name.clone()),
            RegistryState::Missing => None,
        }
    }

    /// The history of another session, usually a child, must not bring back what
    /// has been withdrawn.
    fn check_other_history(&self, session: &SessionId) -> StateStoreResult<()> {
        let refused = || {
            StateStoreError::from(SessionStoreError::CorruptRecord {
                detail: "this conversation contains released knowledge of another project that \
                         is not available any more"
                    .to_owned(),
            })
        };
        // Another main chat with a ledger is only filtered by its own assembly.
        let ledger = self
            .path
            .with_file_name(format!("{}.json", session.as_str()));
        if !matches!(
            std::fs::symlink_metadata(ledger),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ) {
            return Err(refused());
        }
        let records = self.parts.list().map_err(|_| refused())?;
        let read: Vec<_> = records
            .iter()
            .filter(|record| {
                record
                    .readers()
                    .iter()
                    .any(|reader| reader.session() == session.as_str())
            })
            .collect();
        if read.is_empty() {
            return Ok(());
        }
        let mut grant = harw_home::ReadGrant::default();
        for record in read {
            let source = self
                .context
                .memory
                .reads()
                .sources
                .iter()
                .find(|source| source.part.as_str() == record.part().as_str())
                .ok_or_else(refused)?;
            grant.sources.push(source.clone());
        }
        self.context
            .memory
            .narrowed(&grant)
            .recheck()
            .map_err(|_| refused())
    }
}

impl ReleasedDelivery for ReleasedReads {
    fn admit(&self, session: &str, source: &ReleasedSource) -> Result<(), String> {
        if session != self.session.as_str() {
            return Err("only the main chat may receive released project knowledge".to_owned());
        }
        let mut state = self.state();
        if state.ledger.knows(source) {
            return Ok(());
        }
        let head = transcript_head(&TranscriptStore::new(&self.sessions_root), &self.session)
            .map_err(|error| error.to_string())?;
        if head == 0 {
            // The history could not be rebuilt without the source later.
            return Err("this chat has no transcript".to_owned());
        }
        let stored = read_ledger(&self.path, &self.session).map_err(|error| error.to_string())?;
        if stored.as_ref() != state.stored.then_some(&state.ledger) {
            return Err("the record of this chat was changed elsewhere".to_owned());
        }
        for child in &state.children {
            self.record_reader(&source.part, child)?;
        }
        let mut ledger = state.ledger.clone();
        ledger.entries.push(ReadEntry {
            project: source.project.clone(),
            part: source.part.clone(),
            epoch: source.epoch,
            from: head,
            until: None,
        });
        write_ledger(&self.path, &ledger).map_err(|error| error.to_string())?;
        state.ledger = ledger;
        state.stored = true;
        state.reader = true;
        self.record_reader(&source.part, session)
    }
}

/// Discriminator of the record that replaces the history, as
/// `harw_core::state_store::TranscriptStateStore::save_history` writes it (its
/// constant is private).
const HISTORY_REPLACED_MARKER: &str = "history_replaced";

/// The model history of `thread` without the `withheld` positions, and how many
/// items the thread has in all. A pure function of the records.
///
/// Outside those positions it follows `TranscriptStateStore::load_history`. A
/// compaction inside them may have summarised what is withheld and is ignored,
/// so the items before it come back. The turn in which a withheld interval
/// begins is dropped from its user message on.
fn history_without(
    records: impl IntoIterator<Item = SessionStoreResult<TranscriptRecord>>,
    thread: &ThreadRef,
    withheld: &[Range<u64>],
) -> SessionStoreResult<(Vec<TurnItem>, usize)> {
    let mut items: Vec<TurnItem> = Vec::new();
    let mut seen = 0;
    let mut hidden_by = None;
    for record in records {
        let record = record?;
        let hidden = withheld
            .iter()
            .position(|range| range.contains(&record.sequence));
        if hidden.is_some() && hidden != hidden_by {
            let turn = items
                .iter()
                .rposition(|item| matches!(item, TurnItem::UserMessage(_)));
            items.truncate(turn.unwrap_or(0));
        }
        hidden_by = hidden;
        if record.thread != *thread {
            continue;
        }
        if record.kind == RecordKind::Item {
            seen += 1;
        }
        if hidden.is_some() {
            continue;
        }
        if record.kind == RecordKind::Item {
            items.push(serde_json::from_value(record.payload)?);
        } else if record.kind == RecordKind::Lifecycle
            && record
                .payload
                .get("marker")
                .and_then(serde_json::Value::as_str)
                == Some(HISTORY_REPLACED_MARKER)
            && let Some(count) = record
                .payload
                .get("item_count")
                .and_then(serde_json::Value::as_u64)
        {
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            items.drain(..items.len().saturating_sub(count));
        }
    }
    Ok((items, seen))
}

/// The thread of the last item. Used when the inner store does not know it.
fn last_item_thread(
    records: impl IntoIterator<Item = SessionStoreResult<TranscriptRecord>>,
) -> SessionStoreResult<Option<ThreadRef>> {
    let mut thread = None;
    for record in records {
        let record = record?;
        if record.kind == RecordKind::Item {
            thread = Some(record.thread);
        }
    }
    Ok(thread)
}

/// [`history_without`] over the transcript of `session`; `None` if it has no
/// item of the thread.
fn rebuild_history(
    transcripts: &TranscriptStore,
    session: &SessionId,
    thread: Option<ThreadRef>,
    withheld: &[Range<u64>],
) -> SessionStoreResult<Option<Vec<TurnItem>>> {
    let open = || match transcripts.reader(session) {
        Ok(reader) => Ok(Some(reader)),
        Err(SessionStoreError::NotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    };
    let thread = match thread {
        Some(thread) => thread,
        None => {
            let Some(records) = open()? else {
                return Ok(None);
            };
            let Some(thread) = last_item_thread(records)? else {
                return Ok(None);
            };
            thread
        }
    };
    let Some(records) = open()? else {
        return Ok(None);
    };
    let (items, seen) = history_without(records, &thread, withheld)?;
    Ok((seen > 0).then_some(items))
}

/// The state store of a chat with [`ReleasedReads`]. Everything is passed on;
/// only the history of the chat is rebuilt from the transcript without what is
/// withheld.
pub(crate) struct ReleasedHistoryStore {
    inner: Arc<dyn StateStore>,
    reads: Arc<ReleasedReads>,
}

impl ReleasedHistoryStore {
    pub(crate) fn new(inner: Arc<dyn StateStore>, reads: Arc<ReleasedReads>) -> Self {
        Self { inner, reads }
    }
}

// Every method is passed on by hand: a forgotten one falls back to the default
// of the trait and loses data silently.
impl StateStore for ReleasedHistoryStore {
    fn record_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a AgentOrchestrationEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.record_agent_orchestration(sid, event)
    }

    fn load_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<AgentOrchestrationEvent>>> {
        self.inner.load_agent_orchestration(sid)
    }

    fn declare_internal_session<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.declare_internal_session(sid)
    }

    fn declare_core_replaced(&self, child: &SessionId) -> StateStoreResult<()> {
        self.inner.declare_core_replaced(child)
    }

    fn core_replaced(&self, child: &SessionId) -> bool {
        self.inner.core_replaced(child)
    }

    fn save_turn<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.save_turn(sid, item)
    }

    fn save_background_result<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        self.inner.save_background_result(sid, item)
    }

    fn begin_title_seed<'a>(
        &'a self,
        sid: &'a SessionId,
        turn: &'a TurnId,
        human: bool,
        preceding_users: usize,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        self.inner
            .begin_title_seed(sid, turn, human, preceding_users)
    }

    fn save_title_seed_item<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<Option<TitleSeedLocation>>> {
        self.inner.save_title_seed_item(sid, item)
    }

    fn attach_title_seed_user<'a>(
        &'a self,
        sid: &'a SessionId,
        turn: &'a TurnId,
        user: Option<TitleSeedLocation>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.attach_title_seed_user(sid, turn, user)
    }

    fn finish_title_seed<'a>(
        &'a self,
        sid: &'a SessionId,
        turn: &'a TurnId,
        completed: bool,
        assistant: Option<TitleSeedLocation>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner
            .finish_title_seed(sid, turn, completed, assistant)
    }

    fn committed_fork_head(&self, sid: &SessionId) -> StateStoreResult<Option<u64>> {
        self.inner.committed_fork_head(sid)
    }

    fn own_head_since(&self, sid: &SessionId, seen: u64) -> StateStoreResult<Option<u64>> {
        self.inner.own_head_since(sid, seen)
    }

    fn archive_journal_binding(&self, sid: &SessionId) -> Option<(PathBuf, ThreadRef)> {
        self.inner.archive_journal_binding(sid)
    }

    fn has_archived_child_info<'a>(
        &'a self,
        parent: &'a SessionId,
        child: &'a SessionId,
        id: &'a ItemId,
        expected_digest: ContentDigest,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        self.inner
            .has_archived_child_info(parent, child, id, expected_digest)
    }

    fn load_history<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>> {
        Box::pin(async move {
            if *sid != self.reads.session {
                self.reads.check_other_history(sid)?;
                return self.inner.load_history(sid).await;
            }
            // First the inner store: it keeps its own bookkeeping and errors.
            let history = self.inner.load_history(sid).await?;
            let withheld = self.reads.withheld();
            if withheld.is_empty() {
                return Ok(history);
            }
            let thread = self
                .inner
                .archive_journal_binding(sid)
                .map(|(_, thread)| thread);
            let transcripts = TranscriptStore::new(&self.reads.sessions_root);
            let session = sid.clone();
            let work = move || rebuild_history(&transcripts, &session, thread, &withheld);
            let rebuilt = match tokio::runtime::Handle::try_current() {
                Ok(runtime) => runtime.spawn_blocking(work).await.map_err(|_| {
                    StateStoreError::PoisonedMutex {
                        operation: "released_history",
                    }
                })??,
                Err(_) => work()?,
            };
            match rebuilt {
                Some(items) => {
                    let mut history = ConversationHistory::from_items(items);
                    repair_open_tool_calls(&mut history);
                    Ok(history)
                }
                None if history.is_empty() => Ok(history),
                // Never the unfiltered one.
                None => Err(SessionStoreError::CorruptRecord {
                    detail: "the transcript of a chat with released project knowledge is missing"
                        .to_owned(),
                }
                .into()),
            }
        })
    }

    fn save_history<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.save_history(sid, history)
    }

    fn save_history_with_rewind_boundary<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
        target: Option<&'a str>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner
            .save_history_with_rewind_boundary(sid, history, target)
    }

    fn save_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
        state: &'a SessionStateSnapshot,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.save_session_state(sid, state)
    }

    fn load_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Option<SessionStateSnapshot>>> {
        self.inner.load_session_state(sid)
    }

    fn record_usage<'a>(
        &'a self,
        sid: &'a SessionId,
        round: &'a UsageRound,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.record_usage(sid, round)
    }

    fn record_drift<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a harw_core::DriftEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.record_drift(sid, event)
    }

    fn record_skill_injection<'a>(
        &'a self,
        sid: &'a SessionId,
        record: &'a InjectionRecord,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.inner.record_skill_injection(sid, record)
    }

    fn load_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<InjectionRecord>>> {
        self.inner.load_skill_injections(sid)
    }

    fn load_active_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<InjectionRecord>>> {
        self.inner.load_active_skill_injections(sid)
    }
}

/// A model that answers only while every source in the visible history is still
/// released. An open chat is not rebuilt in place; its next call is refused.
pub(crate) struct ReleasedModelGate {
    inner: Arc<dyn ModelProvider>,
    reads: Arc<ReleasedReads>,
}

impl ReleasedModelGate {
    /// `model` unchanged without `reads`.
    pub(crate) fn wrap(
        model: Arc<dyn ModelProvider>,
        reads: Option<&Arc<ReleasedReads>>,
    ) -> Arc<dyn ModelProvider> {
        match reads {
            Some(reads) => Arc::new(Self {
                inner: model,
                reads: Arc::clone(reads),
            }),
            None => model,
        }
    }
}

impl ModelProvider for ReleasedModelGate {
    fn respond<'a>(&'a self, mut request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let refused = || ModelError::Refusal {
                detail: Some(
                    "a project whose released knowledge this chat used no longer releases it; \
                     open the chat again to continue without it"
                        .to_owned(),
                ),
            };
            let used = self.reads.used_sources();
            self.reads.check_sources(&used).map_err(|_| refused())?;
            if self.reads.used_sources() != used {
                return Err(refused());
            }
            // A live delta would bypass the completed-response check and
            // could already expose text, reasoning or tool fragments when
            // a release ends during inference. Use the existing per-round
            // delivery fallback for every release-bound assembly, including
            // a reader whose old sources were withheld on reopening.
            request.stream = None;
            let response = self.inner.respond(request).await;
            // Keep the exact pre-call release epochs, not just the current
            // set of projects. Regranting a release is not the old grant.
            // Check even on error: provider error details may contain data.
            self.reads.check_sources(&used).map_err(|_| refused())?;
            if self.reads.used_sources() != used {
                return Err(refused());
            }
            response
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }

    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }

    fn pacing_wait(&self) -> Option<std::time::Duration> {
        self.inner.pacing_wait()
    }

    fn active_model_limits(&self, session: &SessionId) -> Option<ActiveModelLimits> {
        self.inner.active_model_limits(session)
    }
}

/// Writers that keep summaries of a chat in the normal memory of the project.
/// They hear nothing while the chat is a reader.
pub(crate) struct UnlessReader<T: ?Sized> {
    inner: Arc<T>,
    reads: Arc<ReleasedReads>,
}

impl<T: ?Sized> UnlessReader<T> {
    pub(crate) fn new(inner: Arc<T>, reads: Arc<ReleasedReads>) -> Self {
        Self { inner, reads }
    }
}

impl CompactionObserver for UnlessReader<dyn CompactionObserver> {
    fn on_compacted(&self, session_id: &SessionId, outcome: &CompactionOutcome) {
        if !self.reads.is_reader() {
            self.inner.on_compacted(session_id, outcome);
        }
    }
}

impl ToolOutcomeObserver for UnlessReader<dyn ToolOutcomeObserver> {
    fn on_tool_outcome(&self, session_id: &SessionId, outcome: &ToolOutcome<'_>) {
        if !self.reads.is_reader() {
            self.inner.on_tool_outcome(session_id, outcome);
        }
    }

    fn on_turn_finished(&self, session_id: &SessionId) {
        if !self.reads.is_reader() {
            self.inner.on_turn_finished(session_id);
        }
    }

    fn on_user_message(&self, session_id: &SessionId, text: &str) {
        if !self.reads.is_reader() {
            self.inner.on_user_message(session_id, text);
        }
    }

    fn on_assistant_message(&self, session_id: &SessionId, text: &str) {
        if !self.reads.is_reader() {
            self.inner.on_assistant_message(session_id, text);
        }
    }
}

/// Passes every event to `first`, then to `second`.
pub(crate) struct BothOutcomes {
    pub(crate) first: Arc<dyn ToolOutcomeObserver>,
    pub(crate) second: Arc<dyn ToolOutcomeObserver>,
}

impl ToolOutcomeObserver for BothOutcomes {
    fn on_tool_outcome(&self, session_id: &SessionId, outcome: &ToolOutcome<'_>) {
        self.first.on_tool_outcome(session_id, outcome);
        self.second.on_tool_outcome(session_id, outcome);
    }

    fn on_turn_finished(&self, session_id: &SessionId) {
        self.first.on_turn_finished(session_id);
        self.second.on_turn_finished(session_id);
    }

    fn on_user_message(&self, session_id: &SessionId, text: &str) {
        self.first.on_user_message(session_id, text);
        self.second.on_user_message(session_id, text);
    }

    fn on_assistant_message(&self, session_id: &SessionId, text: &str) {
        self.first.on_assistant_message(session_id, text);
        self.second.on_assistant_message(session_id, text);
    }
}

/// A home with projects for the tests of this crate.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_home::UiaPrincipal;
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, PolicyChange, SessionInventory, activate_create,
        begin_create, begin_delete, prepare_create, select_source, update_policy,
    };

    /// Read switches of an isolated project.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct Reads {
        pub(crate) general: bool,
        pub(crate) unknown: bool,
        pub(crate) projects: bool,
    }

    /// `<tempdir>/user` with a Harwness home and project folders in it. The
    /// projects never lie directly in the tempdir, which discovery treats as a
    /// limit.
    pub(crate) struct World {
        _dir: tempfile::TempDir,
        user: PathBuf,
        pub(crate) home: PathBuf,
    }

    impl World {
        pub(crate) fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let user = std::fs::canonicalize(dir.path())?.join("user");
            let home = user.join(".harw");
            std::fs::create_dir_all(home.join("profiles/default"))?;
            Ok(Self {
                _dir: dir,
                user,
                home,
            })
        }

        pub(crate) fn folder(&self, name: &str) -> TestResult<PathBuf> {
            let folder = self.user.join(name);
            std::fs::create_dir_all(&folder)?;
            Ok(folder)
        }

        pub(crate) fn profile_dir(&self) -> PathBuf {
            self.home.join("profiles/default")
        }

        pub(crate) fn sessions(&self) -> PathBuf {
            self.profile_dir().join("sessions")
        }

        pub(crate) fn principal() -> TestResult<UiaPrincipal> {
            UiaPrincipal::profile_root("default").map_err(ctx("principal"))
        }

        pub(crate) fn request(
            &self,
            folder: &Path,
            session: SessionBinding,
        ) -> TestResult<MemoryRequest> {
            Ok(MemoryRequest {
                home: self.home.clone(),
                principal: Self::principal()?,
                part_base: self.profile_dir(),
                cwd: folder.to_path_buf(),
                project: harw_home::discover_project(folder, &[]).map_err(ctx("discover"))?,
                session,
            })
        }

        /// An active isolated project in `folder`, still without `part.v1`.
        pub(crate) fn isolate(&self, folder: &Path, reads: Reads) -> TestResult<ProjectRecord> {
            let request = CreateIsolated {
                folder: folder.to_path_buf(),
                name: "Garden".to_owned(),
                request_id: harw_home::project_key(folder),
                principal: Self::principal()?,
                read_general: reads.general,
                include_unknown_origin: reads.unknown,
                read_projects: reads.projects,
                released: false,
                part_base: self.profile_dir(),
            };
            let record = begin_create(
                &self.home,
                &request,
                &SessionInventory::complete(Vec::new()),
            )
            .map_err(ctx("begin create"))?;
            let Some(PendingOperation::Create { operation, .. }) = &record.pending else {
                return Err(TestError::Missing("open creation"));
            };
            prepare_create(&self.home, &record.id, operation).map_err(ctx("prepare create"))?;
            activate_create(&self.home, &record.id, operation).map_err(ctx("activate create"))
        }

        /// The opened context of a new session in `folder`.
        pub(crate) fn open(&self, folder: &Path) -> TestResult<Arc<ResolvedHomeContext>> {
            let request = self.request(folder, SessionBinding::New)?;
            Ok(Arc::new(open_home_context(&request, "default")?))
        }

        /// An isolated project named `name` and its opened context.
        pub(crate) fn isolated(
            &self,
            name: &str,
            reads: Reads,
        ) -> TestResult<(ProjectRecord, Arc<ResolvedHomeContext>)> {
            let folder = self.folder(name)?;
            let record = self.isolate(&folder, reads)?;
            Ok((record, self.open(&folder)?))
        }

        pub(crate) fn delete(&self, record: &ProjectRecord) -> TestResult {
            begin_delete(
                &self.home,
                &record.id,
                &Self::principal()?,
                record.revision,
                &record.name,
                false,
            )
            .map(|_| ())
            .map_err(ctx("begin delete"))
        }

        pub(crate) fn withdraw_general(&self, record: &ProjectRecord) -> TestResult {
            let change = PolicyChange {
                read_general: Some(false),
                ..PolicyChange::default()
            };
            update_policy(
                &self.home,
                &record.id,
                &Self::principal()?,
                record.revision,
                change,
            )
            .map(|_| ())
            .map_err(ctx("update policy"))
        }

        /// An isolated project named `name` with a stored part, released to
        /// `principal`.
        pub(crate) fn released(
            &self,
            name: &str,
            principal: &UiaPrincipal,
        ) -> TestResult<ProjectRecord> {
            let record = self.isolate(&self.folder(name)?, Reads::default())?;
            ProjectPartStore::new(project_parts_dir(&self.profile_dir()))
                .create(
                    &harw_memory::PartId::parse(record.part_id(principal).as_str())
                        .map_err(ctx("part id"))?,
                    &harw_memory::ProjectId::parse(record.id.as_str())
                        .map_err(ctx("project id"))?,
                )
                .map_err(ctx("create part"))?;
            self.set_released(&record, principal, true)
        }

        pub(crate) fn set_released(
            &self,
            record: &ProjectRecord,
            principal: &UiaPrincipal,
            released: bool,
        ) -> TestResult<ProjectRecord> {
            let change = PolicyChange {
                released: Some(released),
                ..PolicyChange::default()
            };
            update_policy(&self.home, &record.id, principal, record.revision, change)
                .map_err(ctx("change release"))
        }

        /// The folder of the ordinary project `name`, which selects `sources`.
        pub(crate) fn reader(
            &self,
            name: &str,
            principal: &UiaPrincipal,
            sources: &[&ProjectRecord],
        ) -> TestResult<PathBuf> {
            let folder = self.folder(name)?;
            let mut record =
                register_ordinary(&self.home, &folder, name).map_err(ctx("register ordinary"))?;
            for source in sources {
                record = select_source(
                    &self.home,
                    &record.id,
                    principal,
                    record.revision,
                    &source.id,
                )
                .map_err(ctx("select source"))?;
            }
            Ok(folder)
        }

        /// Appends a record, so that `session` has a transcript.
        pub(crate) fn start_chat(&self, session: &SessionId) -> TestResult {
            let transcripts = TranscriptStore::new(&self.sessions());
            let sequence = transcript_head(&transcripts, session)?;
            transcripts
                .append(&TranscriptRecord::new(
                    session.clone(),
                    ThreadRef::from_str("cli:test"),
                    sequence,
                    jiff::Timestamp::now(),
                    RecordKind::Lifecycle,
                    serde_json::json!({ "event": "opened" }),
                ))
                .map_err(ctx("append record"))
        }

        /// The watched chat `session` in `folder`, as an assembly opens it.
        pub(crate) fn reads(
            &self,
            folder: &Path,
            session: &SessionId,
        ) -> TestResult<Arc<ReleasedReads>> {
            ReleasedReads::open(&self.open(folder)?, &self.sessions(), session)?
                .ok_or(TestError::Missing("released reads"))
        }

        /// Admits every source `reads` may use.
        pub(crate) fn admit_all(reads: &ReleasedReads) -> TestResult {
            for source in &reads.context.memory.reads().sources {
                reads
                    .admit(reads.session.as_str(), source)
                    .map_err(TestError::Unexpected)?;
            }
            Ok(())
        }

        pub(crate) fn damage_registry(&self) -> TestResult {
            let path = harw_home::project_registry_path(&self.home);
            Ok(std::fs::write(path, "not a registry")?)
        }
    }

    /// The part directory of an isolated context.
    pub(crate) fn part_root(context: &ResolvedHomeContext) -> TestResult<PathBuf> {
        let layout = context.memory.part_layout();
        Ok(layout.ok_or(TestError::Missing("isolated part"))?.root)
    }

    /// Relative paths and contents of all files below `root`, sorted.
    pub(crate) fn files(root: &Path) -> TestResult<Vec<(PathBuf, Vec<u8>)>> {
        let mut found = Vec::new();
        let mut open = vec![root.to_path_buf()];
        while let Some(directory) = open.pop() {
            for entry in std::fs::read_dir(&directory)? {
                let path = entry?.path();
                if path.is_dir() {
                    open.push(path);
                } else {
                    let shown = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                    found.push((shown, std::fs::read(&path)?));
                }
            }
        }
        found.sort();
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{Reads, World, files, part_root};
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_home::ProjectHome;
    use harw_memory::FactType;
    use time::OffsetDateTime;

    fn append(root: &Path, session: &SessionId) -> TestResult {
        let record = TranscriptRecord::new(
            session.clone(),
            ThreadRef::from_str("cli:test"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Lifecycle,
            serde_json::json!({ "event": "opened" }),
        );
        TranscriptStore::new(root)
            .append(&record)
            .map_err(ctx("append record"))?;
        Ok(())
    }

    fn fact(name: &str, body: &str) -> Fact {
        Fact {
            name: name.to_owned(),
            description: "tomato".to_owned(),
            fact_type: FactType::Decision,
            scope: FactScope::Global,
            created: OffsetDateTime::UNIX_EPOCH,
            updated: OffsetDateTime::UNIX_EPOCH,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: body.to_owned(),
        }
    }

    #[test]
    fn an_isolated_project_gets_its_part_and_nothing_in_its_folder() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("garden")?;
        world.isolate(&folder, Reads::default())?;
        // The marker of the creation is the only thing Harwness keeps there.
        let before = files(&folder)?;

        let context = world.open(&folder)?;
        let part = part_root(&context)?;
        assert!(part.starts_with(harw_home::project_parts_dir(&world.profile_dir())));
        assert_eq!(context.memory.write_root(), Some(part.as_path()));
        assert_eq!(context.project_home.dir, part);
        for entry in ["part.v1", "memories", "plans", "goals", "state"] {
            assert!(part.join(entry).exists(), "{entry} is missing");
        }
        assert!(!folder.join(".harw/memories").exists());

        let again = world.open(&folder)?;
        assert_eq!(part_root(&again)?, part);
        assert_eq!(files(&folder)?, before);
        Ok(())
    }

    #[test]
    fn a_part_with_content_but_without_a_record_is_refused_without_its_name() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("garden")?;
        world.isolate(&folder, Reads::default())?;
        let request = world.request(&folder, SessionBinding::New)?;
        let context = resolve_home_context(&request, "default")?;
        let part = part_root(&context)?;
        std::fs::create_dir_all(part.join("memories"))?;

        let Err(error) = open_home_context(&request, "default") else {
            return Err(TestError::Missing("refusal of the damaged part"));
        };
        assert!(matches!(error, RuntimeError::Store { .. }));
        let name = context
            .memory
            .part()
            .ok_or(TestError::Missing("part"))?
            .as_str();
        assert!(!error.to_string().contains(name));
        assert!(!part.join("part.v1").exists());
        assert!(open_tier_store(&context, &world.home.join("tier")).is_none());
        assert!(!part.join("tier").exists());
        Ok(())
    }

    #[test]
    fn an_ordinary_project_keeps_its_paths_and_gets_a_record() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("plain")?;
        let request = world.request(&folder, SessionBinding::New)?;
        let unregistered = resolve_home_context(&request, "default")?;
        assert_eq!(write_origin(&unregistered), EntryOrigin::Unknown);
        assert!(!folder.join(".harw").exists(), "resolving writes nothing");

        let context = world.open(&folder)?;
        assert_eq!(context.memory.state(), ProjectMemoryState::Ordinary);
        assert_eq!(context.project_home, ProjectHome::at(&request.project));
        assert_eq!(
            context.memory.write_root(),
            Some(folder.join(".harw").as_path())
        );
        assert!(folder.join(".harw/memories").is_dir());
        let knowledge = knowledge_store(&context).ok_or(TestError::Missing("knowledge"))?;
        assert_eq!(
            knowledge.root(),
            harw_home::knowledge_dir(&world.profile_dir())
        );
        assert_eq!(job_store_root(&context), Some(world.profile_dir()));
        assert!(ledger_matches(&context, &JobStore::new(&world.profile_dir())));
        assert!(!ledger_matches(
            &context,
            &JobStore::new(Path::new("/nonexistent/jobs"))
        ));

        let origin = write_origin(&context);
        let EntryOrigin::Project(project) = &origin else {
            return Err(TestError::Missing("project origin"));
        };
        assert_eq!(
            fact_label(&origin).map(|label| label.as_source()),
            Some(format!("project:{project}"))
        );
        assert_eq!(
            knowledge.write_origin().label(),
            Some(format!("project:{project}"))
        );
        Ok(())
    }

    #[test]
    fn an_isolated_project_uses_only_its_own_stores() -> TestResult {
        let world = World::new()?;
        let (_, context) = world.isolated("garden", Reads::default())?;
        let part = part_root(&context)?;

        let knowledge = knowledge_store(&context).ok_or(TestError::Missing("knowledge"))?;
        assert_eq!(knowledge.root(), part.join("knowledge"));
        assert!(knowledge_matches(&context, &knowledge));
        let foreign = KnowledgeStore::new(&harw_home::knowledge_dir(&world.profile_dir()));
        assert!(!knowledge_matches(&context, &foreign));

        assert_eq!(job_store_root(&context), Some(part.clone()));
        assert!(ledger_matches(&context, &JobStore::new(&part)));
        assert!(!ledger_matches(&context, &JobStore::new(&part.join("knowledge"))));
        assert!(!ledger_matches(
            &context,
            &JobStore::new(&world.profile_dir())
        ));

        let ordinary_tier = world.profile_dir().join("agents/uia/memory");
        assert!(open_tier_store(&context, &ordinary_tier).is_some());
        assert!(part.join("tier").is_dir());
        assert!(!ordinary_tier.exists());
        Ok(())
    }

    #[test]
    fn a_damaged_registry_leaves_the_turn_but_no_memory() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("plain")?;
        world.damage_registry()?;
        let context = world.open(&folder)?;

        assert!(context.memory.allows_turn());
        assert_eq!(context.memory.write_root(), None);
        assert!(knowledge_store(&context).is_none());
        assert!(open_tier_store(&context, &world.home.join("tier")).is_none());
        assert_eq!(job_store_root(&context), Some(world.profile_dir()));
        assert_eq!(write_origin(&context), EntryOrigin::Unknown);
        assert!(recheck(&context).is_err());
        assert!(!may_write(Some(&context), "test"));
        assert!(may_write(None, "test"));
        assert!(!folder.join(".harw").exists());
        Ok(())
    }

    #[test]
    fn the_home_directory_of_the_user_is_general() -> TestResult {
        let world = World::new()?;
        let Some(user) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .and_then(|home| std::fs::canonicalize(home).ok())
        else {
            return Ok(());
        };
        let mut request = world.request(&world.folder("plain")?, SessionBinding::New)?;
        request.cwd.clone_from(&user);
        request.project.root.clone_from(&user);
        request.project.trust_key.clone_from(&user);
        let context = resolve_home_context(&request, "default")?;
        assert_eq!(write_origin(&context), EntryOrigin::General);
        assert_eq!(
            fact_label(&EntryOrigin::General),
            Some(OriginLabel::General)
        );
        assert_eq!(
            knowledge_origin(&EntryOrigin::General),
            KnowledgeOrigin::General
        );
        assert_eq!(name_to_register(&request, &context.memory), None);
        Ok(())
    }

    #[test]
    fn a_session_binds_once_and_the_binding_is_read_back() -> TestResult {
        let world = World::new()?;
        let (_, context) = world.isolated("garden", Reads::default())?;
        let sessions = world.sessions();
        let session = SessionId::from_str("bound");
        assert_eq!(session_binding(&sessions, &session), SessionBinding::New);

        bind_new_session(&context, &sessions, &session)?;
        bind_new_session(&context, &sessions, &session)?;
        append(&sessions, &session)?;
        let part = context.memory.part().ok_or(TestError::Missing("part"))?;
        assert_eq!(
            session_binding(&sessions, &session),
            SessionBinding::Part(part.clone())
        );
        let bound = bound_part(&context.memory)?.ok_or(TestError::Missing("bound part"))?;
        let listed = || -> TestResult<Vec<String>> {
            let record = bound.store.load(&bound.part).map_err(ctx("load part"))?;
            let record = record.ok_or(TestError::Missing("part record"))?;
            Ok(record.bound_sessions().iter().cloned().collect())
        };
        assert_eq!(listed()?, ["bound"]);

        let ordinary = SessionId::from_str("ordinary");
        append(&sessions, &ordinary)?;
        assert_eq!(
            session_binding(&sessions, &ordinary),
            SessionBinding::Ordinary
        );
        assert!(bind_new_session(&context, &sessions, &ordinary).is_err());
        assert_eq!(listed()?, ["bound"], "a refused session is not listed");

        std::fs::write(
            sessions.join(".isolated/routes/bound.route.json"),
            "not a route",
        )?;
        assert_eq!(
            session_binding(&sessions, &session),
            SessionBinding::Unverifiable
        );
        assert!(bind_new_session(&context, &sessions, &session).is_err());
        Ok(())
    }

    #[test]
    fn binding_is_a_no_op_for_an_ordinary_project() -> TestResult {
        let world = World::new()?;
        let context = world.open(&world.folder("plain")?)?;
        let session = SessionId::from_str("ordinary");
        bind_new_session(&context, &world.sessions(), &session)?;
        assert!(!world.sessions().exists());
        Ok(())
    }

    #[test]
    fn filters_follow_every_combination_of_the_switches() -> TestResult {
        let world = World::new()?;
        let cases = [
            (false, false, false),
            (false, false, true),
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (true, true, true),
        ];
        for (index, (general, unknown, projects)) in cases.into_iter().enumerate() {
            let reads = Reads {
                general,
                unknown,
                projects,
            };
            let (record, context) = world.isolated(&format!("garden-{index}"), reads)?;
            let memory = &context.memory;
            let id = harw_memory::ProjectId::parse(record.id.as_str()).map_err(ctx("id"))?;

            assert_eq!(allows_fact_origin(memory, &Origin::General), general);
            assert_eq!(allows_fact_origin(memory, &Origin::Unknown), unknown);
            for origin in [Origin::Project(None), Origin::Project(Some(id))] {
                assert_eq!(allows_fact_origin(memory, &origin), projects);
            }

            let filter = knowledge_filter(memory);
            let project = knowledge_origin(&EntryOrigin::Project(record.id.clone()));
            assert!(!project.is_unknown());
            assert_eq!(filter.allows(&KnowledgeOrigin::General), general);
            assert_eq!(filter.allows(&KnowledgeOrigin::Unknown), unknown);
            assert_eq!(filter.allows(&project), projects);
        }

        // Unknown entries alone are never enough, whatever a grant says.
        let (_, context) = world.isolated(
            "narrowed",
            Reads {
                general: true,
                unknown: true,
                projects: false,
            },
        )?;
        let narrowed = context.memory.narrowed(&harw_home::ReadGrant {
            include_unknown_origin: true,
            ..harw_home::ReadGrant::default()
        });
        assert!(!allows_fact_origin(&narrowed, &Origin::Unknown));
        assert!(!knowledge_filter(&narrowed).unknown);
        Ok(())
    }

    #[test]
    fn shared_facts_are_filtered_before_the_limit_and_never_changed() -> TestResult {
        let world = World::new()?;
        let profile = world.profile_dir().join("memories");
        let store = |label: Option<OriginLabel>| -> TestResult<FactStore> {
            let store = FactStore::open(&profile, FactScope::Global).map_err(ctx("open facts"))?;
            Ok(match label {
                Some(label) => store.with_origin(label),
                None => store,
            })
        };
        // The hidden facts match better and would fill the limit.
        for index in 0..3 {
            let hidden = fact(&format!("tomato-{index}"), "tomato tomato");
            store(None)?.write(&hidden).map_err(ctx("write unknown"))?;
        }
        store(Some(OriginLabel::General))?
            .write(&fact("visible", "nothing"))
            .map_err(ctx("write general"))?;
        let before = files(&profile)?;

        let general = Reads {
            general: true,
            ..Reads::default()
        };
        let (record, context) = world.isolated("garden", general)?;
        let reader = SharedFactReader::open(&context).ok_or(TestError::Missing("reader"))?;
        let names =
            |facts: Vec<Fact>| -> Vec<String> { facts.into_iter().map(|fact| fact.name).collect() };
        assert_eq!(names(reader.search(&["tomato"], 1)), ["visible"]);
        assert_eq!(names(reader.list()), ["visible"]);
        assert_eq!(files(&profile)?, before);

        world.withdraw_general(&record)?;
        assert!(reader.search(&["tomato"], 1).is_empty());
        assert!(reader.list().is_empty());

        let (_, closed) = world.isolated("closed", Reads::default())?;
        assert!(SharedFactReader::open(&closed).is_none());
        Ok(())
    }

    fn chat() -> SessionId {
        SessionId::from_str("chat")
    }

    fn message(user: bool, id: &str) -> TurnItem {
        let id = ItemId::from_str(id);
        if user {
            TurnItem::UserMessage(harw_protocol::items::UserMessageItem {
                files: Vec::new(),
                file_context: String::new(),
                id,
                content: Vec::new(),
            })
        } else {
            TurnItem::AssistantMessage(harw_protocol::items::AssistantMessageItem {
                id,
                content: Vec::new(),
                phase: None,
            })
        }
    }

    fn ids(items: &[TurnItem]) -> Vec<String> {
        items
            .iter()
            .map(|item| item.id().as_str().to_owned())
            .collect()
    }

    fn withheld(reads: &ReleasedReads) -> Vec<(u64, u64)> {
        reads
            .withheld()
            .into_iter()
            .map(|range| (range.start, range.end))
            .collect()
    }

    fn state_store(world: &World) -> Arc<dyn StateStore> {
        Arc::new(harw_core::TranscriptStateStore::new(
            TranscriptStore::new(&world.sessions()),
            |_| ThreadRef::from_str("cli:test"),
        ))
    }

    #[test]
    fn a_project_without_released_sources_is_not_watched() -> TestResult {
        let world = World::new()?;
        let folder = world.reader("shop", &World::principal()?, &[])?;
        world.start_chat(&chat())?;
        let context = world.open(&folder)?;
        assert!(ReleasedReads::open(&context, &world.sessions(), &chat())?.is_none());
        assert!(!has_released_reads(&world.profile_dir(), None, &chat())?);
        assert!(!world.profile_dir().join("state/released-reads").exists());
        Ok(())
    }

    #[test]
    fn the_first_delivery_is_recorded_and_ends_with_the_release() -> TestResult {
        let world = World::new()?;
        let principal = World::principal()?;
        let source = world.released("garden", &principal)?;
        let folder = world.reader("shop", &principal, &[&source])?;

        // Without a transcript the history could not be rebuilt later.
        let reads = world.reads(&folder, &chat())?;
        assert!(World::admit_all(&reads).is_err());
        assert!(!reads.is_reader());
        world.start_chat(&chat())?;

        let offered = reads.context.memory.reads().sources.clone();
        let [released] = offered.as_slice() else {
            return Err(TestError::Missing("one released source"));
        };
        assert!(reads.admit("another", released).is_err());
        let child = SessionId::from_str("child");
        reads
            .announce_child(&child)
            .map_err(TestError::Unexpected)?;
        assert!(!has_released_reads(&world.profile_dir(), None, &child)?);
        assert!(reads.learning_area().is_none());

        World::admit_all(&reads)?;
        World::admit_all(&reads)?;
        assert!(reads.is_reader() && reads.check().is_ok() && reads.withheld().is_empty());
        for session in [&chat(), &child] {
            assert!(has_released_reads(&world.profile_dir(), None, session)?);
        }
        assert!(reads.learning_area().is_some_and(|area| area.is_absolute()));
        assert_eq!(reads.learned_in().as_deref(), Some("Garden"));
        let reader = |session: &SessionId| {
            released_reader(&world.home, &world.profile_dir(), session)
                .map(|found| (found.reading.name, found.source.id))
        };
        assert_eq!(
            reader(&chat()),
            Some(("shop".to_owned(), source.id.clone()))
        );
        assert!(reader(&SessionId::from_str("new")).is_none());

        world.start_chat(&chat())?;
        let ended = world.set_released(&source, &principal, false)?;
        assert!(reads.check().is_err());
        assert!(reads.learning_area().is_none() && reads.learned_in().is_none());
        assert!(reader(&chat()).is_none());
        // The history of a child cannot be filtered, so it stays closed.
        assert!(reads.check_other_history(&child).is_err());
        assert!(
            reads
                .check_other_history(&SessionId::from_str("new"))
                .is_ok()
        );

        let reads = world.reads(&folder, &chat())?;
        assert_eq!(withheld(&reads), [(1, 2)]);
        assert!(reads.is_reader() && reads.check().is_ok() && reads.learning_area().is_none());

        // A new release is a new interval; the old one stays withheld.
        world.set_released(&ended, &principal, true)?;
        world.reader("shop", &principal, &[&source])?;
        let reads = world.reads(&folder, &chat())?;
        World::admit_all(&reads)?;
        assert_eq!(withheld(&reads), [(1, 2)]);
        assert!(reads.learning_area().is_some());
        Ok(())
    }

    #[test]
    fn a_chat_with_several_sources_learns_nowhere() -> TestResult {
        let world = World::new()?;
        let principal = World::principal()?;
        let sources = [
            world.released("garden", &principal)?,
            world.released("cellar", &principal)?,
        ];
        let folder = world.reader("shop", &principal, &[&sources[0], &sources[1]])?;
        world.start_chat(&chat())?;
        let reads = world.reads(&folder, &chat())?;
        World::admit_all(&reads)?;
        assert!(reads.is_reader() && reads.check().is_ok());
        assert!(reads.learning_area().is_none() && reads.learned_in().is_none());
        assert!(released_reader(&world.home, &world.profile_dir(), &chat()).is_none());
        Ok(())
    }

    #[test]
    fn a_reader_without_a_ledger_starts_empty_and_a_damaged_one_is_refused() -> TestResult {
        let world = World::new()?;
        let principal = World::principal()?;
        let source = world.released("garden", &principal)?;
        let folder = world.reader("shop", &principal, &[&source])?;
        world.start_chat(&chat())?;
        World::admit_all(&*world.reads(&folder, &chat())?)?;
        let path = ledger_path(&world.profile_dir(), None, &chat());
        assert!(path.is_file());

        std::fs::remove_file(&path)?;
        assert_eq!(withheld(&*world.reads(&folder, &chat())?), [(0, 1)]);
        assert!(path.is_file());

        let mut beyond = ReadLedger::new(&chat(), 9);
        for damaged in [
            serde_json::to_vec(&beyond).map_err(ctx("encode"))?,
            b"{}".to_vec(),
        ] {
            std::fs::write(&path, &damaged)?;
            assert!(world.reads(&folder, &chat()).is_err());
            assert_eq!(std::fs::read(&path)?, damaged);
        }
        beyond.withheld_before = 0;
        beyond.session = "another".to_owned();
        std::fs::write(&path, serde_json::to_vec(&beyond).map_err(ctx("encode"))?)?;
        assert!(world.reads(&folder, &chat()).is_err());
        Ok(())
    }

    #[test]
    fn the_ledger_goes_only_with_its_own_chat() -> TestResult {
        use std::os::unix::fs::symlink;

        let world = World::new()?;
        let profile = world.profile_dir();
        // Nothing was ever recorded in this profile.
        remove_released_reads(&profile, &chat())?;
        assert!(!profile.join("state/released-reads").exists());

        let principal = World::principal()?;
        let source = world.released("garden", &principal)?;
        let folder = world.reader("shop", &principal, &[&source])?;
        world.start_chat(&chat())?;
        World::admit_all(&*world.reads(&folder, &chat())?)?;
        let path = ledger_path(&profile, None, &chat());
        let other = ledger_path(&profile, None, &SessionId::from_str("other"));
        std::fs::copy(&path, &other)?;
        let kept = std::fs::read(&other)?;

        for _ in 0..2 {
            remove_released_reads(&profile, &chat())?;
            assert!(!path.exists());
            assert_eq!(std::fs::read(&other)?, kept);
        }
        // The part still knows its reader.
        assert!(has_released_reads(&profile, None, &chat())?);

        std::fs::write(&path, b"{}")?;
        remove_released_reads(&profile, &chat())?;
        assert!(!path.exists());

        // An id with a separator names no entry of the directory.
        let outside = profile.join("state/outside.json");
        std::fs::write(&outside, b"kept")?;
        assert!(remove_released_reads(&profile, &SessionId::from_str("../outside")).is_err());
        assert_eq!(std::fs::read(&outside)?, b"kept");

        symlink(&other, &path)?;
        assert!(remove_released_reads(&profile, &chat()).is_err());
        assert!(std::fs::symlink_metadata(&path)?.is_symlink());
        assert_eq!(std::fs::read(&other)?, kept);
        std::fs::remove_file(&path)?;

        let directory = profile.join("state/released-reads");
        let elsewhere = profile.join("elsewhere");
        std::fs::rename(&directory, &elsewhere)?;
        std::fs::write(elsewhere.join("chat.json"), &kept)?;
        symlink(&elsewhere, &directory)?;
        assert!(remove_released_reads(&profile, &chat()).is_err());
        assert_eq!(std::fs::read(elsewhere.join("chat.json"))?, kept);
        Ok(())
    }

    #[test]
    fn a_reader_of_one_part_is_found_there_only() -> TestResult {
        let world = World::new()?;
        let profile = world.profile_dir();
        let principal = World::principal()?;
        let garden = world.released("garden", &principal)?;
        let cellar = world.released("cellar", &principal)?;
        let (read, unread) = (garden.part_id(&principal), cellar.part_id(&principal));
        let folder = world.reader("shop", &principal, &[&garden, &cellar])?;
        world.start_chat(&chat())?;
        let reads = world.reads(&folder, &chat())?;
        let child = SessionId::from_str("child");
        reads
            .announce_child(&child)
            .map_err(TestError::Unexpected)?;
        let sources = reads.context.memory.reads().sources.clone();
        let source = sources
            .iter()
            .find(|source| source.part == read)
            .ok_or(TestError::Missing("released source"))?;
        reads
            .admit(chat().as_str(), source)
            .map_err(TestError::Unexpected)?;

        let found = |session: &SessionId, part| reads_released_part(&profile, None, session, part);
        for session in [&chat(), &child] {
            assert!(found(session, &read)?);
            assert!(!found(session, &unread)?);
        }
        assert!(!found(&SessionId::from_str("new"), &read)?);

        // The ledger alone is enough; the list of readers may lack the chat.
        let noted = SessionId::from_str("noted");
        let mut ledger = ReadLedger::new(&noted, 0);
        ledger.entries.push(ReadEntry {
            project: source.project.clone(),
            part: read.clone(),
            epoch: source.epoch,
            from: 0,
            until: Some(1),
        });
        write_ledger(&ledger_path(&profile, None, &noted), &ledger)?;
        assert!(found(&noted, &read)?);
        assert!(!found(&noted, &unread)?);

        // An ended release does not make the chat forget.
        world.start_chat(&chat())?;
        world.set_released(&garden, &principal, false)?;
        assert!(world.reads(&folder, &chat())?.is_reader());
        assert!(found(&chat(), &read)?);

        // A damaged part matters only to a question about itself.
        let damaged = project_parts_dir(&profile).join(unread.as_str());
        std::fs::write(damaged.join("part.v1"), b"{}")?;
        assert!(found(&child, &read)?);
        assert!(found(&child, &unread).is_err());

        std::fs::write(ledger_path(&profile, None, &chat()), b"{}")?;
        assert!(found(&chat(), &read).is_err());
        Ok(())
    }

    #[test]
    fn the_rebuilt_history_leaves_out_what_is_withheld() -> TestResult {
        let thread = ThreadRef::from_str("cli:test");
        let other = ThreadRef::from_str("cli:other");
        let replaced =
            |count: u64| serde_json::json!({ "marker": "history_replaced", "item_count": count });
        let item = |user: bool, id: &str| {
            serde_json::to_value(message(user, id)).map_err(ctx("encode item"))
        };
        let records = [
            (RecordKind::Item, item(true, "q1")?),
            (RecordKind::Item, item(false, "a1")?),
            (RecordKind::Item, item(true, "q2")?),
            // The source is delivered during the second turn.
            (RecordKind::Item, item(false, "a2")?),
            (RecordKind::Item, item(false, "summary")?),
            (RecordKind::Lifecycle, replaced(1)),
            (RecordKind::Item, item(true, "q3")?),
            // Afterwards the chat goes on.
            (RecordKind::Item, item(true, "q4")?),
            (RecordKind::Item, item(false, "a4")?),
        ];
        let rebuild =
            |withheld: Range<u64>, extra: Option<serde_json::Value>| {
                let extra = extra.map(|payload| (RecordKind::Lifecycle, payload));
                let records = records.iter().cloned().chain(extra).zip(0..).map(
                    |((kind, payload), sequence)| {
                        Ok(TranscriptRecord::new(
                            chat(),
                            thread.clone(),
                            sequence,
                            jiff::Timestamp::now(),
                            kind,
                            payload,
                        ))
                    },
                );
                history_without(records, &thread, std::slice::from_ref(&withheld))
                    .map(|(items, seen)| (ids(&items), seen))
                    .map_err(ctx("rebuild"))
            };
        assert_eq!(rebuild(0..0, None)?.0, ["summary", "q3", "q4", "a4"]);
        assert_eq!(rebuild(3..7, None)?.0, ["q1", "a1", "q4", "a4"]);
        // A replacement after the interval counts again.
        assert_eq!(rebuild(3..7, Some(replaced(1)))?.0, ["a4"]);
        // Everything withheld is not the same as nothing recorded.
        assert_eq!(rebuild(0..9, None)?, (Vec::new(), 8));
        let foreign = history_without(
            [Ok(TranscriptRecord::new(
                chat(),
                other,
                0,
                jiff::Timestamp::now(),
                RecordKind::Item,
                item(true, "q1")?,
            ))],
            &thread,
            &[],
        )
        .map_err(ctx("rebuild"))?;
        assert_eq!((foreign.0.len(), foreign.1), (0, 0));
        Ok(())
    }

    #[tokio::test]
    async fn released_model_return_is_fenced_across_inference_and_regrant() -> TestResult {
        use harw_core::{ModelResponse, ModelStreamEvent, StreamSink};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DuringResponse<F>(F);
        impl<F: Fn() -> Result<(), ModelError> + Send + Sync> ModelProvider for DuringResponse<F> {
            fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
                Box::pin(async move {
                    if let Some(sink) = request.stream {
                        sink.emit(ModelStreamEvent::TextDelta("fixture delta".into()));
                    }
                    (self.0)()?;
                    Ok(ModelResponse::text("fixture answer"))
                })
            }
        }

        for regrant in [false, true] {
            let world = Arc::new(World::new()?);
            let principal = World::principal()?;
            let source = world.released("garden", &principal)?;
            let folder = world.reader("shop", &principal, &[&source])?;
            let inner = state_store(&world);
            inner.save_turn(&chat(), &message(true, "q"))
                .await.map_err(ctx("save turn"))?;
            let reads = world.reads(&folder, &chat())?;
            World::admit_all(&reads)?;
            let deltas = Arc::new(AtomicUsize::new(0));
            let request = || {
                let deltas = Arc::clone(&deltas);
                ModelRequest::new(
                    harw_extension_api::LoadedInstructions::default(), Vec::new(),
                    ConversationHistory::from_items(Vec::new()), Vec::new(),
                ).with_stream_sink(StreamSink::new(move |_| {
                    deltas.fetch_add(1, Ordering::Relaxed);
                }))
            };

            let stable = ReleasedModelGate::wrap(
                Arc::new(DuringResponse(|| Ok(()))), Some(&reads));
            let result = stable.respond(request()).await.map_err(ctx("stable response"))?;
            assert_eq!(result.message.as_deref(), Some("fixture answer"));
            assert_eq!(deltas.load(Ordering::Relaxed), 0);

            let changed = ReleasedModelGate::wrap(Arc::new(DuringResponse(move || {
                let withdrawn = world.set_released(&source, &principal, false)
                    .map_err(|e| ModelError::RequestFailed(e.to_string()))?;
                if regrant {
                    world.set_released(&withdrawn, &principal, true)
                        .map_err(|e| ModelError::RequestFailed(e.to_string()))?;
                }
                Ok(())
            })), Some(&reads));
            assert!(matches!(changed.respond(request()).await,
                Err(ModelError::Refusal { detail: Some(_) })));
            assert_eq!(deltas.load(Ordering::Relaxed), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_store_and_the_model_follow_the_release() -> TestResult {
        let world = World::new()?;
        let principal = World::principal()?;
        let source = world.released("garden", &principal)?;
        let folder = world.reader("shop", &principal, &[&source])?;
        let inner = state_store(&world);
        for item in [
            message(true, "q1"),
            message(false, "a1"),
            message(true, "q2"),
        ] {
            inner
                .save_turn(&chat(), &item)
                .await
                .map_err(ctx("save turn"))?;
        }
        let reads = world.reads(&folder, &chat())?;
        let model = harw_core::testing::RecordingModelProvider::new();
        let gate = |reads: &Arc<ReleasedReads>| {
            ReleasedModelGate::wrap(Arc::new(model.clone()), Some(reads))
        };
        let request = || {
            ModelRequest::new(
                harw_extension_api::LoadedInstructions::default(),
                Vec::new(),
                ConversationHistory::from_items(Vec::new()),
                Vec::new(),
            )
        };
        assert!(gate(&reads).respond(request()).await.is_ok());
        World::admit_all(&reads)?;
        assert!(gate(&reads).respond(request()).await.is_ok());
        inner
            .save_turn(&chat(), &message(false, "a2"))
            .await
            .map_err(ctx("save turn"))?;

        world.set_released(&source, &principal, false)?;
        assert!(matches!(
            gate(&reads).respond(request()).await,
            Err(ModelError::Refusal { detail: Some(_) })
        ));
        assert_eq!(model.recorded().len(), 2);

        let reads = world.reads(&folder, &chat())?;
        assert!(gate(&reads).respond(request()).await.is_ok());
        let store = ReleasedHistoryStore::new(state_store(&world), Arc::clone(&reads));
        assert_eq!(
            store
                .archive_journal_binding(&chat())
                .map(|(_, thread)| thread),
            Some(ThreadRef::from_str("cli:test"))
        );
        let history = store
            .load_history(&chat())
            .await
            .map_err(ctx("load history"))?;
        assert_eq!(ids(history.items()), ["q1", "a1"]);
        Ok(())
    }
}
