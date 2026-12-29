//! The one resolved memory scope of a session: where it writes, what it reads.
//!
//! Spec: `docs/planning/pr180-persistent-uia/24-project-memory.md`, K2 to K4 and
//! K10.
//!
//! [`resolve_project_memory`] combines session, folder and registry into a
//! [`ProjectMemoryContext`]. Consumers use the context and never look for memory
//! paths themselves.
//!
//! - **The session decides first.** A session bound to a part keeps it. Only an
//!   unbound session takes its project from the folder.
//! - **No fallback.** What is damaged, contradictory or unverifiable is
//!   [`ProjectMemoryState::Locked`] or [`ProjectMemoryState::Unavailable`],
//!   never [`ProjectMemoryState::Ordinary`]. An isolated part never falls back
//!   to `<root>/.harw`.
//! - **Unchanged without a registry.** If there is neither a registry nor a
//!   marker, every project is ordinary and keeps its paths.

pub(crate) mod marker;
pub(crate) mod protection;
#[cfg(test)]
mod tests;

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::project_parts_dir;
use crate::project::{ProjectHome, ProjectRoot};
use crate::project_registry::{
    PartId, PartState, ProjectId, ProjectRecord, ProjectRegistry, RegistryState, Stops, UiaPolicy,
    UiaPrincipal, canonical_or_absolute, check_part_base, common_dir, enclosing_git_root,
    has_harwness_directory, released_policy,
};
use crate::trust::{TrustStatus, TrustStore, project_trust_status};
use marker::MarkerState;

pub use protection::protect_profile;

/// First characters of the files that describe a part and outlive its content.
pub(crate) const PART_STATE_PREFIX: &str = "part.v1";
/// Write lock of the part in harw-memory. It outlives a delete, so that every
/// waiting process keeps using the same file.
pub(crate) const PART_LOCK_FILE: &str = "part.lock";

/// What the session itself says about its memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionBinding {
    /// A new session without records.
    New,
    /// An existing session outside every part.
    Ordinary,
    /// A session bound to this part.
    Part(PartId),
    /// Its route could not be read.
    Unverifiable,
}

/// Input of [`resolve_project_memory`].
#[derive(Debug, Clone)]
pub struct MemoryRequest {
    /// Root space.
    pub home: PathBuf,
    /// The assistant that runs the session.
    pub principal: UiaPrincipal,
    /// Directory of its parts: profile, or instance directory if hosted.
    pub part_base: PathBuf,
    /// Working directory of the session.
    pub cwd: PathBuf,
    /// Project found by discovery for `cwd`.
    pub project: ProjectRoot,
    /// Binding of the session.
    pub session: SessionBinding,
}

/// Why a folder is locked until the owner decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockReason {
    /// A nested folder with its own Harwness directory is not assigned yet.
    NestedRoot,
    /// The registered folder is now another directory.
    RootReplaced,
    /// The marker names another isolated project (moved or copied folder).
    MarkerMismatch,
    /// The marker is unreadable or names a project this home does not know.
    MarkerUnknown,
    /// A create or relink is not finished.
    OperationPending,
    /// The repository could belong to an isolated project, but its Git data is
    /// not readable.
    GitUnverifiable,
}

/// Why no project memory can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// The registry is damaged. `marked` means that the folder or the session
    /// belongs to an isolated project; then not even a turn is allowed.
    RegistryDamaged {
        /// See above.
        marked: bool,
    },
    /// The route of the session cannot be read.
    SessionUnverifiable,
    /// The session is bound to a part of no known project.
    BindingUnknown,
    /// The folder of the session no longer exists.
    FolderMissing,
    /// Session and folder belong to different projects and one is isolated.
    SessionFolderMismatch,
    /// The part is being deleted.
    PartDeleting,
    /// The part was deleted; a new one has not been started.
    PartDeleted,
}

/// Result of the resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectMemoryState {
    /// Normal memory, as without a registry.
    Ordinary,
    /// The project's own part.
    Isolated,
    /// Nothing is read or written until the owner decides.
    Locked(LockReason),
    /// Nothing is read or written.
    Unavailable(UnavailableReason),
}

impl ProjectMemoryState {
    /// Why the project cannot be used normally; `None` for a usable state.
    #[must_use]
    pub fn reason(self) -> Option<&'static str> {
        Some(match self {
            Self::Ordinary | Self::Isolated => return None,
            Self::Locked(reason) => match reason {
                LockReason::NestedRoot => {
                    "this nested folder is not yet assigned to the isolated project around it"
                }
                LockReason::RootReplaced => {
                    "the folder of the isolated project was replaced; link the project again"
                }
                LockReason::MarkerMismatch => {
                    "the folder is a moved or copied isolated project; link the project again"
                }
                LockReason::MarkerUnknown => {
                    "the folder is marked as an isolated project that is not known here"
                }
                LockReason::OperationPending => {
                    "creating or moving the isolated project is not finished"
                }
                LockReason::GitUnverifiable => "the repository of this folder cannot be verified",
            },
            Self::Unavailable(reason) => match reason {
                UnavailableReason::RegistryDamaged { .. } => "the project registry is damaged",
                UnavailableReason::SessionUnverifiable => {
                    "the project of this conversation cannot be verified"
                }
                UnavailableReason::BindingUnknown => {
                    "the project of this conversation is not known"
                }
                UnavailableReason::FolderMissing => {
                    "the project folder of this conversation does not exist"
                }
                UnavailableReason::SessionFolderMismatch => {
                    "the conversation and the folder belong to different projects"
                }
                UnavailableReason::PartDeleting => "the isolated memory is being deleted",
                UnavailableReason::PartDeleted => "the isolated memory was deleted",
            },
        })
    }
}

/// Origin of an entry in a shared store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryOrigin {
    /// Learned outside any project.
    General,
    /// Learned in this project.
    Project(ProjectId),
    /// Without a reliable label. Never the same as general.
    Unknown,
}

/// A released part that is selected and currently readable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedSource {
    /// The source project.
    pub project: ProjectId,
    /// Its part of the same assistant.
    pub part: PartId,
    /// The release the selection belongs to.
    pub epoch: u64,
    /// Directory of the part. Read only.
    pub root: PathBuf,
}

/// What a session may read besides its write root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadGrant {
    /// General memory.
    pub general: bool,
    /// Also entries of unknown origin; only effective with `general`.
    pub include_unknown_origin: bool,
    /// Entries learned in projects.
    pub project_entries: bool,
    /// Released parts of other isolated projects.
    pub sources: Vec<ReleasedSource>,
}

impl ReadGrant {
    fn is_subset_of(&self, other: &Self) -> bool {
        (!self.general || other.general)
            && (!self.include_unknown_origin || other.include_unknown_origin)
            && (!self.project_entries || other.project_entries)
            && self
                .sources
                .iter()
                .all(|source| other.sources.contains(source))
    }
}

/// Directories and files of an isolated part besides those of
/// [`ProjectHome::for_part`]. Nothing is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartLayout {
    /// The part itself, also the root of its job ledger.
    pub root: PathBuf,
    /// HOT/WARM/COLD tier.
    pub tier: PathBuf,
    /// Knowledge store with diary, dreams, workbench and kanban.
    pub knowledge: PathBuf,
    /// Learning state.
    pub learn: PathBuf,
    /// Learned skills.
    pub skills: PathBuf,
    /// Search indexes.
    pub index: PathBuf,
    /// Input history of the TUI.
    pub input_history: PathBuf,
    /// `part.v1`: state and bound sessions.
    pub state_file: PathBuf,
}

impl PartLayout {
    /// The layout of the part directory `root`.
    #[must_use]
    pub fn at(root: PathBuf) -> Self {
        Self {
            tier: root.join("tier"),
            knowledge: root.join("knowledge"),
            learn: root.join("learn"),
            skills: root.join("skills"),
            index: root.join("index"),
            input_history: root.join("input_history"),
            state_file: root.join(PART_STATE_PREFIX),
            root,
        }
    }
}

/// The resolved memory scope of one session.
#[derive(Debug, Clone)]
pub struct ProjectMemoryContext {
    request: MemoryRequest,
    state: ProjectMemoryState,
    project: Option<ProjectId>,
    project_root: PathBuf,
    part: Option<PartId>,
    policy_revision: Option<u64>,
    write_root: Option<PathBuf>,
    reads: ReadGrant,
    unavailable_sources: Vec<ProjectId>,
}

impl ProjectMemoryContext {
    /// The state of the project.
    #[must_use]
    pub fn state(&self) -> ProjectMemoryState {
        self.state
    }

    /// The registered project. `None` for an ordinary project without a record.
    #[must_use]
    pub fn project(&self) -> Option<&ProjectId> {
        self.project.as_ref()
    }

    /// The project folder. If the state forbids work, it is the folder to name
    /// in a message, for example the right one for the session.
    #[must_use]
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The isolated part; `None` for ordinary projects.
    #[must_use]
    pub fn part(&self) -> Option<&PartId> {
        self.part.as_ref()
    }

    /// Revision of the record the rights come from; `None` without a record.
    #[must_use]
    pub fn policy_revision(&self) -> Option<u64> {
        self.policy_revision
    }

    /// The only directory project memory is written to. `None` unless the
    /// project is ordinary or isolated.
    #[must_use]
    pub fn write_root(&self) -> Option<&Path> {
        self.write_root.as_deref()
    }

    /// What may be read besides the write root.
    #[must_use]
    pub fn reads(&self) -> &ReadGrant {
        &self.reads
    }

    /// Selected sources that cannot be read now, for whatever reason.
    #[must_use]
    pub fn unavailable_sources(&self) -> &[ProjectId] {
        &self.unavailable_sources
    }

    /// Whether a model turn may run. With a damaged registry an unmarked folder
    /// still works, but without any project memory.
    #[must_use]
    pub fn allows_turn(&self) -> bool {
        matches!(
            self.state,
            ProjectMemoryState::Ordinary
                | ProjectMemoryState::Isolated
                | ProjectMemoryState::Unavailable(UnavailableReason::RegistryDamaged {
                    marked: false
                })
        )
    }

    /// Whether an entry of a shared store may be shown. Released parts are not
    /// entries of a shared store; see [`ReadGrant::sources`].
    #[must_use]
    pub fn allows_origin(&self, origin: &EntryOrigin) -> bool {
        match origin {
            EntryOrigin::General => self.reads.general,
            EntryOrigin::Project(_) => self.reads.project_entries,
            EntryOrigin::Unknown => self.reads.general && self.reads.include_unknown_origin,
        }
    }

    /// The same context with at most the rights of `grant`, for a child.
    #[must_use]
    pub fn narrowed(&self, grant: &ReadGrant) -> Self {
        let mut narrowed = self.clone();
        let reads = &mut narrowed.reads;
        reads.general &= grant.general;
        reads.include_unknown_origin &= grant.include_unknown_origin;
        reads.project_entries &= grant.project_entries;
        reads
            .sources
            .retain(|source| grant.sources.contains(source));
        narrowed
    }

    /// Resolves the same request again and compares. Call it before a start, a
    /// model call and a write.
    ///
    /// # Errors
    /// [`ProjectMemoryError::ContextChanged`] if state, part or write root
    /// differ, or a right this context still has was withdrawn. Otherwise as
    /// [`resolve_project_memory`].
    pub fn recheck(&self) -> ProjectMemoryResult<()> {
        self.recheck_with(&Stops::system())
    }

    fn recheck_with(&self, stops: &Stops) -> ProjectMemoryResult<()> {
        let now = resolve_with(&self.request, stops)?;
        if now.state == self.state
            && now.part == self.part
            && now.write_root == self.write_root
            && self.reads.is_subset_of(&now.reads)
        {
            Ok(())
        } else {
            Err(ProjectMemoryError::ContextChanged)
        }
    }

    /// Re-resolve the exact registered isolated-project policy for a
    /// revision-bound local evidence/claim handoff. Unlike `recheck`, even
    /// a policy update that leaves the old rights available invalidates this
    /// binding. A narrowed context stays narrowed; this never grants more.
    /// A new admission is required after a policy change.
    ///
    /// # Errors
    /// Returns `ContextChanged` for missing, changed or non-isolated policy,
    /// or any failure of the original scope/read-right checks. Resolution
    /// errors are propagated.
    pub fn recheck_pinned_policy(&self) -> ProjectMemoryResult<()> {
        self.recheck_pinned_policy_with(&Stops::system())
    }

    fn recheck_pinned_policy_with(&self, stops: &Stops) -> ProjectMemoryResult<()> {
        if self.state != ProjectMemoryState::Isolated || self.project.is_none()
            || self.part.is_none() || self.write_root.is_none() || self.policy_revision.is_none()
        {
            return Err(ProjectMemoryError::ContextChanged);
        }
        let now = resolve_with(&self.request, stops)?;
        if now.state == self.state && now.project == self.project
            && now.project_root == self.project_root && now.part == self.part
            && now.write_root == self.write_root && now.policy_revision == self.policy_revision
            && self.reads.is_subset_of(&now.reads)
        {
            Ok(())
        } else {
            Err(ProjectMemoryError::ContextChanged)
        }
    }

    /// Paths of the isolated part; `None` unless the project is isolated.
    #[must_use]
    pub fn part_layout(&self) -> Option<PartLayout> {
        match self.state {
            ProjectMemoryState::Isolated => self.write_root.clone().map(PartLayout::at),
            _ => None,
        }
    }

    /// Whether the context was resolved for `project`.
    pub(crate) fn is_for(&self, project: &ProjectRoot) -> bool {
        self.request.project == *project
    }

    /// The project home that belongs to the write root. With a damaged registry
    /// it is today's one, but the context names no write root.
    pub(crate) fn project_home(&self) -> ProjectHome {
        match (self.state, &self.write_root) {
            (ProjectMemoryState::Isolated, Some(root)) => ProjectHome::for_part(root.clone()),
            (_, root) => {
                let mut home = ProjectHome::at(&self.request.project);
                if let Some(root) = root {
                    home.dir.clone_from(root);
                }
                home
            }
        }
    }

    /// The error for a context that does not allow a turn.
    pub(crate) fn refusal(&self) -> ProjectMemoryError {
        ProjectMemoryError::FolderRefused {
            path: self.project_root.clone(),
            reason: self
                .state
                .reason()
                .unwrap_or("the project memory cannot be used"),
        }
    }

    fn without_memory(
        request: &MemoryRequest,
        state: ProjectMemoryState,
        project_root: PathBuf,
        record: Option<&ProjectRecord>,
    ) -> Self {
        Self {
            request: request.clone(),
            state,
            project: record.map(|record| record.id.clone()),
            project_root,
            part: None,
            policy_revision: record.map(|record| record.revision),
            write_root: None,
            reads: ReadGrant::default(),
            unavailable_sources: Vec::new(),
        }
    }
}

/// Resolves the memory scope of a session.
///
/// A project or session that must not be used is a normal result; see
/// [`ProjectMemoryContext::allows_turn`]. Without a registry and marker the
/// result is ordinary, even if the folder does not exist.
///
/// # Errors
/// [`ProjectMemoryError::InvalidPrincipal`], an unusable `part_base` of an
/// isolated project, or a file system error. An error never means "ordinary".
pub fn resolve_project_memory(
    request: &MemoryRequest,
) -> ProjectMemoryResult<ProjectMemoryContext> {
    resolve_with(request, &Stops::system())
}

fn resolve_with(
    request: &MemoryRequest,
    stops: &Stops,
) -> ProjectMemoryResult<ProjectMemoryContext> {
    use ProjectMemoryState::{Locked, Unavailable};

    request.principal.validate()?;
    let home = canonical_or_absolute(&request.home)?;
    let existing = std::fs::canonicalize(&request.cwd).ok();
    let folder = match &existing {
        Some(folder) => folder.clone(),
        None => canonical_or_absolute(&request.cwd)?,
    };
    let refuse = |state, root: &Path, record: Option<&ProjectRecord>| {
        Ok(ProjectMemoryContext::without_memory(
            request,
            state,
            root.to_path_buf(),
            record,
        ))
    };

    let loaded = ProjectRegistry::load_with_part_bases(
        &request.home,
        std::slice::from_ref(&request.part_base),
    );
    let (registry, exists) = match loaded {
        Ok(state) => {
            let exists = matches!(state, RegistryState::Present(_));
            (state.into_registry(&request.home), exists)
        }
        Err(ProjectMemoryError::RegistryDamaged { .. }) => {
            let bound = matches!(
                request.session,
                SessionBinding::Part(_) | SessionBinding::Unverifiable
            );
            let marked = bound || is_marked(&folder, &home, stops);
            let state = Unavailable(UnavailableReason::RegistryDamaged { marked });
            return refuse(state, &request.project.root, None);
        }
        Err(error) => return Err(error),
    };

    let bound = match &request.session {
        SessionBinding::New | SessionBinding::Ordinary => None,
        SessionBinding::Unverifiable => {
            let state = Unavailable(UnavailableReason::SessionUnverifiable);
            return refuse(state, &request.project.root, None);
        }
        // A part cannot exist without the registry that created it.
        SessionBinding::Part(_) if !exists => {
            let state = Unavailable(UnavailableReason::RegistryDamaged { marked: true });
            return refuse(state, &request.project.root, None);
        }
        SessionBinding::Part(part) => {
            let owner = registry
                .records()
                .iter()
                .find(|record| record.is_isolated() && record.part_id(&request.principal) == *part);
            let Some(owner) = owner else {
                let state = Unavailable(UnavailableReason::BindingUnknown);
                return refuse(state, &request.project.root, None);
            };
            Some(owner)
        }
    };
    if existing.is_none() && (bound.is_some() || registry.has_isolated()) {
        let state = Unavailable(UnavailableReason::FolderMissing);
        let root = bound.map_or(request.project.root.as_path(), |record| {
            record.canonical_root.as_path()
        });
        return refuse(state, root, bound);
    }

    let mismatch = Unavailable(UnavailableReason::SessionFolderMismatch);
    match place(&registry, &home, &folder, stops) {
        Placement::Locked {
            reason,
            root,
            record,
        } => refuse(Locked(reason), &root, record),
        Placement::Isolated(record) => match bound {
            Some(owner) if owner.id != record.id => {
                refuse(mismatch, &owner.canonical_root, Some(owner))
            }
            None if request.session == SessionBinding::Ordinary => {
                refuse(mismatch, &record.canonical_root, Some(record))
            }
            _ => isolated(request, &registry, record),
        },
        Placement::Ordinary(record) => match bound {
            Some(owner) => refuse(mismatch, &owner.canonical_root, Some(owner)),
            None => ordinary(request, &registry, record),
        },
    }
}

fn isolated(
    request: &MemoryRequest,
    registry: &ProjectRegistry,
    record: &ProjectRecord,
) -> ProjectMemoryResult<ProjectMemoryContext> {
    let policy = record.effective_policy(&request.principal);
    let closed = match policy.part_state {
        PartState::Active => None,
        PartState::Deleting => Some(UnavailableReason::PartDeleting),
        PartState::Deleted => Some(UnavailableReason::PartDeleted),
    };
    if let Some(reason) = closed {
        return Ok(ProjectMemoryContext::without_memory(
            request,
            ProjectMemoryState::Unavailable(reason),
            record.canonical_root.clone(),
            Some(record),
        ));
    }
    check_part_base(&request.home, &request.principal, &request.part_base)?;
    let part = record.part_id(&request.principal);
    let (sources, unavailable_sources) = if policy.read_projects {
        selected_sources(request, registry, &policy)
    } else {
        (Vec::new(), Vec::new())
    };
    Ok(ProjectMemoryContext {
        request: request.clone(),
        state: ProjectMemoryState::Isolated,
        project: Some(record.id.clone()),
        project_root: record.canonical_root.clone(),
        write_root: Some(project_parts_dir(&request.part_base).join(part.as_str())),
        part: Some(part),
        policy_revision: Some(record.revision),
        reads: ReadGrant {
            general: policy.read_general,
            include_unknown_origin: policy.include_unknown_origin,
            project_entries: policy.read_projects,
            sources,
        },
        unavailable_sources,
    })
}

fn ordinary(
    request: &MemoryRequest,
    registry: &ProjectRegistry,
    record: Option<&ProjectRecord>,
) -> ProjectMemoryResult<ProjectMemoryContext> {
    let discovered = canonical_or_absolute(&request.project.root)?;
    let mut project_root = request.project.root.clone();
    if registry
        .nearest(&discovered)
        .is_some_and(|(nearest, _)| nearest.is_isolated())
    {
        // Discovery found the isolated project around an ordinary nested one.
        // The nested one keeps its memory in its own folder.
        project_root = record
            .map(|record| record.canonical_root.clone())
            .filter(|root| root.starts_with(&discovered))
            .ok_or_else(|| ProjectMemoryError::FolderRefused {
                path: discovered.clone(),
                reason: "it belongs to a project with isolated memory",
            })?;
    }
    // A record of a folder further up is another project.
    let current = canonical_or_absolute(&project_root)?;
    let record = record.filter(|record| {
        record.canonical_root == current
            || (record.git_common_dir.is_some()
                && common_dir(&current).is_ok_and(|own| own == record.git_common_dir))
    });
    let (sources, unavailable_sources) = record
        .and_then(|record| record.policy(&request.principal))
        .map(|policy| selected_sources(request, registry, policy))
        .unwrap_or_default();
    let write_root = ProjectHome::at(&ProjectRoot {
        root: project_root.clone(),
        ..request.project.clone()
    })
    .dir;
    Ok(ProjectMemoryContext {
        request: request.clone(),
        state: ProjectMemoryState::Ordinary,
        project: record.map(|record| record.id.clone()),
        project_root,
        part: None,
        policy_revision: record.map(|record| record.revision),
        write_root: Some(write_root),
        reads: ReadGrant {
            general: true,
            include_unknown_origin: true,
            project_entries: true,
            sources,
        },
        unavailable_sources,
    })
}

/// Splits the selection into readable sources and the rest. Only a released,
/// active part of the same assistant with the selected release is readable.
fn selected_sources(
    request: &MemoryRequest,
    registry: &ProjectRegistry,
    policy: &UiaPolicy,
) -> (Vec<ReleasedSource>, Vec<ProjectId>) {
    let parts = project_parts_dir(&request.part_base);
    let mut readable = Vec::new();
    let mut unavailable = Vec::new();
    for selected in &policy.selected {
        let source = registry.get(&selected.project).filter(|record| {
            released_policy(record, &request.principal)
                .is_some_and(|released| released.release_epoch == selected.epoch)
        });
        match source {
            Some(record) => {
                let part = record.part_id(&request.principal);
                readable.push(ReleasedSource {
                    project: record.id.clone(),
                    epoch: selected.epoch,
                    root: parts.join(part.as_str()),
                    part,
                });
            }
            None => unavailable.push(selected.project.clone()),
        }
    }
    (readable, unavailable)
}

/// Project a folder belongs to, without regard to the session.
pub(crate) enum Placement<'a> {
    /// Ordinary, with the nearest record or the one of the same repository.
    Ordinary(Option<&'a ProjectRecord>),
    Isolated(&'a ProjectRecord),
    Locked {
        reason: LockReason,
        /// Folder to name in the message.
        root: PathBuf,
        record: Option<&'a ProjectRecord>,
    },
}

/// Places the canonical `folder`: nearest registered folder, then marker, then
/// Git repository, then ordinary.
pub(crate) fn place<'a>(
    registry: &'a ProjectRegistry,
    home: &Path,
    folder: &Path,
    stops: &Stops,
) -> Placement<'a> {
    let (record, limit) = match registry.nearest(folder) {
        Some((record, root)) => (Some(record), Some(root)),
        None => (None, None),
    };
    if let (Some(record), Some(root)) = (record, limit)
        && record.is_isolated()
    {
        for ancestor in folder.ancestors().take_while(|ancestor| *ancestor != root) {
            // A folder that cannot be examined may have its own directory.
            if !matches!(has_harwness_directory(ancestor, home), Ok(false)) {
                return Placement::Locked {
                    reason: LockReason::NestedRoot,
                    root: ancestor.to_path_buf(),
                    record: Some(record),
                };
            }
        }
        return place_isolated(record);
    }

    // A registered ordinary folder bounds the search: what lies above it, even
    // an isolated project, does not concern it.
    for ancestor in marker_folders(folder, home, stops) {
        let locked = |reason, root: &Path, record| Placement::Locked {
            reason,
            root: root.to_path_buf(),
            record,
        };
        match marker_of(ancestor, home) {
            MarkerState::Absent => {}
            MarkerState::Names(id) => match registry.get(&id) {
                Some(named) if named.is_isolated() => {
                    return locked(LockReason::MarkerMismatch, ancestor, Some(named));
                }
                Some(_) => {}
                None => return locked(LockReason::MarkerUnknown, ancestor, None),
            },
            MarkerState::Unreadable => {
                return locked(LockReason::MarkerUnknown, ancestor, None);
            }
        }
        if limit == Some(ancestor) {
            break;
        }
    }

    // Git data matters only if a record could match it.
    let repositories = |isolated: bool| {
        registry
            .records()
            .iter()
            .any(|record| record.git_common_dir.is_some() && (record.is_isolated() || !isolated))
    };
    if !repositories(false) {
        return Placement::Ordinary(record);
    }
    let git_root = enclosing_git_root(folder, stops)
        .filter(|root| limit.is_none_or(|limit| root.starts_with(limit)));
    let Some(git_root) = git_root else {
        return Placement::Ordinary(record);
    };
    let common = match common_dir(&git_root) {
        Ok(common) => common,
        Err(_) if repositories(true) => {
            return Placement::Locked {
                reason: LockReason::GitUnverifiable,
                root: git_root,
                record: None,
            };
        }
        Err(_) => None,
    };
    let same_repository =
        |record: &&ProjectRecord| common.is_some() && record.git_common_dir == common;
    if let Some(isolated) = registry
        .records()
        .iter()
        .filter(|record| record.is_isolated())
        .find(same_repository)
    {
        return place_isolated(isolated);
    }
    Placement::Ordinary(
        record
            .filter(|record| record.canonical_root == git_root)
            .or_else(|| registry.records().iter().find(same_repository))
            .or(record),
    )
}

/// Verifies that the registered folder of an isolated project is still it.
fn place_isolated(record: &ProjectRecord) -> Placement<'_> {
    let reason = if record.pending.is_some() {
        LockReason::OperationPending
    } else if !record.root_matches() {
        LockReason::RootReplaced
    } else {
        match marker::read(&record.canonical_root) {
            MarkerState::Names(id) if id != record.id => LockReason::MarkerMismatch,
            MarkerState::Unreadable => LockReason::MarkerUnknown,
            MarkerState::Names(_) | MarkerState::Absent => return Placement::Isolated(record),
        }
    };
    Placement::Locked {
        reason,
        root: record.canonical_root.clone(),
        record: Some(record),
    }
}

/// `folder` and its ancestors below the shared folders.
fn marker_folders<'a>(
    folder: &'a Path,
    home: &'a Path,
    stops: &'a Stops,
) -> impl Iterator<Item = &'a Path> {
    folder
        .ancestors()
        .take_while(move |ancestor| *ancestor != home && !stops.is_shared(ancestor))
}

/// The marker of `folder`. An unreadable Harwness directory of another user
/// holds no marker of this home and is ignored.
fn marker_of(folder: &Path, home: &Path) -> MarkerState {
    let state = marker::read(folder);
    if state == MarkerState::Unreadable {
        let owner = |path: &Path| std::fs::symlink_metadata(path).map(|meta| meta.uid());
        let directory = folder.join(crate::paths::project_dir_name());
        if let (Ok(theirs), Ok(ours)) = (owner(&directory), owner(home))
            && theirs != ours
            && std::fs::read_dir(&directory).is_err()
        {
            return MarkerState::Absent;
        }
    }
    state
}

/// Whether a marker shows that `folder` belongs to an isolated project.
fn is_marked(folder: &Path, home: &Path, stops: &Stops) -> bool {
    marker_folders(folder, home, stops)
        .any(|ancestor| marker_of(ancestor, home) != MarkerState::Absent)
}

/// Folders of trusted ordinary projects, whose facts an isolated project may
/// read if it may read other projects.
///
/// Separate from the resolution, because it computes the trust digest of every
/// trusted project. A project that is isolated, locked, changed or missing is
/// left out.
///
/// # Errors
/// [`ProjectMemoryError::RegistryDamaged`] or an unreadable trust store.
pub fn trusted_ordinary_roots(home: &Path) -> ProjectMemoryResult<Vec<PathBuf>> {
    trusted_ordinary_roots_with(home, &Stops::system())
}

fn trusted_ordinary_roots_with(home: &Path, stops: &Stops) -> ProjectMemoryResult<Vec<PathBuf>> {
    let registry = ProjectRegistry::load(home)?.into_registry(home);
    let canonical_home = canonical_or_absolute(home)?;
    let store = TrustStore::load(home)?;
    Ok(store
        .records()
        .iter()
        .map(|record| &record.canonical_root)
        .filter(|root| std::fs::canonicalize(root).is_ok_and(|found| found == **root))
        .filter(|root| {
            matches!(
                place(&registry, &canonical_home, root, stops),
                Placement::Ordinary(_)
            )
        })
        .filter(|root| matches!(project_trust_status(home, root), Ok(TrustStatus::Trusted)))
        .cloned()
        .collect())
}
