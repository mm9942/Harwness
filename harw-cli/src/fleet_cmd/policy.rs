//! One immutable role configuration per Fleet runtime. Device enrollment and
//! the individual service pins still have their independent live checks.

use std::fs::{File, Metadata};
use std::io::Read as _;
use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath};

use super::{CONFIG_LIMIT, plain_absolute, private_directory};

type Revision = (u64, u64, u64, i64, i64, i64, i64);

fn revision(metadata: &Metadata) -> Revision {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn open(path: &Path) -> Option<(File, Revision)> {
    if !plain_absolute(path) {
        return None;
    }
    let parent = private_directory(path.parent()?)?;
    let file = open_beneath(
        parent.as_fd(),
        Path::new(path.file_name()?),
        OpenMode::read_only(),
    )
    .ok()?;
    ensure_private_regular(&file).ok()?;
    let meta = file.metadata().ok()?;
    if meta.nlink() != 1 || meta.len() > CONFIG_LIMIT {
        return None;
    }
    Some((file, revision(&meta)))
}

pub(super) struct RolePolicy {
    path: PathBuf,
    // Pin the original inode to exclude reuse during the runtime's lifetime.
    file: File,
    revision: Revision,
    retired: AtomicBool,
}

impl RolePolicy {
    pub(super) fn load(path: &Path) -> Option<(Self, String)> {
        let (file, revision) = open(path)?;
        let policy = Self {
            path: path.to_owned(),
            file,
            revision,
            retired: AtomicBool::new(false),
        };
        let mut source = String::new();
        (&policy.file)
            .take(CONFIG_LIMIT + 1)
            .read_to_string(&mut source)
            .ok()?;
        if source.len() as u64 != policy.revision.2 || !policy.current() {
            return None;
        }
        Some((policy, source))
    }

    pub(super) fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        if !open(&self.path).is_some_and(|(_, current)| current == self.revision)
            || !self
                .file
                .metadata()
                .is_ok_and(|meta| revision(&meta) == self.revision)
        {
            self.retired.store(true, Ordering::Release);
            return false;
        }
        !self.retired.load(Ordering::Acquire)
    }

    pub(super) fn require_current(&self) -> Result<(), String> {
        self.current().then_some(()).ok_or_else(||
            "the Fleet role policy changed or became unavailable, reopen the trusted configuration".into()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn in_place_edits_replacement_and_observed_withdrawal_retire_only_the_loaded_role()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let path = dir.path().join("role.toml");
        let write = |path: &Path, text: &str| -> std::io::Result<()> {
            std::fs::write(path, text)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        };
        write(&path, "original")?;
        let (initial, source) = RolePolicy::load(&path).ok_or("initial")?;
        assert_eq!(source, "original");
        assert!(initial.current());
        write(&path, "changed in place")?;
        assert!(!initial.current());
        let (edited, _) = RolePolicy::load(&path).ok_or("edited")?;
        let replacement = dir.path().join("replacement");
        write(&replacement, "changed in place")?;
        std::fs::rename(replacement, &path)?;
        assert!(!edited.current());

        let (live, _) = RolePolicy::load(&path).ok_or("live")?;
        // Simulate transient withdrawal without modifying the role inode.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))?;
        assert!(!live.current());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        assert!(!live.current() && RolePolicy::load(&path).is_some());
        Ok(())
    }
}
