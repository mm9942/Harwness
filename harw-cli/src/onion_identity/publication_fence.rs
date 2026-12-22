use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::{fd::AsFd, unix::fs::MetadataExt};
use std::path::Path;
#[cfg(feature = "onion")]
use std::path::PathBuf;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};

const LEASE: &str = "client-onion-publication.lock";
const MANAGED: &str = "client-onion-managed-v1";
type Result<T> = std::result::Result<T, &'static str>;

struct Marker {
    anchor: [u8; 32],
    active: [u8; 32],
}

/// One publisher owner for this profile. The mode marker lives with the
/// profile's remote configuration, outside generation keys and their backups.
pub(crate) struct ClientPublicationFence {
    _lease: File,
    #[cfg(feature = "onion")]
    directory: File,
    #[cfg(feature = "onion")]
    path: PathBuf,
    #[cfg(feature = "onion")]
    anchor: Option<[u8; 32]>,
}

impl ClientPublicationFence {
    /// Enrollment reads the profile anchor and last active Client decision
    /// without taking the gateway writer lease or initializing a new marker.
    pub(crate) fn retained(remote: &Path) -> Result<Option<([u8; 32], [u8; 32])>> {
        let directory = open_directory(remote)?;
        Ok(read_marker(&directory)?.map(|(_, marker)| (marker.anchor, marker.active)))
    }

    pub(crate) fn legacy(remote: &Path) -> Result<Self> {
        Self::acquire(remote, None)
    }

    #[cfg(feature = "onion")]
    pub(crate) fn managed(remote: &Path, anchor: [u8; 32]) -> Result<Self> {
        Self::acquire(remote, Some(anchor))
    }

    /// Retain the active signed record in the profile's publication state.
    /// An older journal must contain this record before it can ever publish.
    #[cfg(feature = "onion")]
    pub(crate) fn retain_active(
        &self,
        record: [u8; 32],
        contains: impl FnOnce([u8; 32]) -> bool,
    ) -> Result<()> {
        self.require_owner()?;
        let (file, mut marker) = read_marker(&self.directory)?
            .ok_or("managed client Onion publication marker vanished")?;
        if self.anchor != Some(marker.anchor) {
            return Err("managed client Onion publication anchor changed");
        }
        if marker.active == record {
            sync_marker(&self.directory, &file)?;
        } else {
            if !contains(marker.active) {
                return Err("managed client Onion journal predates its last active publication");
            }
            marker.active = record;
            write_marker(&self.directory, &marker)?;
        }
        self.require_owner()
    }

    fn acquire(remote: &Path, anchor: Option<[u8; 32]>) -> Result<Self> {
        let directory = open_directory(remote)?;
        let lease = open_beneath(
            directory.as_fd(),
            Path::new(LEASE),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| "client Onion publication lease is unavailable")?;
        require_private_file(&lease)?;
        lease
            .try_lock()
            .map_err(|_| "client Onion publication already has an owner")?;
        if !same_file_at(directory.as_fd(), Path::new(LEASE), &lease)
            .map_err(|_| "client Onion publication lease identity is unavailable")?
        {
            return Err("client Onion publication lease was replaced");
        }
        match (anchor, read_marker(&directory)?) {
            (None, None) => {}
            (None, Some(_)) => {
                return Err("client Onion publication requires its managed journal");
            }
            (Some(anchor), Some((file, marker))) => {
                if marker.anchor != anchor {
                    return Err("managed client Onion journal differs from its profile anchor");
                }
                sync_marker(&directory, &file)?;
            }
            (Some(anchor), None) => write_marker(
                &directory,
                &Marker {
                    anchor,
                    active: anchor,
                },
            )?,
        }
        Ok(Self {
            _lease: lease,
            #[cfg(feature = "onion")]
            directory,
            #[cfg(feature = "onion")]
            path: remote.into(),
            #[cfg(feature = "onion")]
            anchor,
        })
    }

    #[cfg(feature = "onion")]
    fn require_owner(&self) -> Result<()> {
        let directory_error = "client Onion publication directory identity is unavailable";
        let actual = open_directory(&self.path)?
            .metadata()
            .map_err(|_| directory_error)?;
        let held = self.directory.metadata().map_err(|_| directory_error)?;
        if (actual.dev(), actual.ino()) != (held.dev(), held.ino())
            || !same_file_at(self.directory.as_fd(), Path::new(LEASE), &self._lease)
                .map_err(|_| "client Onion publication lease identity is unavailable")?
        {
            return Err("client Onion publication owner changed");
        }
        Ok(())
    }
}

fn open_directory(remote: &Path) -> Result<File> {
    let root_path = Path::new("/");
    let root =
        open_dir_nofollow(root_path).map_err(|_| "client Onion publication root is unavailable")?;
    let relative = remote
        .strip_prefix(root_path)
        .map_err(|_| "client Onion publication directory must be absolute")?;
    let directory = open_beneath(root.as_fd(), relative, OpenMode::read_only())
        .map_err(|_| "client Onion publication directory is unavailable")?;
    ensure_owned_directory(&directory)
        .map_err(|_| "client Onion publication directory is not safely owned")?;
    Ok(directory)
}

fn read_marker(directory: &File) -> Result<Option<(File, Marker)>> {
    let file = match open_beneath(directory.as_fd(), Path::new(MANAGED), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("client Onion publication marker is unavailable"),
    };
    require_private_file(&file)?;
    let mut bytes = Vec::new();
    (&file)
        .take(65)
        .read_to_end(&mut bytes)
        .map_err(|_| "client Onion publication marker is unavailable")?;
    let bytes: [u8; 64] = bytes
        .try_into()
        .map_err(|_| "client Onion publication marker is invalid")?;
    let (anchor, active) = bytes.split_at(32);
    let marker = Marker {
        anchor: anchor
            .try_into()
            .map_err(|_| "client Onion publication anchor is invalid")?,
        active: active
            .try_into()
            .map_err(|_| "client Onion active publication is invalid")?,
    };
    Ok(Some((file, marker)))
}

fn sync_marker(directory: &File, file: &File) -> Result<()> {
    file.sync_all()
        .and_then(|()| directory.sync_all())
        .map_err(|_| "client Onion publication marker durability is unconfirmed")
}

fn write_marker(directory: &File, marker: &Marker) -> Result<()> {
    let mut record = [0; 64];
    record[..32].copy_from_slice(&marker.anchor);
    record[32..].copy_from_slice(&marker.active);
    match write_atomic_at_with_outcome(
        directory.as_fd(),
        OsStr::new(MANAGED),
        &record,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) => Ok(()),
        _ => Err("client Onion publication marker durability is unconfirmed"),
    }
}

fn require_private_file(file: &File) -> Result<()> {
    ensure_private_regular(file).map_err(|_| "client Onion publication file is not private")?;
    if file
        .metadata()
        .map_err(|_| "client Onion publication file is unavailable")?
        .nlink()
        != 1
    {
        return Err("client Onion publication file has multiple filesystem links");
    }
    Ok(())
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;

    #[test]
    fn managed_profile_never_reopens_as_a_legacy_publisher()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let remote = directory.path().canonicalize()?;
        let legacy = ClientPublicationFence::legacy(&remote)?;
        assert!(ClientPublicationFence::managed(&remote, [7; 32]).is_err());
        drop(legacy);

        let managed = ClientPublicationFence::managed(&remote, [7; 32])?;
        managed.retain_active([9; 32], |record| record == [7; 32])?;
        drop(managed);

        assert!(ClientPublicationFence::legacy(&remote).is_err());
        assert!(ClientPublicationFence::managed(&remote, [8; 32]).is_err());
        let reopened = ClientPublicationFence::managed(&remote, [7; 32])?;
        assert!(reopened.retain_active([7; 32], |_| false).is_err());
        reopened.retain_active([9; 32], |_| false)?;
        Ok(())
    }
}
