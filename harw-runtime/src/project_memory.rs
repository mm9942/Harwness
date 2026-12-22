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
//! # Not read here
//! Released parts of other projects (`reads().sources`), their reader areas and
//! the facts in folders of trusted ordinary projects. Nothing in this crate
//! delivers them, so they stay closed.
//!
//! # Ids
//! `harw-home`, `harw-memory`, `harw-knowledge` and `harw-session-store` have
//! their own id types. They are converted through their identical text form.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_home::project_registry::register_ordinary;
use harw_home::{
    EntryOrigin, HomeError, MemoryRequest, ProjectMemoryContext, ProjectMemoryState, ProjectRoot,
    ResolvedHomeContext, SessionBinding, resolve_project_memory,
};
use harw_knowledge::{
    KnowledgeOrigin, KnowledgeStore, OriginFilter, OriginProjectId, OriginProjects,
};
use harw_memory::{
    Fact, FactScope, FactStore, FileMemoryStore, MemoryError, MemoryResult, Origin, OriginLabel,
    ProjectPartStore,
};
use harw_session_store::{JobStore, TranscriptStore};
use harw_types::SessionId;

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
    context
        .memory
        .part_layout()
        .is_none_or(|layout| jobs.root().parent() == Some(layout.root.as_path()))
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

/// A home with projects for the tests of this crate.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, PolicyChange, SessionInventory, activate_create,
        begin_create, begin_delete, prepare_create, update_policy,
    };
    use harw_home::{ProjectRecord, UiaPrincipal};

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
    use harw_session_store::{RecordKind, TranscriptRecord};
    use harw_types::ThreadRef;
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
        assert!(ledger_matches(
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
}
