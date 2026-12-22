//! Home-wide registry of projects and their memory policy.
//!
//! Spec: `docs/planning/pr180-persistent-uia/24-project-memory.md`, K0 to K4,
//! K9 and K10.
//!
//! `<home>/project-registry.v1` gives a project an identity that survives a
//! move ([`ProjectId`]) and records whether it has **isolated memory** and what
//! each assistant may read there ([`UiaPolicy`]). A project without a record is
//! an ordinary project; a home without the file behaves as before the registry
//! existed. Nothing here ever turns an existing project into an isolated one.
//!
//! - Policy and selection: [`update_policy`], [`select_source`],
//!   [`resolve_nested`].
//! - Eligibility of a new isolated project: [`check_isolation`].
//! - Journaled operations: [`begin_create`], [`begin_relink`],
//!   [`begin_delete`] and their follow-up steps.
//!
//! # File
//! TOML with `version = 1`, mode `0600`, opened without following a symbolic
//! link, owned by the current user, replaced atomically. Anything unexpected is
//! [`ProjectMemoryError::RegistryDamaged`] and never read as "no projects".
//! The file missing while part directories exist is damage as well.
//!
//! # Concurrency
//! Readers take no lock and always see a complete file. Writers hold an
//! exclusive lock on `<home>/.project-registry.v1.lock`, which is never
//! deleted. The lock is not reentrant: code that runs under [`with_registry`]
//! must not call a public function that changes the registry.

mod eligibility;
mod git;
mod id;
mod operations;
mod policy;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashSet;
use std::fmt;
use std::fs::{DirBuilder, File, Permissions, TryLockError};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use harw_fsutil::{
    AtomicWriteOptions, OpenMode, ensure_private_regular, open_nofollow, write_atomic,
};
use serde::{Deserialize, Serialize};

use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::{
    HOME_DIR_NAME, is_valid_profile_name, profile_dir, project_dir_name, project_parts_dir,
    project_registry_path,
};
use crate::project::{create_private_dir, project_key, temp_dir_canonical, user_home_canonical};
use crate::project_memory::marker::{self, MarkerState};

pub use eligibility::{
    EligibleFolder, IsolationRefusal, KnownEvidence, KnownRelation, MAX_SEARCH_ENTRIES,
    SessionInventory, SessionLocation, check_isolation,
};
pub(crate) use git::{checkouts, common_dir, enclosing_git_root};
pub use id::{OperationId, PartId, ProjectId, UiaPrincipal};
pub use operations::{
    CreateIsolated, MovedRoot, PendingDelete, PendingOperation, PendingWork, RelinkWork,
    RelinkedRoot, abort_create, activate_create, begin_create, begin_delete, begin_relink,
    confirm_part_teardown, confirm_relink_sessions, finish_delete, finish_relink,
    pending_operations, pending_relink, prepare_create, start_empty_part,
};
pub(crate) use policy::released_policy;
pub use policy::{
    NestedChoice, PartState, PolicyChange, ReleasedProject, SelectedSource, UiaPolicy,
    deselect_source, register_ordinary, released_sources, resolve_nested, select_source,
    update_policy,
};

/// Most projects in one registry.
pub const MAX_RECORDS: usize = 1024;
/// Most isolated projects in one registry.
pub const MAX_ISOLATED: usize = 64;
/// Most released sources one project may select per assistant.
pub const MAX_SELECTED: usize = 16;
/// Most assistants with their own policy in one project.
pub const MAX_POLICIES: usize = 256;

const REGISTRY_VERSION: u32 = 1;
const MAX_REGISTRY_BYTES: usize = 8 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 256;
/// Most former folders remembered per project; the oldest is forgotten first.
const MAX_FORMER_ROOTS: usize = 16;
const LOCK_FILE: &str = ".project-registry.v1.lock";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_RETRY: Duration = Duration::from_millis(20);

/// The limit named by [`ProjectMemoryError::LimitReached`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryLimit {
    /// [`MAX_RECORDS`].
    Projects,
    /// [`MAX_ISOLATED`].
    IsolatedProjects,
    /// [`MAX_SELECTED`].
    SelectedSources,
    /// [`MAX_POLICIES`].
    Policies,
    /// Targets of one unfinished relink.
    RelinkTargets,
    /// Changes of one project.
    Revisions,
    /// Size of the registry file.
    FileBytes,
}

impl fmt::Display for RegistryLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Projects => "registered projects",
            Self::IsolatedProjects => "projects with isolated memory",
            Self::SelectedSources => "selected sources per project",
            Self::Policies => "assistants per project",
            Self::RelinkTargets => "folder changes in one unfinished move",
            Self::Revisions => "changes of one project",
            Self::FileBytes => "bytes in the project registry",
        })
    }
}

/// Whether a project has memory of its own. Fixed when the record is created
/// and valid for every assistant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectMemoryMode {
    /// Normal memory, shared as usual.
    Ordinary,
    /// Own isolated memory, one part per assistant.
    Isolated,
}

/// One registered project. A snapshot: changes go through the functions of
/// this module.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRecord {
    /// Stable identity.
    pub id: ProjectId,
    /// Display name.
    pub name: String,
    /// Normal or isolated memory.
    pub memory: ProjectMemoryMode,
    /// Canonical project folder.
    pub canonical_root: PathBuf,
    /// Owner of the folder when it was registered.
    pub owner_uid: u32,
    /// Device number in hexadecimal. A string, because TOML integers are signed.
    pub device: String,
    /// Inode number in hexadecimal. A string, because TOML integers are signed.
    pub inode: String,
    /// Canonical Git common directory if the folder is a checkout; `None` for a
    /// folder that is only part of a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<PathBuf>,
    /// Nested folders the owner assigned to this isolated project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub included_roots: Vec<PathBuf>,
    /// Former folders of this isolated project, oldest first. Ordinary projects
    /// nested there must not prevent its return.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) former_roots: Vec<PathBuf>,
    /// Raised by every change.
    pub revision: u64,
    /// Request that created the project, for safe repetition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_request: Option<String>,
    /// Digest of the values of that request; the project itself may change later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request_digest: Option<String>,
    /// Last finished create or relink, so that its final step can be repeated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completed: Option<OperationId>,
    /// Unfinished create or relink; the project is locked meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingOperation>,
    /// Policies of the assistants that have one.
    #[serde(default, rename = "policy", skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<UiaPolicy>,
}

// The request ID stays private, the other identifiers redact themselves.
impl fmt::Debug for ProjectRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectRecord")
            .field("memory", &self.memory)
            .field("canonical_root", &self.canonical_root)
            .field("revision", &self.revision)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

impl ProjectRecord {
    /// Whether the project has isolated memory.
    #[must_use]
    pub fn is_isolated(&self) -> bool {
        self.memory == ProjectMemoryMode::Isolated
    }

    /// The part of `principal` in this project.
    #[must_use]
    pub fn part_id(&self, principal: &UiaPrincipal) -> PartId {
        PartId::derive(&self.id, principal)
    }

    /// The stored policy of `principal`.
    #[must_use]
    pub fn policy(&self, principal: &UiaPrincipal) -> Option<&UiaPolicy> {
        self.policies
            .iter()
            .find(|policy| policy.principal == *principal)
    }

    /// The policy that applies to `principal`. An assistant without an entry
    /// has its own empty part with every switch off.
    #[must_use]
    pub fn effective_policy(&self, principal: &UiaPrincipal) -> UiaPolicy {
        self.policy(principal)
            .cloned()
            .unwrap_or_else(|| UiaPolicy::new(principal.clone()))
    }

    /// The project folder and all folders assigned to it.
    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.canonical_root.as_path())
            .chain(self.included_roots.iter().map(PathBuf::as_path))
    }

    /// Key of the project folder, as used for its settings directory.
    #[must_use]
    pub fn project_key(&self) -> String {
        project_key(&self.canonical_root)
    }

    /// Whether the registered folder is still the same directory.
    ///
    /// Device numbers can change with a reboot. If only the device differs, the
    /// marker inside must confirm the project.
    pub(crate) fn root_matches(&self) -> bool {
        let Ok(found) = FolderIdentity::read(&self.canonical_root) else {
            return false;
        };
        found.owner_uid == self.owner_uid
            && found.inode == self.inode
            && (found.device == self.device
                || marker::read(&self.canonical_root) == MarkerState::Names(self.id.clone()))
    }

    fn bump(&mut self) -> ProjectMemoryResult<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .filter(|revision| i64::try_from(*revision).is_ok())
            .ok_or(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::Revisions,
                max: usize::MAX,
            })?;
        Ok(())
    }
}

/// Owner, device and inode of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FolderIdentity {
    owner_uid: u32,
    device: String,
    inode: String,
}

impl FolderIdentity {
    fn read(folder: &Path) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(folder)?;
        if !meta.is_dir() {
            return Err(io::Error::from(ErrorKind::NotADirectory));
        }
        Ok(Self {
            owner_uid: meta.uid(),
            device: format!("{:x}", meta.dev()),
            inode: format!("{:x}", meta.ino()),
        })
    }
}

/// Folders that end a search upwards and never count as a project above.
#[derive(Debug, Clone, Default)]
pub(crate) struct Stops {
    pub(crate) user_home: Option<PathBuf>,
    pub(crate) temp: Option<PathBuf>,
}

impl Stops {
    /// The limits that project discovery uses.
    pub(crate) fn system() -> Self {
        Self {
            user_home: user_home_canonical(),
            temp: temp_dir_canonical(),
        }
    }

    pub(crate) fn end_search(&self, folder: &Path) -> bool {
        self.user_home.as_deref() == Some(folder) || self.temp.as_deref() == Some(folder)
    }

    /// Folders shared by unrelated projects, `/` included.
    pub(crate) fn is_shared(&self, folder: &Path) -> bool {
        folder == Path::new("/") || self.end_search(folder)
    }
}

/// Result of [`ProjectRegistry::load`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryState {
    /// No registry exists: every project is ordinary.
    Missing,
    /// The verified registry.
    Present(ProjectRegistry),
}

impl RegistryState {
    /// The registry; an empty one if none exists yet.
    pub(crate) fn into_registry(self, home: &Path) -> ProjectRegistry {
        match self {
            Self::Missing => ProjectRegistry {
                path: project_registry_path(home),
                records: Vec::new(),
            },
            Self::Present(registry) => registry,
        }
    }
}

/// Serialized form of the registry file.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryFile {
    version: u32,
    #[serde(default, rename = "project", skip_serializing_if = "Vec::is_empty")]
    projects: Vec<ProjectRecord>,
}

/// Verified content of the project registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRegistry {
    path: PathBuf,
    records: Vec<ProjectRecord>,
}

impl ProjectRegistry {
    /// Loads the registry of `home`.
    ///
    /// Only profile directories are searched for parts without a registry. A
    /// caller that knows hosted assistants uses [`Self::load_with_part_bases`].
    ///
    /// # Errors
    /// [`ProjectMemoryError::RegistryDamaged`] if the file is unreadable, not
    /// private, malformed or contradictory, or missing although parts exist.
    pub fn load(home: &Path) -> ProjectMemoryResult<RegistryState> {
        Self::load_with_part_bases(home, &[])
    }

    /// Like [`Self::load`], but also looks for parts below `bases` (hosted
    /// instance directories) if the registry is missing.
    ///
    /// # Errors
    /// As [`Self::load`].
    pub fn load_with_part_bases(
        home: &Path,
        bases: &[PathBuf],
    ) -> ProjectMemoryResult<RegistryState> {
        let path = project_registry_path(home);
        let file = match open_nofollow(&path, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if is_missing(&error) => {
                return if parts_may_exist(home, bases) {
                    Err(damaged(
                        &path,
                        "the file is missing although isolated memory exists",
                    ))
                } else {
                    Ok(RegistryState::Missing)
                };
            }
            Err(error) => return Err(damaged(&path, error.to_string())),
        };
        ensure_private_regular(&file).map_err(|error| damaged(&path, error.to_string()))?;
        let bytes = read_capped(file, MAX_REGISTRY_BYTES)
            .map_err(|error| damaged(&path, error.to_string()))?
            .ok_or_else(|| damaged(&path, "the file is too large"))?;
        let text =
            String::from_utf8(bytes).map_err(|_| damaged(&path, "the file is not valid UTF-8"))?;
        // The parser quotes the file in its messages; report only the line.
        let parsed: RegistryFile = toml::from_str(&text).map_err(|error| {
            let line = error.span().map_or(0, |span| {
                text.bytes()
                    .take(span.start)
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1
            });
            damaged(&path, format!("invalid content near line {line}"))
        })?;
        if parsed.version != REGISTRY_VERSION {
            return Err(damaged(&path, "unsupported version"));
        }
        validate(&parsed.projects).map_err(|reason| damaged(&path, reason))?;
        Ok(RegistryState::Present(Self {
            path,
            records: parsed.projects,
        }))
    }

    /// All records in file order.
    #[must_use]
    pub fn records(&self) -> &[ProjectRecord] {
        &self.records
    }

    /// The record of `id`.
    #[must_use]
    pub fn get(&self, id: &ProjectId) -> Option<&ProjectRecord> {
        self.records.iter().find(|record| record.id == *id)
    }

    /// The nearest registered folder at or above the canonical `folder`, with
    /// its record.
    #[must_use]
    pub fn nearest<'r, 'f>(&'r self, folder: &'f Path) -> Option<(&'r ProjectRecord, &'f Path)> {
        folder.ancestors().find_map(|ancestor| {
            self.records
                .iter()
                .find(|record| record.roots().any(|root| root == ancestor))
                .map(|record| (record, ancestor))
        })
    }

    fn by_common_dir(&self, common_dir: &Path) -> Option<&ProjectRecord> {
        self.records
            .iter()
            .find(|record| record.git_common_dir.as_deref() == Some(common_dir))
    }

    pub(crate) fn has_isolated(&self) -> bool {
        self.records.iter().any(ProjectRecord::is_isolated)
    }

    fn existing(&self, id: &ProjectId) -> ProjectMemoryResult<&ProjectRecord> {
        self.get(id).ok_or(ProjectMemoryError::UnknownProject)
    }

    fn existing_mut(&mut self, id: &ProjectId) -> ProjectMemoryResult<&mut ProjectRecord> {
        self.records
            .iter_mut()
            .find(|record| record.id == *id)
            .ok_or(ProjectMemoryError::UnknownProject)
    }

    /// The record to change, if the caller saw its latest revision.
    fn at_revision(
        &mut self,
        id: &ProjectId,
        expected: u64,
    ) -> ProjectMemoryResult<&mut ProjectRecord> {
        let record = self.existing_mut(id)?;
        check_revision(record, expected)?;
        Ok(record)
    }

    fn insert(&mut self, record: ProjectRecord) -> ProjectMemoryResult<()> {
        if self.records.len() >= MAX_RECORDS {
            return Err(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::Projects,
                max: MAX_RECORDS,
            });
        }
        let isolated = self.records.iter().filter(|old| old.is_isolated()).count();
        if record.is_isolated() && isolated >= MAX_ISOLATED {
            return Err(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::IsolatedProjects,
                max: MAX_ISOLATED,
            });
        }
        self.records.push(record);
        Ok(())
    }

    fn save(&self) -> ProjectMemoryResult<()> {
        // Never write a file that the next start would have to reject.
        validate(&self.records).map_err(|reason| damaged(&self.path, reason))?;
        let text = toml::to_string(&RegistryFile {
            version: REGISTRY_VERSION,
            projects: self.records.clone(),
        })
        .map_err(|_| damaged(&self.path, "the content cannot be serialized"))?;
        if text.len() > MAX_REGISTRY_BYTES {
            return Err(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::FileBytes,
                max: MAX_REGISTRY_BYTES,
            });
        }
        write_atomic(&self.path, text.as_bytes(), AtomicWriteOptions::private())
            .map_err(|error| ProjectMemoryError::io(&self.path, error))
    }
}

fn check_revision(record: &ProjectRecord, expected: u64) -> ProjectMemoryResult<()> {
    if record.revision == expected {
        Ok(())
    } else {
        Err(ProjectMemoryError::RevisionConflict {
            expected,
            actual: record.revision,
        })
    }
}

/// Runs `change` under the registry lock and saves the result if it differs.
/// If `change` fails, nothing is saved.
pub(crate) fn with_registry<T>(
    home: &Path,
    change: impl FnOnce(&mut ProjectRegistry) -> ProjectMemoryResult<T>,
) -> ProjectMemoryResult<T> {
    with_registry_and_bases(home, &[], change)
}

fn with_registry_and_bases<T>(
    home: &Path,
    bases: &[PathBuf],
    change: impl FnOnce(&mut ProjectRegistry) -> ProjectMemoryResult<T>,
) -> ProjectMemoryResult<T> {
    if !home.exists() {
        create_private_dir(home)?;
    }
    // Released when the file is closed at the end of this function.
    let _lock = lock(home, LOCK_TIMEOUT)?;
    let mut registry = ProjectRegistry::load_with_part_bases(home, bases)?.into_registry(home);
    let before = registry.records.clone();
    let result = change(&mut registry)?;
    if registry.records != before {
        registry.save()?;
    }
    Ok(result)
}

fn lock(home: &Path, timeout: Duration) -> ProjectMemoryResult<File> {
    let path = home.join(LOCK_FILE);
    let file = open_nofollow(
        &path,
        OpenMode {
            create: true,
            mode: 0o600,
            ..OpenMode::read_write()
        },
    )
    .and_then(|file| ensure_private_regular(&file).map(|()| file))
    .map_err(|error| ProjectMemoryError::io(&path, error))?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(TryLockError::WouldBlock) => return Err(ProjectMemoryError::RegistryBusy),
            Err(TryLockError::Error(error)) => return Err(ProjectMemoryError::io(&path, error)),
        }
    }
}

/// Checks everything the types do not express.
fn validate(records: &[ProjectRecord]) -> Result<(), &'static str> {
    if records.len() > MAX_RECORDS {
        return Err("too many projects");
    }
    if records.iter().filter(|record| record.is_isolated()).count() > MAX_ISOLATED {
        return Err("too many isolated projects");
    }
    let mut ids = HashSet::new();
    let mut roots = HashSet::new();
    for record in records {
        if !ids.insert(&record.id) {
            return Err("a project is listed more than once");
        }
        if !is_valid_name(&record.name) {
            return Err("a project name is invalid");
        }
        if !is_hex_number(&record.device) || !is_hex_number(&record.inode) {
            return Err("a device or inode number is invalid");
        }
        if i64::try_from(record.revision).is_err() {
            return Err("a revision is invalid");
        }
        for root in record.roots() {
            if !is_clean_absolute(root) {
                return Err("a project folder is not an absolute path");
            }
            if !roots.insert(root) {
                return Err("a project folder is listed more than once");
            }
        }
        if record
            .included_roots
            .iter()
            .any(|root| *root == record.canonical_root || !root.starts_with(&record.canonical_root))
        {
            return Err("an assigned folder lies outside its project");
        }
        if record.former_roots.len() > MAX_FORMER_ROOTS
            || !record
                .former_roots
                .iter()
                .all(|root| is_clean_absolute(root))
        {
            return Err("the former folders of a project are invalid");
        }
        if record
            .git_common_dir
            .as_deref()
            .is_some_and(|dir| !is_clean_absolute(dir))
        {
            return Err("a Git directory is not an absolute path");
        }
        if let Some(pending) = &record.pending {
            operations::validate_pending(record, pending)?;
        }
        if record.policies.len() > MAX_POLICIES {
            return Err("too many policies in a project");
        }
        let mut principals = HashSet::new();
        for policy in &record.policies {
            if !principals.insert(&policy.principal) {
                return Err("an assistant has more than one policy in a project");
            }
            policy::validate_policy(record, policy)?;
        }
        if !record.is_isolated()
            && (record.pending.is_some()
                || !record.included_roots.is_empty()
                || !record.former_roots.is_empty())
        {
            return Err("an ordinary project has fields of an isolated one");
        }
    }
    Ok(())
}

pub(crate) fn is_valid_name(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len()) && !name.chars().any(char::is_control)
}

/// Exactly the text that [`FolderIdentity::read`] writes.
fn is_hex_number(text: &str) -> bool {
    u64::from_str_radix(text, 16).is_ok_and(|number| format!("{number:x}") == text)
}

fn is_clean_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// Whether part directories show that a registry must have existed. What cannot
/// be read counts as existing.
fn parts_may_exist(home: &Path, bases: &[PathBuf]) -> bool {
    let mut candidates: Vec<PathBuf> = bases.iter().map(|base| project_parts_dir(base)).collect();
    match std::fs::read_dir(home.join("profiles")) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else { return true };
                candidates.push(project_parts_dir(&entry.path()));
            }
        }
        Err(error) if is_missing(&error) => {}
        Err(_) => return true,
    }
    candidates
        .iter()
        .any(|directory| match std::fs::read_dir(directory) {
            Ok(entries) => entries.into_iter().any(|entry| match entry {
                Ok(entry) => entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.parse::<PartId>().is_ok()),
                Err(_) => true,
            }),
            Err(error) => !is_missing(&error),
        })
}

/// Names of all profile directories of `home`, sorted.
pub(crate) fn profile_names(home: &Path) -> ProjectMemoryResult<Vec<String>> {
    let profiles = home.join("profiles");
    let entries = match std::fs::read_dir(&profiles) {
        Ok(entries) => entries,
        Err(error) if is_missing(&error) => return Ok(Vec::new()),
        Err(error) => return Err(ProjectMemoryError::io(&profiles, error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| ProjectMemoryError::io(&profiles, error))?;
        if let Some(name) = entry.file_name().to_str()
            && is_valid_profile_name(name)
            && entry.path().is_dir()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// Whether `folder` has a Harwness directory of its own. The harw home is none,
/// although it usually has the same name.
pub(crate) fn has_harwness_directory(folder: &Path, home: &Path) -> io::Result<bool> {
    let names = [project_dir_name(), HOME_DIR_NAME];
    let distinct = if names[0] == names[1] {
        &names[..1]
    } else {
        &names[..]
    };
    for name in distinct {
        let path = folder.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) if std::fs::canonicalize(&path).is_ok_and(|target| target == home) => {}
            Ok(_) => return Ok(true),
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// Absolute path of `path`, without symbolic links if it exists.
pub(crate) fn canonical_or_absolute(path: &Path) -> ProjectMemoryResult<PathBuf> {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .map_err(|error| ProjectMemoryError::io(path, error))
}

/// Creates `components` below the existing `base` as real, private (`0700`)
/// directories. A symbolic link on the way is refused.
pub(crate) fn private_dir_beneath(
    base: &Path,
    components: &[&str],
) -> ProjectMemoryResult<PathBuf> {
    let mut directory = base.to_path_buf();
    for component in components {
        directory.push(component);
        let result = match DirBuilder::new().mode(0o700).create(&directory) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
            _ => std::fs::symlink_metadata(&directory),
        };
        let meta = result.map_err(|error| ProjectMemoryError::io(&directory, error))?;
        if !meta.is_dir() {
            return Err(ProjectMemoryError::FolderRefused {
                path: directory,
                reason: "a real directory is required here",
            });
        }
        std::fs::set_permissions(&directory, Permissions::from_mode(0o700))
            .map_err(|error| ProjectMemoryError::io(&directory, error))?;
    }
    Ok(directory)
}

/// Verifies the directory that holds the parts of `principal`: its profile
/// directory, or the instance directory of a hosted assistant.
pub(crate) fn check_part_base(
    home: &Path,
    principal: &UiaPrincipal,
    base: &Path,
) -> ProjectMemoryResult<()> {
    let refused = |reason| {
        Err(ProjectMemoryError::FolderRefused {
            path: base.to_path_buf(),
            reason,
        })
    };
    if !base.is_absolute() || !base.is_dir() {
        return refused("the storage folder of the assistant does not exist");
    }
    if let Some(profile) = principal.profile() {
        let expected = canonical_or_absolute(&profile_dir(home, profile)?)?;
        if canonical_or_absolute(base)? != expected {
            return refused("it is not the storage folder of this assistant");
        }
    }
    Ok(())
}

pub(crate) fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Reads at most `limit` bytes; `None` if there is more.
pub(crate) fn read_capped(file: File, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let cap = u64::try_from(limit).unwrap_or(u64::MAX);
    let mut buffer = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut buffer)?;
    Ok((buffer.len() <= limit).then_some(buffer))
}

fn damaged(path: &Path, reason: impl Into<String>) -> ProjectMemoryError {
    ProjectMemoryError::RegistryDamaged {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}
