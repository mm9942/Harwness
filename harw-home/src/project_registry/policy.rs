//! Memory policy of one assistant in one project, and the owner's changes to it.
//!
//! Every switch starts off. Changes compare the revision the caller saw, and a
//! change that would show more than before is recognisable with
//! [`PolicyChange::widens`], so that the caller can ask the owner first.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::operations::PendingDelete;
use super::{
    FolderIdentity, MAX_POLICIES, MAX_SELECTED, ProjectId, ProjectMemoryMode, ProjectRecord,
    ProjectRegistry, RegistryLimit, Stops, UiaPrincipal, canonical_or_absolute, common_dir,
    has_harwness_directory, is_valid_name, with_registry,
};
use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::project_memory::marker::{self, MarkerState};
use crate::project_memory::{Placement, ProjectMemoryState, place, protection};

/// Lifecycle of an isolated part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartState {
    /// Usable.
    Active,
    /// A delete has started; the part is closed.
    Deleting,
    /// The content is gone. The project stays isolated.
    Deleted,
}

/// A released project that was selected as a source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedSource {
    /// The source.
    pub project: ProjectId,
    /// Release the selection belongs to; a later release does not revive it.
    pub epoch: u64,
}

/// What one assistant may read in one project, and what others may read of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiaPolicy {
    /// The project may read general memory.
    pub read_general: bool,
    /// It may also read entries of unknown origin. Only with `read_general`.
    pub include_unknown_origin: bool,
    /// The project may read knowledge of other projects.
    pub read_projects: bool,
    /// Other projects of the same assistant may read this part.
    pub released: bool,
    /// Raised whenever a release ends.
    pub release_epoch: u64,
    /// Lifecycle of the part.
    pub part_state: PartState,
    /// The assistant this policy belongs to.
    pub principal: UiaPrincipal,
    /// Selected released sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<SelectedSource>,
    /// The delete that closed the part; kept until a new part is started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion: Option<PendingDelete>,
}

impl UiaPolicy {
    /// The policy of an assistant that has not been given any rights.
    #[must_use]
    pub fn new(principal: UiaPrincipal) -> Self {
        Self {
            read_general: false,
            include_unknown_origin: false,
            read_projects: false,
            released: false,
            release_epoch: 0,
            part_state: PartState::Active,
            principal,
            selected: Vec::new(),
            deletion: None,
        }
    }

    pub(super) fn raise_epoch(&mut self) -> ProjectMemoryResult<()> {
        self.release_epoch = self
            .release_epoch
            .checked_add(1)
            .filter(|epoch| i64::try_from(*epoch).is_ok())
            .ok_or(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::Revisions,
                max: usize::MAX,
            })?;
        Ok(())
    }
}

/// Requested switches; `None` leaves a switch as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PolicyChange {
    /// See [`UiaPolicy::read_general`].
    pub read_general: Option<bool>,
    /// See [`UiaPolicy::include_unknown_origin`].
    pub include_unknown_origin: Option<bool>,
    /// See [`UiaPolicy::read_projects`].
    pub read_projects: Option<bool>,
    /// See [`UiaPolicy::released`].
    pub released: Option<bool>,
}

impl PolicyChange {
    /// Whether the change turns on any switch that is off in `current`. Such a
    /// change needs the owner's confirmation.
    #[must_use]
    pub fn widens(&self, current: &UiaPolicy) -> bool {
        [
            (self.read_general, current.read_general),
            (self.include_unknown_origin, current.include_unknown_origin),
            (self.read_projects, current.read_projects),
            (self.released, current.released),
        ]
        .into_iter()
        .any(|(wanted, now)| wanted == Some(true) && !now)
    }

    fn apply(&self, policy: &mut UiaPolicy) -> ProjectMemoryResult<()> {
        if let Some(value) = self.read_general {
            policy.read_general = value;
            if !value {
                policy.include_unknown_origin = false;
            }
        }
        if let Some(value) = self.include_unknown_origin {
            policy.include_unknown_origin = value;
        }
        if policy.include_unknown_origin && !policy.read_general {
            return Err(ProjectMemoryError::InvalidPolicy);
        }
        if let Some(value) = self.read_projects {
            policy.read_projects = value;
        }
        if let Some(value) = self.released {
            if policy.released && !value {
                policy.raise_epoch()?;
            }
            policy.released = value;
        }
        Ok(())
    }
}

/// A project whose part other projects of the same assistant may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedProject {
    /// The project.
    pub id: ProjectId,
    /// Its display name.
    pub name: String,
    /// The current release.
    pub epoch: u64,
}

/// The owner's answer for a nested folder with its own Harwness directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedChoice {
    /// The folder belongs to the isolated project around it.
    Belongs,
    /// The folder is an ordinary project of its own.
    Ordinary,
}

/// Registers `root` as an ordinary project, so that it has a [`ProjectId`] for
/// origin labels and selections. This isolates nothing.
///
/// Repeating the call returns the existing record; so does a call for another
/// checkout of the same repository.
///
/// # Errors
/// [`ProjectMemoryError::FolderRefused`] if the folder belongs to an isolated
/// project or is locked, for example a worktree, a moved copy or a subfolder of
/// one: a record is never converted.
pub fn register_ordinary(
    home: &Path,
    root: &Path,
    name: &str,
) -> ProjectMemoryResult<ProjectRecord> {
    register_ordinary_with(home, root, name, &Stops::system())
}

pub(super) fn register_ordinary_with(
    home: &Path,
    root: &Path,
    name: &str,
    stops: &Stops,
) -> ProjectMemoryResult<ProjectRecord> {
    if !is_valid_name(name) {
        return Err(ProjectMemoryError::InvalidName);
    }
    let root = std::fs::canonicalize(root).map_err(|error| ProjectMemoryError::io(root, error))?;
    let harw_home = canonical_or_absolute(home)?;
    with_registry(home, |registry| {
        if let Some((record, nearest)) = registry.nearest(&root)
            && nearest == root
            && !record.is_isolated()
        {
            return Ok(record.clone());
        }
        // A new record would hide the marker or repository above it from the
        // resolution, so only a folder that is ordinary already gets one.
        let isolated = "it belongs to a project with isolated memory";
        match place(registry, &harw_home, &root, stops) {
            Placement::Ordinary(_) => {}
            Placement::Isolated(_) => return Err(refused(&root, isolated)),
            Placement::Locked { reason, .. } => {
                let reason = ProjectMemoryState::Locked(reason).reason();
                return Err(refused(&root, reason.unwrap_or(isolated)));
            }
        }
        // Another checkout of a registered repository is the same project.
        if let Ok(Some(common)) = common_dir(&root)
            && let Some(known) = registry.by_common_dir(&common)
            && !known.is_isolated()
        {
            return Ok(known.clone());
        }
        insert_ordinary(registry, root.clone(), name.to_owned())
    })
}

/// Adds the record of an ordinary project. The caller has checked that the
/// folder is ordinary, or has the owner's decision.
fn insert_ordinary(
    registry: &mut ProjectRegistry,
    root: PathBuf,
    name: String,
) -> ProjectMemoryResult<ProjectRecord> {
    let git_common_dir =
        common_dir(&root).map_err(|_| refused(&root, "its Git data cannot be verified"))?;
    if registry
        .records()
        .iter()
        .any(|known| known.is_isolated() && covers(known, git_common_dir.as_deref()))
    {
        return Err(refused(
            &root,
            "its repository belongs to a project with isolated memory",
        ));
    }
    if root.to_str().is_none() {
        return Err(refused(&root, "its path is not valid UTF-8"));
    }
    let FolderIdentity {
        owner_uid,
        device,
        inode,
    } = FolderIdentity::read(&root).map_err(|error| ProjectMemoryError::io(&root, error))?;
    let record = ProjectRecord {
        id: ProjectId::random()?,
        name,
        memory: ProjectMemoryMode::Ordinary,
        canonical_root: root,
        owner_uid,
        device,
        inode,
        // A path that TOML cannot hold only costs the link to later worktrees.
        git_common_dir: git_common_dir.filter(|path| path.to_str().is_some()),
        included_roots: Vec::new(),
        former_roots: Vec::new(),
        revision: 1,
        created_by_request: None,
        request_digest: None,
        completed: None,
        pending: None,
        policies: Vec::new(),
    };
    registry.insert(record.clone())?;
    Ok(record)
}

/// Changes the switches of `principal` in an isolated project.
///
/// Turning `read_general` off also turns `include_unknown_origin` off. Ending a
/// release takes effect with this write: it raises the epoch, so every
/// selection of the old release is unavailable, even after a new release.
///
/// # Errors
/// - [`ProjectMemoryError::NotIsolated`]: an ordinary project has no switches.
/// - [`ProjectMemoryError::RevisionConflict`],
///   [`ProjectMemoryError::OperationPending`],
///   [`ProjectMemoryError::PartNotActive`].
/// - [`ProjectMemoryError::InvalidPolicy`]: unknown origin without general.
pub fn update_policy(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    expected_revision: u64,
    change: PolicyChange,
) -> ProjectMemoryResult<ProjectRecord> {
    principal.validate()?;
    with_registry(home, |registry| {
        let record = registry.at_revision(id, expected_revision)?;
        require_open(record)?;
        let current = record.effective_policy(principal);
        require_active(&current)?;
        let mut wanted = current.clone();
        change.apply(&mut wanted)?;
        if wanted != current {
            *policy_mut(record, principal)? = wanted;
            record.bump()?;
        }
        Ok(record.clone())
    })
}

/// Selects the released project `source` for `principal` in project `id` and
/// pins its current release. Selecting it again adopts a newer release.
///
/// # Errors
/// [`ProjectMemoryError::SourceUnavailable`] for a source that is unknown,
/// ordinary, not released to this assistant, being changed, or `id` itself.
pub fn select_source(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    expected_revision: u64,
    source: &ProjectId,
) -> ProjectMemoryResult<ProjectRecord> {
    principal.validate()?;
    with_registry(home, |registry| {
        let epoch = registry
            .get(source)
            .filter(|record| record.id != *id)
            .and_then(|record| released_policy(record, principal))
            .map(|policy| policy.release_epoch);
        let record = registry.at_revision(id, expected_revision)?;
        if record.pending.is_some() {
            return Err(ProjectMemoryError::OperationPending);
        }
        require_active(&record.effective_policy(principal))?;
        let epoch = epoch.ok_or(ProjectMemoryError::SourceUnavailable)?;
        let policy = policy_mut(record, principal)?;
        let known = policy
            .selected
            .iter()
            .position(|selected| selected.project == *source);
        let changed = match known {
            Some(index) => {
                let before = std::mem::replace(&mut policy.selected[index].epoch, epoch);
                before != epoch
            }
            None if policy.selected.len() >= MAX_SELECTED => {
                return Err(ProjectMemoryError::LimitReached {
                    limit: RegistryLimit::SelectedSources,
                    max: MAX_SELECTED,
                });
            }
            None => {
                policy.selected.push(SelectedSource {
                    project: source.clone(),
                    epoch,
                });
                true
            }
        };
        if changed {
            record.bump()?;
        }
        Ok(record.clone())
    })
}

/// Removes `source` from the selection. A source that is not selected is no
/// error, so an unavailable one can always be removed.
///
/// # Errors
/// As [`update_policy`], except that ordinary projects have selections too.
pub fn deselect_source(
    home: &Path,
    id: &ProjectId,
    principal: &UiaPrincipal,
    expected_revision: u64,
    source: &ProjectId,
) -> ProjectMemoryResult<ProjectRecord> {
    principal.validate()?;
    with_registry(home, |registry| {
        let record = registry.at_revision(id, expected_revision)?;
        if record.pending.is_some() {
            return Err(ProjectMemoryError::OperationPending);
        }
        let Some(policy) = record
            .policies
            .iter_mut()
            .find(|policy| policy.principal == *principal)
        else {
            return Ok(record.clone());
        };
        let before = policy.selected.len();
        policy
            .selected
            .retain(|selected| selected.project != *source);
        if policy.selected.len() != before {
            record.bump()?;
        }
        Ok(record.clone())
    })
}

/// All projects whose part `principal` may currently select.
///
/// # Errors
/// [`ProjectMemoryError::RegistryDamaged`]; a missing registry is an empty list.
pub fn released_sources(
    home: &Path,
    principal: &UiaPrincipal,
) -> ProjectMemoryResult<Vec<ReleasedProject>> {
    principal.validate()?;
    let registry = ProjectRegistry::load(home)?.into_registry(home);
    Ok(registry
        .records()
        .iter()
        .filter_map(|record| {
            released_policy(record, principal).map(|policy| ReleasedProject {
                id: record.id.clone(),
                name: record.name.clone(),
                epoch: policy.release_epoch,
            })
        })
        .collect())
}

/// Applies the owner's answer for `nested_root`, a folder below the isolated
/// project `id` that has a Harwness directory of its own and is locked for it.
///
/// Returns the isolated project for [`NestedChoice::Belongs`] and the new
/// ordinary project for [`NestedChoice::Ordinary`].
///
/// # Errors
/// [`ProjectMemoryError::FolderRefused`] if the folder is not such a folder;
/// otherwise as [`update_policy`].
pub fn resolve_nested(
    home: &Path,
    id: &ProjectId,
    expected_revision: u64,
    nested_root: &Path,
    choice: NestedChoice,
) -> ProjectMemoryResult<ProjectRecord> {
    let nested = std::fs::canonicalize(nested_root)
        .map_err(|error| ProjectMemoryError::io(nested_root, error))?;
    let harw_home = canonical_or_absolute(home)?;
    with_registry(home, |registry| {
        let record = registry.at_revision(id, expected_revision)?.clone();
        require_open(&record)?;
        if record.included_roots.contains(&nested) && choice == NestedChoice::Belongs {
            return Ok(record);
        }
        let inside = registry
            .nearest(&nested)
            .is_some_and(|(nearest, root)| nearest.id == *id && root != nested);
        if !inside {
            return Err(refused(
                &nested,
                "it is not an unassigned folder inside this project",
            ));
        }
        if !has_harwness_directory(&nested, &harw_home)
            .map_err(|error| ProjectMemoryError::io(&nested, error))?
        {
            return Err(refused(&nested, "it has no Harwness directory of its own"));
        }
        match marker::read(&nested) {
            MarkerState::Absent => {}
            MarkerState::Names(named)
                if registry
                    .get(&named)
                    .is_some_and(|known| !known.is_isolated()) => {}
            MarkerState::Names(_) | MarkerState::Unreadable => {
                return Err(refused(
                    &nested,
                    "it is marked as part of another isolated project",
                ));
            }
        }
        match choice {
            NestedChoice::Belongs => {
                if nested.to_str().is_none() {
                    return Err(refused(&nested, "its path is not valid UTF-8"));
                }
                // The protection comes first: an entry without its record only
                // keeps older versions out.
                protection::protect_root(home, &nested, id)?;
                let record = registry.existing_mut(id)?;
                record.included_roots.push(nested.clone());
                record.bump()?;
                Ok(record.clone())
            }
            NestedChoice::Ordinary => {
                let name = folder_name(&nested);
                insert_ordinary(registry, nested.clone(), name)
            }
        }
    })
}

/// The policy that makes `record` readable for other projects of `principal`.
/// Every reason against it gives the same answer.
pub(crate) fn released_policy<'a>(
    record: &'a ProjectRecord,
    principal: &UiaPrincipal,
) -> Option<&'a UiaPolicy> {
    if !record.is_isolated() || record.pending.is_some() {
        return None;
    }
    record
        .policy(principal)
        .filter(|policy| policy.released && policy.part_state == PartState::Active)
}

/// The stored policy of `principal`, created if it has none yet.
pub(super) fn policy_mut<'a>(
    record: &'a mut ProjectRecord,
    principal: &UiaPrincipal,
) -> ProjectMemoryResult<&'a mut UiaPolicy> {
    let index = match record
        .policies
        .iter()
        .position(|policy| policy.principal == *principal)
    {
        Some(index) => index,
        None if record.policies.len() >= MAX_POLICIES => {
            return Err(ProjectMemoryError::LimitReached {
                limit: RegistryLimit::Policies,
                max: MAX_POLICIES,
            });
        }
        None => {
            record.policies.push(UiaPolicy::new(principal.clone()));
            record.policies.len() - 1
        }
    };
    Ok(&mut record.policies[index])
}

/// An isolated project without an unfinished create or relink.
pub(super) fn require_open(record: &ProjectRecord) -> ProjectMemoryResult<()> {
    if !record.is_isolated() {
        Err(ProjectMemoryError::NotIsolated)
    } else if record.pending.is_some() {
        Err(ProjectMemoryError::OperationPending)
    } else {
        Ok(())
    }
}

fn require_active(policy: &UiaPolicy) -> ProjectMemoryResult<()> {
    if policy.part_state == PartState::Active {
        Ok(())
    } else {
        Err(ProjectMemoryError::PartNotActive)
    }
}

pub(super) fn validate_policy(
    record: &ProjectRecord,
    policy: &UiaPolicy,
) -> Result<(), &'static str> {
    if policy.principal.validate().is_err() {
        return Err("an assistant identity is invalid");
    }
    if policy.include_unknown_origin && !policy.read_general {
        return Err("a policy includes unknown origin without general memory");
    }
    if i64::try_from(policy.release_epoch).is_err() {
        return Err("a release number is invalid");
    }
    if policy.selected.len() > MAX_SELECTED {
        return Err("too many selected sources");
    }
    for (index, selected) in policy.selected.iter().enumerate() {
        if selected.project == record.id
            || i64::try_from(selected.epoch).is_err()
            || policy.selected[..index]
                .iter()
                .any(|earlier| earlier.project == selected.project)
        {
            return Err("a selected source is invalid");
        }
    }
    let open = policy.read_general || policy.read_projects || policy.released;
    let active = policy.part_state == PartState::Active;
    if active != policy.deletion.is_none() {
        return Err("the state of an isolated part is contradictory");
    }
    if !active && (open || !policy.selected.is_empty()) {
        return Err("a closed part still has rights");
    }
    if !record.is_isolated() && (open || !active || policy.release_epoch != 0) {
        return Err("an ordinary project has rights of an isolated one");
    }
    Ok(())
}

/// Whether `record` stands for the repository with this common directory.
fn covers(record: &ProjectRecord, common_dir: Option<&Path>) -> bool {
    common_dir.is_some() && record.git_common_dir.as_deref() == common_dir
}

/// Folder name as a valid project name.
fn folder_name(folder: &Path) -> String {
    let mut name = String::new();
    for ch in folder
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
        .chars()
    {
        let ch = if ch.is_control() { '-' } else { ch };
        if name.len() + ch.len_utf8() > super::MAX_NAME_BYTES {
            break;
        }
        name.push(ch);
    }
    if name.is_empty() {
        "project".to_owned()
    } else {
        name
    }
}

fn refused(path: &Path, reason: &'static str) -> ProjectMemoryError {
    ProjectMemoryError::FolderRefused {
        path: path.to_path_buf(),
        reason,
    }
}
