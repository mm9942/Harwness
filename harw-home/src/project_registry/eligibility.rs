//! Is a folder new to Harwness, so that isolated memory can be offered?
//!
//! Isolation is only possible for a project nobody has worked in: otherwise old
//! knowledge about it would already lie in normal memory. The check looks for
//! traces of the folder, of its repository, below it and above it, in every
//! profile. What cannot be examined counts against the folder.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::symlink_metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{
    FolderIdentity, PendingOperation, ProjectId, ProjectRecord, ProjectRegistry, Stops,
    canonical_or_absolute, checkouts, common_dir, enclosing_git_root, has_harwness_directory,
    profile_names,
};
use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::{HOME_DIR_NAME, project_dir_name};
use crate::project::project_key;
use crate::project_memory::marker::{self, MarkerState};
use crate::project_memory::protection;
use crate::trust::TrustStore;

/// Most directory entries visited below a folder.
pub const MAX_SEARCH_ENTRIES: usize = 50_000;

/// Where one stored session ran, as recorded in its metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionLocation {
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Project folder.
    pub project_root: Option<PathBuf>,
    /// Project key.
    pub project_key: Option<String>,
}

/// The sessions of all profiles. This crate cannot read session metadata, so
/// the caller collects it and states whether it is complete.
#[derive(Debug, Clone)]
pub struct SessionInventory {
    entries: Vec<SessionLocation>,
    complete: bool,
}

impl SessionInventory {
    /// All sessions of all profiles and hosted assistants, the ones of isolated
    /// parts included. A relative path cannot be compared with a folder and
    /// makes the inventory incomplete.
    #[must_use]
    pub fn complete(entries: Vec<SessionLocation>) -> Self {
        let complete = entries
            .iter()
            .flat_map(|entry| [&entry.cwd, &entry.project_root])
            .flatten()
            .all(|path| path.is_absolute());
        Self { entries, complete }
    }

    /// At least one session could not be read. Isolation is then refused.
    #[must_use]
    pub fn incomplete() -> Self {
        Self {
            entries: Vec::new(),
            complete: false,
        }
    }
}

/// What shows that Harwness already knows a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownEvidence {
    /// A registry record.
    Registry,
    /// A project-local Harwness directory.
    HarwnessDirectory,
    /// A session.
    Session,
    /// Owner-side project settings.
    Settings,
    /// A trust decision.
    Trust,
}

/// How the known project relates to the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownRelation {
    /// It is the folder.
    Folder,
    /// It is another checkout of the same repository.
    Repository,
    /// It lies below the folder.
    Below,
    /// The folder lies inside it.
    Above,
}

/// Why isolated memory is not possible for a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationRefusal {
    /// Harwness already knows a project here.
    Known {
        /// How it is known.
        evidence: KnownEvidence,
        /// Where it lies.
        relation: KnownRelation,
        /// The known project folder.
        root: PathBuf,
    },
    /// The folder has too many entries to be searched.
    SearchLimit {
        /// The limit.
        max: usize,
    },
    /// Something in the folder could not be examined.
    SearchIncomplete {
        /// The path.
        path: PathBuf,
    },
    /// Not every existing session could be examined.
    SessionsUnverified,
    /// The Git data of the folder could not be examined.
    RepositoryUnverified {
        /// The repository.
        path: PathBuf,
    },
}

impl fmt::Display for IsolationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known {
                evidence,
                relation,
                root,
            } => {
                let place = match relation {
                    KnownRelation::Folder => "it is already a known project",
                    KnownRelation::Repository => "its repository is already a known project",
                    KnownRelation::Below => "it contains a known project",
                    KnownRelation::Above => "it lies inside a known project",
                };
                let source = match evidence {
                    KnownEvidence::Registry => "project registry",
                    KnownEvidence::HarwnessDirectory => "Harwness directory",
                    KnownEvidence::Session => "existing session",
                    KnownEvidence::Settings => "project settings",
                    KnownEvidence::Trust => "trust decision",
                };
                write!(f, "{place} ({source}): {}", root.display())
            }
            Self::SearchLimit { max } => {
                write!(f, "it has more than {max} files and folders to check")
            }
            Self::SearchIncomplete { path } => {
                write!(f, "{} could not be checked", path.display())
            }
            Self::SessionsUnverified => f.write_str("not all existing sessions could be checked"),
            Self::RepositoryUnverified { path } => {
                write!(f, "the Git data of {} could not be checked", path.display())
            }
        }
    }
}

/// A folder that passed [`check_isolation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EligibleFolder {
    pub(super) root: PathBuf,
    pub(super) identity: FolderIdentity,
    pub(super) git_common_dir: Option<PathBuf>,
}

impl EligibleFolder {
    /// The canonical folder.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The key the project will have.
    #[must_use]
    pub fn project_key(&self) -> String {
        project_key(&self.root)
    }
}

/// Checks whether `folder` could become an isolated project now. Changes
/// nothing; [`super::begin_create`] repeats the check.
///
/// # Errors
/// - [`ProjectMemoryError::FolderRefused`]: the folder can never be one.
/// - [`ProjectMemoryError::IsolationRefused`]: Harwness knows a project here, or
///   something could not be examined.
/// - [`ProjectMemoryError::RegistryDamaged`] or a file system error.
pub fn check_isolation(
    home: &Path,
    folder: &Path,
    sessions: &SessionInventory,
) -> ProjectMemoryResult<EligibleFolder> {
    let registry = ProjectRegistry::load(home)?.into_registry(home);
    Search {
        home,
        stops: &Stops::system(),
        registry: &registry,
        sessions,
        own: None,
    }
    .check(folder, Some(MAX_SEARCH_ENTRIES))
}

/// Traces that belong to the project being relinked and do not count.
pub(super) struct OwnTraces {
    id: ProjectId,
    /// Former and current folders, and the repository.
    roots: Vec<PathBuf>,
    /// Keys of those folders and of every settings directory protected for it.
    keys: BTreeSet<String>,
    /// Folders below the new one that are already assigned or registered below
    /// a current or former one, and so have a Harwness directory of their own.
    nested: Vec<PathBuf>,
    /// Registered ordinary projects inside the new folder, if that is a current
    /// or former folder of the project. They stay projects of their own.
    ordinary: Vec<PathBuf>,
}

impl OwnTraces {
    /// `new_root` is the canonical folder the project shall move to.
    pub(super) fn collect(
        home: &Path,
        registry: &ProjectRegistry,
        record: &ProjectRecord,
        new_root: &Path,
    ) -> ProjectMemoryResult<Self> {
        let mut roots: Vec<PathBuf> = record.roots().map(Path::to_path_buf).collect();
        roots.extend(record.git_common_dir.clone());
        if let Some(PendingOperation::Relink { moved, .. }) = &record.pending {
            for step in moved {
                roots.extend([step.from.clone(), step.to.clone()]);
            }
        }
        let mut keys: BTreeSet<String> = roots.iter().map(|root| project_key(root)).collect();
        for profile in profile_names(home)? {
            for (key, directory) in protection::settings_directories(home, &profile)? {
                if protection::named_project(&directory).as_ref() == Some(&record.id) {
                    keys.insert(key);
                }
            }
        }
        // The targets of an unfinished relink are among the former folders.
        let places: Vec<&Path> = std::iter::once(&record.canonical_root)
            .chain(&record.former_roots)
            .map(PathBuf::as_path)
            .collect();
        let nested = registry
            .records()
            .iter()
            .flat_map(ProjectRecord::roots)
            .flat_map(|root| {
                places
                    .iter()
                    .filter_map(move |place| root.strip_prefix(place).ok())
            })
            .filter(|rest| !rest.as_os_str().is_empty())
            .map(|rest| new_root.join(rest))
            .collect();
        let ordinary = if places.contains(&new_root) {
            registry
                .records()
                .iter()
                .filter(|known| !known.is_isolated())
                .map(|known| &known.canonical_root)
                .filter(|root| root.as_path() != new_root && root.starts_with(new_root))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            id: record.id.clone(),
            roots,
            keys,
            nested,
            ordinary,
        })
    }

    /// Whether `path` lies in an ordinary project that stays as it is, so that
    /// its traces say nothing about the folder around it.
    fn in_ordinary(&self, path: &Path) -> bool {
        self.ordinary.iter().any(|root| path.starts_with(root))
    }

    fn covers(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
            || self.keys.contains(&project_key(path))
    }

    fn covers_session(&self, session: &SessionLocation) -> bool {
        session
            .project_key
            .as_ref()
            .is_some_and(|key| self.keys.contains(key))
            || [&session.cwd, &session.project_root]
                .into_iter()
                .flatten()
                .any(|path| self.covers(path))
    }

    /// Whether the Harwness directory of `folder` belongs to the project. A
    /// marker of another project always counts against it.
    fn covers_directory(&self, folder: &Path) -> bool {
        match marker::read(folder) {
            MarkerState::Names(named) => named == self.id,
            MarkerState::Unreadable => false,
            MarkerState::Absent => {
                self.keys.contains(&project_key(folder))
                    || self.nested.iter().any(|nested| nested == folder)
                    || self.in_ordinary(folder)
            }
        }
    }
}

/// Everything one check needs.
pub(super) struct Search<'a> {
    pub(super) home: &'a Path,
    pub(super) stops: &'a Stops,
    pub(super) registry: &'a ProjectRegistry,
    pub(super) sessions: &'a SessionInventory,
    /// Set for a relink.
    pub(super) own: Option<&'a OwnTraces>,
}

/// Folders and project keys Harwness knows.
struct Known {
    roots: Vec<(PathBuf, KnownEvidence)>,
    keys: BTreeMap<String, KnownEvidence>,
}

impl Known {
    fn at(&self, folder: &Path) -> Option<KnownEvidence> {
        self.roots
            .iter()
            .find(|(root, _)| root == folder)
            .map(|(_, evidence)| *evidence)
            .or_else(|| self.keys.get(&project_key(folder)).copied())
    }

    fn below(&self, folder: &Path) -> Option<(&Path, KnownEvidence)> {
        self.roots
            .iter()
            .find(|(root, _)| root != folder && root.starts_with(folder))
            .map(|(root, evidence)| (root.as_path(), *evidence))
    }
}

impl Search<'_> {
    /// Runs the check. `max_entries` limits the walk below the folder; `None`
    /// skips it, for the repetition under the registry lock.
    pub(super) fn check(
        &self,
        folder: &Path,
        max_entries: Option<usize>,
    ) -> ProjectMemoryResult<EligibleFolder> {
        let home = canonical_or_absolute(self.home)?;
        let root = self.usable_folder(&home, folder)?;
        if !self.sessions.complete {
            return Err(refused(IsolationRefusal::SessionsUnverified));
        }
        let known = self.known()?;

        if let Some(evidence) = self.evidence_at(&known, &home, &root)? {
            return Err(refused_known(evidence, KnownRelation::Folder, &root));
        }
        let git_common_dir = self.check_repository(&known, &home, &root)?;
        if let Some((below, evidence)) = known.below(&root) {
            return Err(refused_known(evidence, KnownRelation::Below, below));
        }
        for ancestor in root.ancestors().skip(1) {
            // One session in the home directory must not block every folder.
            if self.stops.is_shared(ancestor) || ancestor == home {
                continue;
            }
            if let Some(evidence) = self.evidence_at(&known, &home, ancestor)? {
                return Err(refused_known(evidence, KnownRelation::Above, ancestor));
            }
        }
        if let Some(max) = max_entries {
            self.walk(&known, &root, max)?;
        }
        let identity =
            FolderIdentity::read(&root).map_err(|error| ProjectMemoryError::io(&root, error))?;
        Ok(EligibleFolder {
            root,
            identity,
            git_common_dir,
        })
    }

    /// The canonical folder, unless it could never be a project of its own.
    fn usable_folder(&self, home: &Path, folder: &Path) -> ProjectMemoryResult<PathBuf> {
        let root =
            std::fs::canonicalize(folder).map_err(|error| ProjectMemoryError::io(folder, error))?;
        let reason = if !root.is_dir() {
            "it is not a folder"
        } else if root.to_str().is_none() {
            "its path is not valid UTF-8"
        } else if self.stops.is_shared(&root) {
            "it is shared by unrelated projects"
        } else if home.starts_with(&root) {
            "it contains the Harwness home"
        } else if root.starts_with(home.join("profiles")) {
            "it belongs to the storage of Harwness"
        } else {
            return Ok(root);
        };
        Err(ProjectMemoryError::FolderRefused { path: root, reason })
    }

    /// Everything recorded outside the project folders themselves.
    fn known(&self) -> ProjectMemoryResult<Known> {
        let mut roots = Vec::new();
        let mut keys = BTreeMap::new();
        for record in self.registry.records() {
            if self.own.is_some_and(|own| {
                own.id == record.id
                    || (!record.is_isolated() && own.in_ordinary(&record.canonical_root))
            }) {
                continue;
            }
            for root in record.roots().chain(record.git_common_dir.as_deref()) {
                roots.push((root.to_path_buf(), KnownEvidence::Registry));
            }
        }
        for record in TrustStore::load(self.home)?.records() {
            if !self.own.is_some_and(|own| {
                own.covers(&record.canonical_root) || own.in_ordinary(&record.canonical_root)
            }) {
                roots.push((record.canonical_root.clone(), KnownEvidence::Trust));
            }
        }
        for session in &self.sessions.entries {
            if self.own.is_some_and(|own| own.covers_session(session)) {
                continue;
            }
            for path in [&session.cwd, &session.project_root].into_iter().flatten() {
                let canonical = std::fs::canonicalize(path)
                    .ok()
                    .filter(|canonical| canonical != path);
                roots.extend(
                    std::iter::once(path.clone())
                        .chain(canonical)
                        .filter(|path| !self.own.is_some_and(|own| own.in_ordinary(path)))
                        .map(|path| (path, KnownEvidence::Session)),
                );
            }
            if let Some(key) = &session.project_key {
                keys.insert(key.clone(), KnownEvidence::Session);
            }
        }
        for profile in profile_names(self.home)? {
            for (key, _) in protection::settings_directories(self.home, &profile)? {
                if !self.own.is_some_and(|own| own.keys.contains(&key)) {
                    keys.entry(key).or_insert(KnownEvidence::Settings);
                }
            }
        }
        Ok(Known { roots, keys })
    }

    /// Trace of a project whose folder is exactly `folder`.
    fn evidence_at(
        &self,
        known: &Known,
        home: &Path,
        folder: &Path,
    ) -> ProjectMemoryResult<Option<KnownEvidence>> {
        if let Some(evidence) = known.at(folder) {
            return Ok(Some(evidence));
        }
        let present =
            has_harwness_directory(folder, home).map_err(|_| search_incomplete(folder))?;
        let own = self.own.is_some_and(|own| own.covers_directory(folder));
        Ok((present && !own).then_some(KnownEvidence::HarwnessDirectory))
    }

    /// Checks all checkouts of the repository around `root`. Returns its common
    /// directory if `root` itself is a checkout: a mere subfolder does not stand
    /// for the whole repository.
    fn check_repository(
        &self,
        known: &Known,
        home: &Path,
        root: &Path,
    ) -> ProjectMemoryResult<Option<PathBuf>> {
        let Some(git_root) = enclosing_git_root(root, self.stops) else {
            return Ok(None);
        };
        let unverified = || {
            refused(IsolationRefusal::RepositoryUnverified {
                path: git_root.clone(),
            })
        };
        let Some(common) = common_dir(&git_root).map_err(|_| unverified())? else {
            return Ok(None);
        };
        if common.to_str().is_none() {
            return Err(unverified());
        }
        let known_repository = self.registry.records().iter().find(|record| {
            record.git_common_dir.as_ref() == Some(&common)
                && !self.own.is_some_and(|own| own.id == record.id)
        });
        if let Some(record) = known_repository {
            return Err(refused_known(
                KnownEvidence::Registry,
                KnownRelation::Repository,
                &record.canonical_root,
            ));
        }
        for checkout in checkouts(&common).map_err(|_| unverified())? {
            if checkout == root {
                continue;
            }
            if let Some(evidence) = self.evidence_at(known, home, &checkout)? {
                return Err(refused_known(
                    evidence,
                    KnownRelation::Repository,
                    &checkout,
                ));
            }
            if !self.stops.is_shared(&checkout)
                && let Some((below, evidence)) = known.below(&checkout)
            {
                return Err(refused_known(evidence, KnownRelation::Repository, below));
            }
        }
        Ok((git_root == root).then_some(common))
    }

    /// Searches below `root` without following symbolic links or entering
    /// another file system.
    fn walk(&self, known: &Known, root: &Path, max: usize) -> ProjectMemoryResult<()> {
        let device = symlink_metadata(root)
            .map_err(|_| search_incomplete(root))?
            .dev();
        let mut seen = 0_usize;
        let mut open = vec![root.to_path_buf()];
        while let Some(folder) = open.pop() {
            let entries = std::fs::read_dir(&folder).map_err(|_| search_incomplete(&folder))?;
            for entry in entries {
                let entry = entry.map_err(|_| search_incomplete(&folder))?;
                seen += 1;
                if seen > max {
                    return Err(refused(IsolationRefusal::SearchLimit { max }));
                }
                let name = entry.file_name();
                if (name == project_dir_name() || name == HOME_DIR_NAME)
                    && !self.own.is_some_and(|own| own.covers_directory(&folder))
                {
                    let relation = if folder == root {
                        KnownRelation::Folder
                    } else {
                        KnownRelation::Below
                    };
                    return Err(refused_known(
                        KnownEvidence::HarwnessDirectory,
                        relation,
                        &folder,
                    ));
                }
                let path = entry.path();
                let meta = symlink_metadata(&path).map_err(|_| search_incomplete(&path))?;
                if !meta.is_dir() {
                    continue;
                }
                if !self.own.is_some_and(|own| own.in_ordinary(&path))
                    && let Some(evidence) = known.keys.get(&project_key(&path))
                {
                    return Err(refused_known(*evidence, KnownRelation::Below, &path));
                }
                if meta.dev() == device {
                    open.push(path);
                }
            }
        }
        Ok(())
    }
}

fn refused(refusal: IsolationRefusal) -> ProjectMemoryError {
    ProjectMemoryError::IsolationRefused(refusal)
}

fn refused_known(
    evidence: KnownEvidence,
    relation: KnownRelation,
    root: &Path,
) -> ProjectMemoryError {
    refused(IsolationRefusal::Known {
        evidence,
        relation,
        root: root.to_path_buf(),
    })
}

fn search_incomplete(path: &Path) -> ProjectMemoryError {
    refused(IsolationRefusal::SearchIncomplete {
        path: path.to_path_buf(),
    })
}
