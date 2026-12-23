//! Creating, relinking and deleting isolated projects.
//!
//! The registry is the journal: an unfinished step is a field of the record and
//! is saved together with it. Sessions, `part.v1`, keys and jobs belong to
//! other crates. They do their work between the calls and confirm it with the
//! [`OperationId`]. Every step can be repeated, so after a restart
//! [`pending_operations`] says what to continue.
//!
//! ```text
//! create  begin_create → prepare_create → (part.v1, first session route) → activate_create
//!                                                   abort_create, while not activated
//! relink  begin_relink → (rewrite session metadata) → confirm_relink_sessions → finish_relink
//! delete  begin_delete → (release, jobs, readers, keys) → confirm_part_teardown → finish_delete
//!         afterwards optionally start_empty_part
//! ```

use std::fs::{File, symlink_metadata};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::eligibility::{OwnTraces, Search};
use super::id::update_field;
use super::policy::{policy_mut, require_open};
use super::{
    EligibleFolder, FolderIdentity, MAX_FORMER_ROOTS, MAX_SEARCH_ENTRIES, OperationId, PartState,
    ProjectId, ProjectMemoryMode, ProjectRecord, ProjectRegistry, RegistryLimit, SessionInventory,
    Stops, UiaPolicy, UiaPrincipal, check_part_base, check_revision, is_clean_absolute, is_missing,
    is_valid_name, private_dir_beneath, profile_names, with_registry, with_registry_and_bases,
};
use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::{PROJECT_PARTS_DIR, profile_dir, project_parts_dir};
use crate::project::project_key;
use crate::project_memory::marker::{self, MarkerState};
use crate::project_memory::{PART_LOCK_FILE, PART_STATE_PREFIX, PartLayout, protection};
use crate::trust::TrustStore;

/// Most targets of one unfinished relink.
const MAX_MOVED: usize = 16;
const MAX_REQUEST_ID_BYTES: usize = 128;
const REQUEST_DOMAIN: &[u8] = b"harw-project-create/v1\0";

/// Unfinished create or relink of a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PendingOperation {
    /// The project is not usable yet.
    Create {
        /// The operation.
        operation: OperationId,
        /// Directory that will hold the part: profile or instance directory.
        part_base: PathBuf,
    },
    /// The project has a new folder, but not everything follows it yet.
    Relink {
        /// The operation. A new target gets a new one, so that a late
        /// confirmation for the former target has no effect.
        operation: OperationId,
        /// All session metadata names the new folder.
        sessions_done: bool,
        /// All owner-side settings lie under the new key.
        settings_done: bool,
        /// The moves in order; the last target is the registered folder.
        moved: Vec<MovedRoot>,
    },
}

/// One step of a relink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MovedRoot {
    /// Former project folder.
    pub from: PathBuf,
    /// New project folder.
    pub to: PathBuf,
}

/// Delete of one part. Stays in the policy until a new part is started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingDelete {
    /// The operation.
    pub operation: OperationId,
    /// The owner also chose to delete the chats.
    pub include_chats: bool,
    /// Release, jobs, readers and keys have been closed elsewhere.
    pub teardown_done: bool,
}

/// The owner's choices for a new isolated project.
#[derive(Debug, Clone)]
pub struct CreateIsolated {
    /// Folder of the project.
    pub folder: PathBuf,
    /// Display name.
    pub name: String,
    /// Identifies the request; repeating it creates nothing new.
    pub request_id: String,
    /// The assistant that creates the project.
    pub principal: UiaPrincipal,
    /// See [`UiaPolicy::read_general`].
    pub read_general: bool,
    /// See [`UiaPolicy::include_unknown_origin`].
    pub include_unknown_origin: bool,
    /// See [`UiaPolicy::read_projects`].
    pub read_projects: bool,
    /// See [`UiaPolicy::released`].
    pub released: bool,
    /// Profile directory, or the instance directory of a hosted assistant.
    pub part_base: PathBuf,
}

/// What another crate has to do for a relink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkWork {
    /// The project.
    pub project: ProjectId,
    /// The operation to confirm.
    pub operation: OperationId,
    /// Revision of the project, for a further [`begin_relink`].
    pub revision: u64,
    /// Every former folder with its current one.
    pub roots: Vec<RelinkedRoot>,
    /// Session metadata has been confirmed.
    pub sessions_done: bool,
    moved: Vec<MovedRoot>,
}

/// One folder of a relinked project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkedRoot {
    /// Former folder.
    pub old_root: PathBuf,
    /// Key of the former folder.
    pub old_key: String,
    /// Current folder.
    pub new_root: PathBuf,
    /// Key of the current folder.
    pub new_key: String,
}

impl RelinkWork {
    fn of(record: &ProjectRecord) -> Option<Self> {
        let Some(PendingOperation::Relink {
            operation,
            sessions_done,
            moved,
            ..
        }) = &record.pending
        else {
            return None;
        };
        Some(Self {
            project: record.id.clone(),
            operation: operation.clone(),
            revision: record.revision,
            roots: relinked_roots(record, moved),
            sessions_done: *sessions_done,
            moved: moved.clone(),
        })
    }

    /// The new place of a recorded `cwd` or `project_root`; `None` if it stays.
    /// Applying it again to its own result changes nothing.
    #[must_use]
    pub fn rebase(&self, path: &Path) -> Option<PathBuf> {
        let mut current = path.to_path_buf();
        for step in &self.moved {
            if let Some(next) = rebased(&current, &step.from, &step.to) {
                current = next;
            }
        }
        (current != path).then_some(current)
    }
}

/// An operation to continue, as listed by [`pending_operations`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingWork {
    /// Continue with [`prepare_create`] or end it with [`abort_create`].
    Create {
        /// The project.
        project: ProjectId,
        /// The operation.
        operation: OperationId,
        /// Its folder.
        root: PathBuf,
    },
    /// Continue with the session metadata or [`finish_relink`].
    Relink(RelinkWork),
    /// Continue with the teardown or [`finish_delete`].
    Delete {
        /// The project.
        project: ProjectId,
        /// The assistant whose part is deleted.
        principal: UiaPrincipal,
        /// The journaled delete.
        delete: PendingDelete,
    },
}

/// Starts a new isolated project. It is registered but locked until
/// [`activate_create`].
///
/// Repeating a request returns the existing record, whatever happened to the
/// project since.
///
/// # Errors
/// - [`ProjectMemoryError::RequestConflict`]: the request ID was used with other
///   values.
/// - [`ProjectMemoryError::IsolationRefused`],
///   [`ProjectMemoryError::FolderRefused`]: see [`super::check_isolation`].
/// - [`ProjectMemoryError::LimitReached`] and invalid values.
pub fn begin_create(
    home: &Path,
    request: &CreateIsolated,
    sessions: &SessionInventory,
) -> ProjectMemoryResult<ProjectRecord> {
    begin_create_with(
        home,
        request,
        sessions,
        &Stops::system(),
        MAX_SEARCH_ENTRIES,
    )
}

pub(super) fn begin_create_with(
    home: &Path,
    request: &CreateIsolated,
    sessions: &SessionInventory,
    stops: &Stops,
    max_entries: usize,
) -> ProjectMemoryResult<ProjectRecord> {
    if !is_valid_name(&request.name) {
        return Err(ProjectMemoryError::InvalidName);
    }
    request.principal.validate()?;
    if !(1..=MAX_REQUEST_ID_BYTES).contains(&request.request_id.len())
        || !request
            .request_id
            .bytes()
            .all(|byte| byte.is_ascii_graphic())
    {
        return Err(ProjectMemoryError::InvalidId { kind: "request" });
    }
    if request.include_unknown_origin && !request.read_general {
        return Err(ProjectMemoryError::InvalidPolicy);
    }
    let digest = request_digest(request);
    let bases = [request.part_base.clone()];

    let registry = ProjectRegistry::load_with_part_bases(home, &bases)?.into_registry(home);
    if let Some(record) = repeated(&registry, request, &digest)? {
        return Ok(record);
    }
    check_part_base(home, &request.principal, &request.part_base)?;
    if !is_clean_absolute(&request.part_base) || request.part_base.to_str().is_none() {
        return Err(ProjectMemoryError::FolderRefused {
            path: request.part_base.clone(),
            reason: "the storage folder needs a plain absolute UTF-8 path",
        });
    }
    // The walk can take long and must not block other projects.
    let walked = Search {
        home,
        stops,
        registry: &registry,
        sessions,
        own: None,
    }
    .check(&request.folder, Some(max_entries))?;

    with_registry_and_bases(home, &bases, |registry| {
        if let Some(record) = repeated(registry, request, &digest)? {
            return Ok(record);
        }
        let folder = Search {
            home,
            stops,
            registry,
            sessions,
            own: None,
        }
        .check(&request.folder, None)?;
        if folder != walked {
            return Err(ProjectMemoryError::ContextChanged);
        }
        let EligibleFolder {
            root,
            identity:
                FolderIdentity {
                    owner_uid,
                    device,
                    inode,
                },
            git_common_dir,
        } = folder;
        let record = ProjectRecord {
            id: ProjectId::random()?,
            name: request.name.clone(),
            memory: ProjectMemoryMode::Isolated,
            canonical_root: root,
            owner_uid,
            device,
            inode,
            git_common_dir,
            included_roots: Vec::new(),
            former_roots: Vec::new(),
            revision: 1,
            created_by_request: Some(request.request_id.clone()),
            request_digest: Some(digest.clone()),
            completed: None,
            pending: Some(PendingOperation::Create {
                operation: OperationId::random()?,
                part_base: request.part_base.clone(),
            }),
            policies: vec![UiaPolicy {
                read_general: request.read_general,
                include_unknown_origin: request.include_unknown_origin,
                read_projects: request.read_projects,
                released: request.released,
                ..UiaPolicy::new(request.principal.clone())
            }],
        };
        registry.insert(record.clone())?;
        Ok(record)
    })
}

/// The record an earlier call with the same request ID created.
fn repeated(
    registry: &ProjectRegistry,
    request: &CreateIsolated,
    digest: &str,
) -> ProjectMemoryResult<Option<ProjectRecord>> {
    let Some(record) = registry
        .records()
        .iter()
        .find(|record| record.created_by_request.as_ref() == Some(&request.request_id))
    else {
        return Ok(None);
    };
    if record.request_digest.as_deref() == Some(digest) {
        Ok(Some(record.clone()))
    } else {
        Err(ProjectMemoryError::RequestConflict)
    }
}

/// Everything the owner chose, so that a repetition is recognised even after
/// the project was renamed, moved or given other rights.
fn request_digest(request: &CreateIsolated) -> String {
    // A folder that is gone by now can only be repeated under its own path.
    let folder = std::fs::canonicalize(&request.folder).unwrap_or_else(|_| request.folder.clone());
    let mut hasher = blake3::Hasher::new();
    hasher.update(REQUEST_DOMAIN);
    update_field(&mut hasher, folder.as_os_str().as_encoded_bytes());
    update_field(&mut hasher, request.name.as_bytes());
    request.principal.update(&mut hasher);
    update_field(
        &mut hasher,
        request.part_base.as_os_str().as_encoded_bytes(),
    );
    hasher.update(&[
        u8::from(request.read_general),
        u8::from(request.include_unknown_origin),
        u8::from(request.read_projects),
        u8::from(request.released),
    ]);
    hasher.finalize().to_hex().to_string()
}

/// Creates everything the project needs before it is used: the part directory,
/// the protection entries and the marker. Returns where the caller writes
/// `part.v1` next.
///
/// The part directory stays empty: content without `part.v1` counts as a damaged
/// part, so [`crate::ProjectHome::ensure`] may only follow `part.v1`.
///
/// # Errors
/// - [`ProjectMemoryError::OperationMismatch`]: `operation` is not the open
///   creation.
/// - [`ProjectMemoryError::ContextChanged`]: the folder was replaced.
/// - [`ProjectMemoryError::SettingsConflict`] or a file system error.
pub fn prepare_create(
    home: &Path,
    id: &ProjectId,
    operation: &OperationId,
) -> ProjectMemoryResult<PartLayout> {
    with_registry(home, |registry| {
        let record = registry.existing(id)?;
        let (principal, part_base) = open_create(record, operation)?;
        if !record.root_matches() {
            return Err(ProjectMemoryError::ContextChanged);
        }
        check_part_base(home, principal, part_base)?;
        let part = record.part_id(principal);
        let directory = private_dir_beneath(part_base, &[PROJECT_PARTS_DIR, part.as_str()])?;
        protection::protect_record(home, record)?;
        marker::write(&record.canonical_root, id)?;
        Ok(PartLayout::at(directory))
    })
}

/// Makes the prepared project usable. Call it after `part.v1` and the route of
/// the first session are durable.
///
/// # Errors
/// - [`ProjectMemoryError::OperationPending`]: [`prepare_create`] has not
///   finished.
/// - Otherwise as [`prepare_create`].
pub fn activate_create(
    home: &Path,
    id: &ProjectId,
    operation: &OperationId,
) -> ProjectMemoryResult<ProjectRecord> {
    with_registry(home, |registry| {
        let record = registry.existing_mut(id)?;
        if is_completed(record, operation) {
            return Ok(record.clone());
        }
        let (principal, part_base) = open_create(record, operation)?;
        if !record.root_matches() {
            return Err(ProjectMemoryError::ContextChanged);
        }
        let part = project_parts_dir(part_base).join(record.part_id(principal).as_str());
        let prepared = is_real_directory(&part)
            && marker::read(&record.canonical_root) == MarkerState::Names(id.clone())
            && protection::is_record_protected(home, record)?;
        if !prepared {
            return Err(ProjectMemoryError::OperationPending);
        }
        complete(record, operation)
    })
}

/// Gives up a creation that was not activated and removes what
/// [`prepare_create`] left behind. The folder is a new one again.
///
/// # Errors
/// [`ProjectMemoryError::OperationMismatch`] once the project is active.
pub fn abort_create(
    home: &Path,
    id: &ProjectId,
    operation: &OperationId,
) -> ProjectMemoryResult<()> {
    with_registry(home, |registry| {
        let record = registry.existing(id)?;
        let (principal, part_base) = open_create(record, operation)?;
        marker::remove(&record.canonical_root, id)?;
        protection::remove_entries(home, id)?;
        let parts = project_parts_dir(part_base);
        let part = parts.join(record.part_id(principal).as_str());
        if is_real_directory(&part) {
            std::fs::remove_dir_all(&part).map_err(|error| ProjectMemoryError::io(&part, error))?;
        }
        // Only succeeds if no other part exists.
        let _ = std::fs::remove_dir(parts);
        registry.records.retain(|record| record.id != *id);
        Ok(())
    })
}

fn open_create<'a>(
    record: &'a ProjectRecord,
    operation: &OperationId,
) -> ProjectMemoryResult<(&'a UiaPrincipal, &'a Path)> {
    match (&record.pending, record.policies.first()) {
        (
            Some(PendingOperation::Create {
                operation: open,
                part_base,
            }),
            Some(policy),
        ) if open == operation => Ok((&policy.principal, part_base.as_path())),
        _ => Err(ProjectMemoryError::OperationMismatch),
    }
}

/// Links the isolated project `id` to `new_folder` after it was moved or
/// replaced. The project is locked until [`finish_relink`].
///
/// While a relink is open, a further call names another target. The same folder
/// is allowed, for a directory that was replaced in place.
///
/// The project's own sessions in `sessions` do not count against the folder. In
/// a current or former folder of the project neither do the ordinary projects
/// registered inside it; they stay as they are.
///
/// # Errors
/// - [`ProjectMemoryError::IsolationRefused`]: the new folder belongs to
///   another project.
/// - [`ProjectMemoryError::FolderRefused`]: it is unusable, or lies inside a
///   former folder of the project or around it.
/// - [`ProjectMemoryError::RevisionConflict`],
///   [`ProjectMemoryError::NotIsolated`],
///   [`ProjectMemoryError::OperationPending`] during creation.
pub fn begin_relink(
    home: &Path,
    id: &ProjectId,
    expected_revision: u64,
    new_folder: &Path,
    sessions: &SessionInventory,
) -> ProjectMemoryResult<RelinkWork> {
    begin_relink_with(
        home,
        id,
        expected_revision,
        new_folder,
        sessions,
        &Stops::system(),
        MAX_SEARCH_ENTRIES,
    )
}

pub(super) fn begin_relink_with(
    home: &Path,
    id: &ProjectId,
    expected_revision: u64,
    new_folder: &Path,
    sessions: &SessionInventory,
    stops: &Stops,
    max_entries: usize,
) -> ProjectMemoryResult<RelinkWork> {
    let check = |registry: &ProjectRegistry,
                 max_entries: Option<usize>|
     -> ProjectMemoryResult<EligibleFolder> {
        let record = relinkable(registry, id, expected_revision)?;
        let target = std::fs::canonicalize(new_folder)
            .map_err(|error| ProjectMemoryError::io(new_folder, error))?;
        let own = OwnTraces::collect(home, registry, record, &target)?;
        let folder = Search {
            home,
            stops,
            registry,
            sessions,
            own: Some(&own),
        }
        .check(&target, max_entries)?;
        // Otherwise a path could belong to the old and the new folder, and a
        // repeated rewrite of the session metadata would move it twice.
        let overlaps = |former: &Path| {
            former != target && (former.starts_with(&target) || target.starts_with(former))
        };
        if overlaps(&record.canonical_root)
            || former_moves(record)
                .iter()
                .any(|step| overlaps(&step.from) || overlaps(&step.to))
        {
            return Err(ProjectMemoryError::FolderRefused {
                path: target,
                reason: "it lies inside a former folder of the project or contains one",
            });
        }
        Ok(folder)
    };
    let registry = ProjectRegistry::load(home)?.into_registry(home);
    let walked = check(&registry, Some(max_entries))?;

    with_registry(home, |registry| {
        let folder = check(registry, None)?;
        if folder != walked {
            return Err(ProjectMemoryError::ContextChanged);
        }
        let record = registry.existing_mut(id)?;
        let mut moved = former_moves(record).to_vec();
        if moved.len() >= MAX_MOVED {
            return Err(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::RelinkTargets,
                max: MAX_MOVED,
            });
        }
        let former = std::mem::replace(&mut record.canonical_root, folder.root.clone());
        for included in &mut record.included_roots {
            if let Some(path) = rebased(included, &former, &folder.root) {
                *included = path;
            }
        }
        record
            .former_roots
            .retain(|root| *root != former && *root != folder.root);
        if former != folder.root {
            record.former_roots.push(former.clone());
        }
        let surplus = record.former_roots.len().saturating_sub(MAX_FORMER_ROOTS);
        record.former_roots.drain(..surplus);
        record.owner_uid = folder.identity.owner_uid;
        record.device = folder.identity.device;
        record.inode = folder.identity.inode;
        record.git_common_dir = folder.git_common_dir;
        moved.push(MovedRoot {
            from: former,
            to: folder.root,
        });
        record.pending = Some(PendingOperation::Relink {
            operation: OperationId::random()?,
            sessions_done: false,
            settings_done: false,
            moved,
        });
        record.bump()?;
        RelinkWork::of(record).ok_or(ProjectMemoryError::OperationMismatch)
    })
}

/// The open relink of a project, for example after a restart.
///
/// # Errors
/// [`ProjectMemoryError::UnknownProject`] or
/// [`ProjectMemoryError::RegistryDamaged`].
pub fn pending_relink(home: &Path, id: &ProjectId) -> ProjectMemoryResult<Option<RelinkWork>> {
    let registry = ProjectRegistry::load(home)?.into_registry(home);
    Ok(RelinkWork::of(registry.existing(id)?))
}

/// Confirms that the metadata of every session of every part of the project
/// names the new folder and key.
///
/// # Errors
/// [`ProjectMemoryError::OperationMismatch`] if a newer target was chosen.
pub fn confirm_relink_sessions(
    home: &Path,
    id: &ProjectId,
    operation: &OperationId,
) -> ProjectMemoryResult<()> {
    with_registry(home, |registry| {
        let record = registry.existing_mut(id)?;
        if is_completed(record, operation) {
            return Ok(());
        }
        match &mut record.pending {
            Some(PendingOperation::Relink {
                operation: open,
                sessions_done,
                ..
            }) if *open == *operation => {
                if *sessions_done {
                    return Ok(());
                }
                *sessions_done = true;
            }
            _ => return Err(ProjectMemoryError::OperationMismatch),
        }
        record.bump()
    })
}

/// Completes a relink: moves the owner-side settings of every profile to the
/// new key, removes the trust decisions for the old and new folder, protects
/// and marks the new folder, and unlocks the project.
///
/// A marker in the old folder stays: if that folder still exists, it is a copy
/// and remains locked.
///
/// # Errors
/// - [`ProjectMemoryError::OperationPending`]: sessions are not confirmed.
/// - [`ProjectMemoryError::SettingsConflict`]: both the old and the new key
///   have settings; the owner has to remove one of them.
/// - [`ProjectMemoryError::ContextChanged`]: the new folder was replaced; choose
///   it again.
pub fn finish_relink(
    home: &Path,
    id: &ProjectId,
    operation: &OperationId,
) -> ProjectMemoryResult<ProjectRecord> {
    // Two writes, so that an interruption between them is not repeated from the
    // start and a new target in between is noticed.
    with_registry(home, |registry| {
        let record = registry.existing_mut(id)?;
        if is_completed(record, operation) {
            return Ok(());
        }
        let work = confirmed_relink(record, operation)?;
        move_settings(home, id, &work.roots)?;
        if let Some(PendingOperation::Relink { settings_done, .. }) = &mut record.pending
            && !*settings_done
        {
            *settings_done = true;
            record.bump()?;
        }
        Ok(())
    })?;
    with_registry(home, |registry| {
        let record = registry.existing_mut(id)?;
        if is_completed(record, operation) {
            return Ok(record.clone());
        }
        let work = confirmed_relink(record, operation)?;
        if !matches!(
            record.pending,
            Some(PendingOperation::Relink {
                settings_done: true,
                ..
            })
        ) {
            return Err(ProjectMemoryError::OperationPending);
        }
        remove_trust(home, record, &work.roots)?;
        protection::protect_record(home, record)?;
        marker::write(&record.canonical_root, id)?;
        complete(record, operation)
    })
}

/// The open relink `operation`, if its sessions are confirmed and the folder is
/// still the chosen one.
fn confirmed_relink(
    record: &ProjectRecord,
    operation: &OperationId,
) -> ProjectMemoryResult<RelinkWork> {
    let work = RelinkWork::of(record)
        .filter(|work| work.operation == *operation)
        .ok_or(ProjectMemoryError::OperationMismatch)?;
    if !work.sessions_done {
        return Err(ProjectMemoryError::OperationPending);
    }
    if !record.root_matches() {
        return Err(ProjectMemoryError::ContextChanged);
    }
    Ok(work)
}

fn relinkable<'a>(
    registry: &'a ProjectRegistry,
    id: &ProjectId,
    expected_revision: u64,
) -> ProjectMemoryResult<&'a ProjectRecord> {
    let record = registry.existing(id)?;
    check_revision(record, expected_revision)?;
    if !record.is_isolated() {
        return Err(ProjectMemoryError::NotIsolated);
    }
    if matches!(record.pending, Some(PendingOperation::Create { .. })) {
        return Err(ProjectMemoryError::OperationPending);
    }
    Ok(record)
}

fn former_moves(record: &ProjectRecord) -> &[MovedRoot] {
    match &record.pending {
        Some(PendingOperation::Relink { moved, .. }) => moved,
        _ => &[],
    }
}

fn rebased(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    Some(if rest.as_os_str().is_empty() {
        to.to_path_buf()
    } else {
        to.join(rest)
    })
}

/// Follows every current folder back through the moves.
fn relinked_roots(record: &ProjectRecord, moved: &[MovedRoot]) -> Vec<RelinkedRoot> {
    let mut found: Vec<RelinkedRoot> = Vec::new();
    for current in record.roots() {
        let mut path = current.to_path_buf();
        for step in moved.iter().rev() {
            let Some(former) = rebased(&path, &step.to, &step.from) else {
                break;
            };
            path = former;
            if path != current && !found.iter().any(|root| root.old_root == path) {
                found.push(RelinkedRoot {
                    old_key: project_key(&path),
                    old_root: path.clone(),
                    new_key: project_key(current),
                    new_root: current.to_path_buf(),
                });
            }
        }
    }
    found
}

/// Renames the settings directories in every profile. An old one that is gone
/// has been moved before.
fn move_settings(home: &Path, id: &ProjectId, roots: &[RelinkedRoot]) -> ProjectMemoryResult<()> {
    for profile in profile_names(home)? {
        let projects = profile_dir(home, &profile)?.join("projects");
        let mut renamed = false;
        for root in roots {
            if root.old_key == root.new_key {
                continue;
            }
            let old = projects.join(&root.old_key);
            let new = projects.join(&root.new_key);
            if !entry_exists(&old)? {
                continue;
            }
            if entry_exists(&new)? {
                // Another checkout of the repository already has the entry that
                // both directories need; it carries no settings of the owner.
                let redundant = [&new, &old]
                    .into_iter()
                    .find(|directory| protection::is_only_protection(directory, id))
                    .ok_or_else(|| ProjectMemoryError::SettingsConflict { path: new.clone() })?;
                std::fs::remove_dir_all(redundant)
                    .map_err(|error| ProjectMemoryError::io(redundant, error))?;
                if *redundant == old {
                    continue;
                }
            }
            std::fs::rename(&old, &new).map_err(|error| ProjectMemoryError::io(&old, error))?;
            renamed = true;
        }
        if renamed {
            sync_directory(&projects)?;
        }
    }
    Ok(())
}

/// The new folder needs a new trust decision, and the old one keeps none.
fn remove_trust(
    home: &Path,
    record: &ProjectRecord,
    roots: &[RelinkedRoot],
) -> ProjectMemoryResult<()> {
    // Not `untrust_project`: it resolves the path first, and a former folder may
    // be a symbolic link by now.
    let mut store = TrustStore::load(home)?;
    let mut removed = false;
    for root in roots
        .iter()
        .map(|root| root.old_root.as_path())
        .chain(record.roots())
    {
        removed |= store.remove(root);
    }
    if removed {
        store.save()?;
    }
    Ok(())
}

/// Starts deleting the part of `principal`. From this write on the part has no
/// rights and no release, and nothing may open it. Other assistants keep theirs.
///
/// # Errors
/// - [`ProjectMemoryError::NameMismatch`]: `confirm_name` is not exactly the
///   name of the project.
/// - [`ProjectMemoryError::PartNotActive`]: a delete has already started.
/// - [`ProjectMemoryError::RevisionConflict`],
///   [`ProjectMemoryError::NotIsolated`],
///   [`ProjectMemoryError::OperationPending`].
pub fn begin_delete(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    expected_revision: u64,
    confirm_name: &str,
    include_chats: bool,
) -> ProjectMemoryResult<OperationId> {
    principal.validate()?;
    with_registry(home, |registry| {
        let record = registry.at_revision(id, expected_revision)?;
        require_open(record)?;
        if record.effective_policy(principal).part_state != PartState::Active {
            return Err(ProjectMemoryError::PartNotActive);
        }
        if confirm_name != record.name {
            return Err(ProjectMemoryError::NameMismatch);
        }
        let operation = OperationId::random()?;
        let policy = policy_mut(record, principal)?;
        policy.raise_epoch()?;
        *policy = UiaPolicy {
            release_epoch: policy.release_epoch,
            part_state: PartState::Deleting,
            deletion: Some(PendingDelete {
                operation: operation.clone(),
                include_chats,
                teardown_done: false,
            }),
            ..UiaPolicy::new(principal.clone())
        };
        record.bump()?;
        Ok(operation)
    })
}

/// Confirms that jobs, readers, keys and, if chosen, chats of the part are gone.
///
/// # Errors
/// [`ProjectMemoryError::OperationMismatch`] for another operation.
pub fn confirm_part_teardown(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    operation: &OperationId,
) -> ProjectMemoryResult<()> {
    with_registry(home, |registry| {
        let record = registry.existing_mut(id)?;
        let deletion = policy_mut_existing(record, principal)?
            .deletion
            .as_mut()
            .filter(|deletion| deletion.operation == *operation)
            .ok_or(ProjectMemoryError::OperationMismatch)?;
        if !deletion.teardown_done {
            deletion.teardown_done = true;
            record.bump()?;
        }
        Ok(())
    })
}

/// Removes the content of the part and records it as deleted. `part.v1` and its
/// companions stay as a tombstone. The project stays isolated.
///
/// For a hosted assistant the caller must pass its verified instance directory:
/// this crate can only see whether the part exists there. If the assistant never
/// used its part, the caller first creates the part there; until then the delete
/// stays open and is listed by [`pending_operations`].
///
/// # Errors
/// - [`ProjectMemoryError::OperationPending`]: the teardown is not confirmed.
/// - [`ProjectMemoryError::FolderRefused`]: `part_base` is not the storage folder
///   of the assistant, or a hosted assistant has no such part there.
/// - [`ProjectMemoryError::OperationMismatch`], or a file system error; the
///   part then stays closed and the call can be repeated.
pub fn finish_delete(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    operation: &OperationId,
    part_base: &Path,
) -> ProjectMemoryResult<ProjectRecord> {
    check_part_base(home, principal, part_base)?;
    with_registry(home, |registry| {
        let record = registry.existing_mut(id)?;
        let part = project_parts_dir(part_base).join(record.part_id(principal).as_str());
        let policy = policy_mut_existing(record, principal)?;
        if deletable(policy, operation)? == PartState::Deleting {
            // Under the lock: a second caller that resumes the same delete must
            // not still be removing files when a new part is started.
            if !empty_part(&part)? && principal.profile().is_none() {
                // Nothing else shows that this is the right instance directory.
                return Err(ProjectMemoryError::FolderRefused {
                    path: part_base.to_path_buf(),
                    reason: "it has no isolated memory of this assistant for the project",
                });
            }
            policy.part_state = PartState::Deleted;
            record.bump()?;
        }
        Ok(record.clone())
    })
}

/// Starts a new, empty part after a delete, with every switch off.
///
/// # Errors
/// [`ProjectMemoryError::PartNotActive`] unless the part is deleted; otherwise
/// as [`super::update_policy`].
pub fn start_empty_part(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    expected_revision: u64,
) -> ProjectMemoryResult<ProjectRecord> {
    principal.validate()?;
    with_registry(home, |registry| {
        let record = registry.at_revision(id, expected_revision)?;
        require_open(record)?;
        if record.effective_policy(principal).part_state != PartState::Deleted {
            return Err(ProjectMemoryError::PartNotActive);
        }
        let policy = policy_mut(record, principal)?;
        *policy = UiaPolicy {
            // Selections of the deleted part must not find the new one.
            release_epoch: policy.release_epoch,
            ..UiaPolicy::new(principal.clone())
        };
        record.bump()?;
        Ok(record.clone())
    })
}

/// Everything that was interrupted, for continuation after a restart.
///
/// # Errors
/// [`ProjectMemoryError::RegistryDamaged`]; a missing registry is an empty list.
pub fn pending_operations(home: &Path) -> ProjectMemoryResult<Vec<PendingWork>> {
    let registry = ProjectRegistry::load(home)?.into_registry(home);
    let mut found = Vec::new();
    for record in registry.records() {
        if let Some(PendingOperation::Create { operation, .. }) = &record.pending {
            found.push(PendingWork::Create {
                project: record.id.clone(),
                operation: operation.clone(),
                root: record.canonical_root.clone(),
            });
        }
        found.extend(RelinkWork::of(record).map(PendingWork::Relink));
        for policy in &record.policies {
            if policy.part_state == PartState::Deleting
                && let Some(delete) = &policy.deletion
            {
                found.push(PendingWork::Delete {
                    project: record.id.clone(),
                    principal: policy.principal.clone(),
                    delete: delete.clone(),
                });
            }
        }
    }
    Ok(found)
}

/// State of a part whose confirmed delete is `operation`.
fn deletable(policy: &UiaPolicy, operation: &OperationId) -> ProjectMemoryResult<PartState> {
    match &policy.deletion {
        Some(deletion) if deletion.operation == *operation => {
            if deletion.teardown_done {
                Ok(policy.part_state)
            } else {
                Err(ProjectMemoryError::OperationPending)
            }
        }
        _ => Err(ProjectMemoryError::OperationMismatch),
    }
}

fn policy_mut_existing<'a>(
    record: &'a mut ProjectRecord,
    principal: &UiaPrincipal,
) -> ProjectMemoryResult<&'a mut UiaPolicy> {
    record
        .policies
        .iter_mut()
        .find(|policy| policy.principal == *principal)
        .ok_or(ProjectMemoryError::OperationMismatch)
}

/// Removes everything in the part directory except `part.v1*` and the lock file,
/// which a waiting process may still have open. `false` if there
/// is no such directory.
fn empty_part(part: &Path) -> ProjectMemoryResult<bool> {
    match symlink_metadata(part) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(ProjectMemoryError::FolderRefused {
                path: part.to_path_buf(),
                reason: "the isolated part is not a real directory",
            });
        }
        Err(error) if is_missing(&error) => return Ok(false),
        Err(error) => return Err(ProjectMemoryError::io(part, error)),
    }
    let entries = std::fs::read_dir(part).map_err(|error| ProjectMemoryError::io(part, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| ProjectMemoryError::io(part, error))?;
        let name = entry.file_name();
        if name == PART_LOCK_FILE
            || name
                .as_encoded_bytes()
                .starts_with(PART_STATE_PREFIX.as_bytes())
        {
            continue;
        }
        let path = entry.path();
        entry
            .file_type()
            .and_then(|kind| {
                // A symbolic link is removed itself, never its target.
                if kind.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                }
            })
            .map_err(|error| ProjectMemoryError::io(&path, error))?;
    }
    sync_directory(part)?;
    Ok(true)
}

/// Ends the open create or relink.
fn complete(
    record: &mut ProjectRecord,
    operation: &OperationId,
) -> ProjectMemoryResult<ProjectRecord> {
    record.pending = None;
    record.completed = Some(operation.clone());
    record.bump()?;
    Ok(record.clone())
}

/// Whether `operation` already ended this way, so that its last step is being
/// repeated.
fn is_completed(record: &ProjectRecord, operation: &OperationId) -> bool {
    record.pending.is_none() && record.completed.as_ref() == Some(operation)
}

fn is_real_directory(path: &Path) -> bool {
    symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn entry_exists(path: &Path) -> ProjectMemoryResult<bool> {
    match symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(ProjectMemoryError::io(path, error)),
    }
}

fn sync_directory(directory: &Path) -> ProjectMemoryResult<()> {
    File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| ProjectMemoryError::io(directory, error))
}

pub(super) fn validate_pending(
    record: &ProjectRecord,
    pending: &PendingOperation,
) -> Result<(), &'static str> {
    let valid = match pending {
        PendingOperation::Create { part_base, .. } => {
            is_clean_absolute(part_base) && record.policies.len() == 1
        }
        PendingOperation::Relink { moved, .. } => {
            (1..=MAX_MOVED).contains(&moved.len())
                && moved
                    .iter()
                    .all(|step| is_clean_absolute(&step.from) && is_clean_absolute(&step.to))
                && moved
                    .last()
                    .is_some_and(|step| step.to == record.canonical_root)
        }
    };
    if valid {
        Ok(())
    } else {
        Err("an unfinished operation is contradictory")
    }
}
