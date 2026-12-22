//! Git facts for project identity, read without running Git.
//!
//! The identity of a repository is its canonical **common directory**, shared
//! by the main checkout and every worktree. It is never replaced by its parent:
//! a submodule or bare repository has no checkout there. Unlike the trust
//! anchor in [`crate::project`], nothing is guessed: what cannot be read is
//! [`GitUnverifiable`].

use std::fs::symlink_metadata;
use std::path::{Component, Path, PathBuf};

use super::{Stops, is_missing};
use crate::project::read_small_file_nofollow;

/// Most worktrees of one repository that are examined.
const MAX_WORKTREES: usize = 1024;

/// The Git files of a folder exist but do not allow a reliable statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GitUnverifiable;

/// Nearest ancestor of the canonical `folder` (itself included) that is a
/// checkout or a bare repository. Ends where project discovery ends.
pub(crate) fn enclosing_git_root(folder: &Path, stops: &Stops) -> Option<PathBuf> {
    folder
        .ancestors()
        .take_while(|ancestor| !stops.end_search(ancestor))
        .find(|ancestor| {
            // An unreadable `.git` counts, so that `common_dir` reports it.
            match symlink_metadata(ancestor.join(".git")) {
                Ok(_) => true,
                Err(error) => !is_missing(&error) || is_bare_repository(ancestor),
            }
        })
        .map(Path::to_path_buf)
}

/// Canonical common directory of the repository at `root`; `None` if `root` is
/// no repository.
pub(crate) fn common_dir(root: &Path) -> Result<Option<PathBuf>, GitUnverifiable> {
    let git_path = root.join(".git");
    let meta = match symlink_metadata(&git_path) {
        Ok(meta) => meta,
        Err(error) if is_missing(&error) => {
            return if is_bare_repository(root) {
                canonical(root).map(Some)
            } else {
                Ok(None)
            };
        }
        Err(_) => return Err(GitUnverifiable),
    };
    if meta.is_dir() {
        return canonical(&git_path).map(Some);
    }
    if !meta.is_file() {
        return Err(GitUnverifiable);
    }
    let header = read_line(&git_path)?;
    let git_dir = header
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or(GitUnverifiable)?;
    let git_dir = canonical(&root.join(git_dir))?;

    let pointer = git_dir.join("commondir");
    match symlink_metadata(&pointer) {
        // A submodule or a separate Git directory: it is its own common dir.
        Err(error) if is_missing(&error) => Ok(Some(git_dir)),
        Err(_) => Err(GitUnverifiable),
        Ok(_) => canonical(&git_dir.join(read_line(&pointer)?)).map(Some),
    }
}

/// Every known checkout of the repository: the main one and all worktrees.
///
/// A bare repository stands for itself. The folder of a vanished worktree is
/// listed as recorded, because Harwness may still know it.
pub(crate) fn checkouts(common_dir: &Path) -> Result<Vec<PathBuf>, GitUnverifiable> {
    let mut found = Vec::new();
    match common_dir.parent() {
        Some(parent) if common_dir.file_name().is_some_and(|name| name == ".git") => {
            found.push(parent.to_path_buf());
        }
        _ => found.push(common_dir.to_path_buf()),
    }
    let entries = match std::fs::read_dir(common_dir.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) if is_missing(&error) => return Ok(found),
        Err(_) => return Err(GitUnverifiable),
    };
    for (index, entry) in entries.enumerate() {
        if index >= MAX_WORKTREES {
            return Err(GitUnverifiable);
        }
        let directory = entry.map_err(|_| GitUnverifiable)?.path();
        let meta = symlink_metadata(&directory).map_err(|_| GitUnverifiable)?;
        if meta.is_file() {
            continue;
        }
        if !meta.is_dir() {
            return Err(GitUnverifiable);
        }
        let git_file = directory.join(read_line(&directory.join("gitdir"))?);
        if git_file.file_name().is_none_or(|name| name != ".git") {
            return Err(GitUnverifiable);
        }
        let checkout = git_file.parent().ok_or(GitUnverifiable)?;
        let checkout = std::fs::canonicalize(checkout).unwrap_or_else(|_| lexical(checkout));
        if !found.contains(&checkout) {
            found.push(checkout);
        }
    }
    Ok(found)
}

fn is_bare_repository(folder: &Path) -> bool {
    folder.join("HEAD").is_file() && folder.join("objects").is_dir() && folder.join("refs").is_dir()
}

fn canonical(path: &Path) -> Result<PathBuf, GitUnverifiable> {
    std::fs::canonicalize(path).map_err(|_| GitUnverifiable)
}

/// The non-empty single value of a Git pointer file.
fn read_line(path: &Path) -> Result<String, GitUnverifiable> {
    let bytes = read_small_file_nofollow(path).ok_or(GitUnverifiable)?;
    let text = String::from_utf8(bytes).map_err(|_| GitUnverifiable)?;
    let line = text.trim();
    if line.is_empty() || line.contains('\n') {
        return Err(GitUnverifiable);
    }
    Ok(line.to_owned())
}

/// Resolves `.` and `..` in an absolute path that no longer exists.
fn lexical(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    resolved
}
