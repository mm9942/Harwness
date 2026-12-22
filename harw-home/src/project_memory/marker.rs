//! The marker `<root>/.harw/state/project-id` of an isolated project.
//!
//! It can only restrict: a marker that does not fit the registry locks the
//! folder (moved, copied or replaced project). It never identifies a project
//! or grants access, and its absence proves nothing, because `git clean`
//! removes it. The registry decides.

use std::path::{Path, PathBuf};

use harw_fsutil::{AtomicWriteOptions, OpenMode, open_nofollow, write_atomic};

use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::project_dir_name;
use crate::project::ensure_gitignore_best_effort;
use crate::project_registry::{ProjectId, is_missing, private_dir_beneath, read_capped};

const STATE_DIR: &str = "state";
const MARKER_FILE: &str = "project-id";
const MAX_MARKER_BYTES: usize = 256;

/// What the marker of a folder says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MarkerState {
    /// There is none.
    Absent,
    /// It names this project.
    Names(ProjectId),
    /// It exists but cannot be read or has other content.
    Unreadable,
}

fn marker_path(root: &Path) -> PathBuf {
    root.join(project_dir_name())
        .join(STATE_DIR)
        .join(MARKER_FILE)
}

/// Reads the marker of `root` without following a symbolic link at its end.
pub(crate) fn read(root: &Path) -> MarkerState {
    let file = match open_nofollow(&marker_path(root), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if is_missing(&error) => return MarkerState::Absent,
        Err(_) => return MarkerState::Unreadable,
    };
    read_capped(file, MAX_MARKER_BYTES)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| text.trim_end().parse().ok())
        .map_or(MarkerState::Unreadable, MarkerState::Names)
}

/// Marks `root` as the folder of the isolated project `id`. An existing marker
/// of another project is never replaced.
pub(crate) fn write(root: &Path, id: &ProjectId) -> ProjectMemoryResult<()> {
    match read(root) {
        MarkerState::Names(named) if named == *id => return Ok(()),
        MarkerState::Absent => {}
        MarkerState::Names(_) | MarkerState::Unreadable => {
            return Err(ProjectMemoryError::FolderRefused {
                path: root.to_path_buf(),
                reason: "it is marked as another isolated project",
            });
        }
    }
    let state = private_dir_beneath(root, &[project_dir_name(), STATE_DIR])?;
    // Before the marker, so that it is never offered for a commit.
    ensure_gitignore_best_effort(root);
    let path = state.join(MARKER_FILE);
    write_atomic(
        &path,
        format!("{id}\n").as_bytes(),
        AtomicWriteOptions::private(),
    )
    .map_err(|error| ProjectMemoryError::io(&path, error))
}

/// Removes the marker of `id` and the directories that are empty without it, so
/// that an abandoned creation leaves a new folder behind.
pub(crate) fn remove(root: &Path, id: &ProjectId) -> ProjectMemoryResult<()> {
    let path = marker_path(root);
    match read(root) {
        MarkerState::Names(named) if named == *id => {
            std::fs::remove_file(&path).map_err(|error| ProjectMemoryError::io(&path, error))?;
        }
        // An earlier attempt may have created only the directories.
        MarkerState::Absent => {}
        MarkerState::Names(_) | MarkerState::Unreadable => return Ok(()),
    }
    let own = root.join(project_dir_name());
    // `remove_dir` only removes empty directories; anything else stays.
    let _ = std::fs::remove_dir(own.join(STATE_DIR));
    let _ = std::fs::remove_dir(own);
    Ok(())
}
