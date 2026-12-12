use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};

use crate::{ExplorerError, ExplorerResult};

/// Gives all content reads the same root anchor and cancellation check.
pub(crate) struct Scan<'a> {
    pub(crate) root: &'a Path,
    #[cfg(unix)]
    anchor: OwnedFd,
    should_stop: &'a dyn Fn() -> bool,
    read_limit_reached: Cell<bool>,
}

impl<'a> Scan<'a> {
    pub(crate) fn new(root: &'a Path, should_stop: &'a dyn Fn() -> bool) -> ExplorerResult<Self> {
        if should_stop() {
            return Err(ExplorerError::Interrupted);
        }
        Ok(Self {
            root,
            #[cfg(unix)]
            anchor: harw_fsutil::open_dir_anchor_nofollow(root)?,
            should_stop,
            read_limit_reached: Cell::new(false),
        })
    }

    pub(crate) fn checkpoint(&self) -> ExplorerResult<()> {
        if (self.should_stop)() {
            Err(ExplorerError::Interrupted)
        } else {
            Ok(())
        }
    }

    pub(crate) fn read_limit_reached(&self) -> bool {
        self.read_limit_reached.get()
    }

    #[cfg(unix)]
    fn open(&self, relative: &Path) -> io::Result<File> {
        harw_fsutil::open_beneath(
            self.anchor.as_fd(),
            relative,
            harw_fsutil::OpenMode::read_only(),
        )
    }

    #[cfg(not(unix))]
    fn open(&self, relative: &Path) -> io::Result<File> {
        let path = self.root.join(relative);
        let canonical = path.canonicalize()?;
        if !canonical.starts_with(self.root)
            || !std::fs::symlink_metadata(&path)?.file_type().is_file()
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        File::open(canonical)
    }

    pub(crate) fn git_marker(&self, relative: &Path) -> bool {
        #[cfg(unix)]
        {
            self.open(relative).is_ok()
        }
        #[cfg(not(unix))]
        {
            std::fs::symlink_metadata(self.root.join(relative))
                .is_ok_and(|metadata| metadata.is_file() || metadata.is_dir())
        }
    }

    fn open_regular(&self, relative: &Path) -> io::Result<(File, u64)> {
        if (self.should_stop)() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let file = self.open(relative)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok((file, metadata.len()))
    }

    pub(crate) fn head(&self, relative: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
        let (file, _) = self.open_regular(relative)?;
        self.read_at_most(file, max_bytes)
    }

    fn read_at_most(&self, file: File, max_bytes: u64) -> io::Result<Vec<u8>> {
        let mut reader = file.take(max_bytes);
        let mut bytes = Vec::new();
        let mut chunk = [0; 8 * 1024];
        while reader.limit() != 0 {
            if (self.should_stop)() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(bytes)
    }

    pub(crate) fn bounded_file(&self, relative: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
        let (file, size) = self.open_regular(relative)?;
        if size > max_bytes {
            self.read_limit_reached.set(true);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "explorer file exceeds the read budget",
            ));
        }
        let bytes = self.read_at_most(file, max_bytes + 1)?;
        if bytes.len() as u64 > max_bytes {
            self.read_limit_reached.set(true);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "explorer file exceeds the read budget",
            ));
        }
        Ok(bytes)
    }

    pub(crate) fn manifest(&self, relative: &Path) -> Option<String> {
        const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
        self.bounded_file(relative, MAX_MANIFEST_BYTES)
            .and_then(|bytes| String::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)))
            .map_err(|error| tracing::debug!(path = %relative.display(), %error, "manifest not readable"))
            .ok()
    }
}
