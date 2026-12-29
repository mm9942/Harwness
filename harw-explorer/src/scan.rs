use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use harw_digest::ContentDigest;

#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};

use crate::{ExplorerError, ExplorerResult};

/// Exact bytes handed to a parser during this scan. Never a later reopen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadPin {
    pub digest: ContentDigest,
    pub bytes: u64,
}

/// One-based line number and zero-based half-open source byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSpan {
    pub line: u64,
    pub start: u64,
    pub end: u64,
}

#[derive(Clone)]
pub enum RelationOrigin {
    Manifest(PathBuf),
    Line(LineSpan),
}

/// In-memory receipts only for the selected scan. Repeated reads of a
/// changing file permanently invalidate its pin for this observation.
#[derive(Default)]
pub struct Sources {
    files: BTreeMap<PathBuf, Option<ReadPin>>,
    relations: Vec<Option<RelationOrigin>>,
}

impl Sources {
    pub fn file(&self, path: &Path) -> Option<ReadPin> {
        self.files.get(path).copied().flatten()
    }

    pub fn unavailable(&self, path: &Path) -> bool {
        matches!(self.files.get(path), Some(None))
    }

    /// Index in the original ordered, deduplicated relation list.
    pub fn relation(&self, index: usize) -> Option<&RelationOrigin> {
        self.relations.get(index)?.as_ref()
    }
}

/// Gives all content reads the same root anchor and cancellation check.
pub(crate) struct Scan<'a> {
    pub(crate) root: &'a Path,
    #[cfg(unix)]
    anchor: OwnedFd,
    should_stop: &'a dyn Fn() -> bool,
    read_limit_reached: Cell<bool>,
    sources: Option<RefCell<Sources>>,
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
            sources: None,
        })
    }

    pub(crate) fn observing(mut self) -> Self {
        self.sources = Some(RefCell::default());
        self
    }

    pub(crate) fn captures_sources(&self) -> bool {
        self.sources.is_some()
    }

    pub(crate) fn into_sources(self) -> Sources {
        self.sources.map(RefCell::into_inner).unwrap_or_default()
    }

    pub(crate) fn incomplete(&self) {
        if self.sources.is_some() {
            self.read_limit_reached.set(true);
        }
    }

    pub(crate) fn relation(&self, origin: Option<RelationOrigin>) {
        if let Some(sources) = &self.sources {
            sources.borrow_mut().relations.push(origin);
        }
    }

    pub(crate) fn invalidate(&self, path: &Path) {
        if let Some(sources) = &self.sources {
            sources.borrow_mut().files.insert(path.to_owned(), None);
            self.incomplete();
        }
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
        let result = self.read_bounded(relative, max_bytes);
        if let Some(sources) = &self.sources {
            match &result {
                Ok(bytes) => {
                    let pin = ReadPin { digest: ContentDigest::of(bytes), bytes: bytes.len() as u64 };
                    let mut sources = sources.borrow_mut();
                    let entry = sources.files.entry(relative.to_owned()).or_insert(Some(pin));
                    if *entry != Some(pin) {
                        *entry = None;
                        self.incomplete();
                    }
                }
                Err(_) => self.invalidate(relative),
            }
        }
        result
    }

    fn read_bounded(&self, relative: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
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
            .map_err(|error| {
                self.invalidate(relative);
                tracing::debug!(path = %relative.display(), %error, "manifest not readable");
            })
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_and_restored_manifest_cannot_regain_its_read_pin() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = Path::new("Cargo.toml");
        let full = directory.path().join(path);
        std::fs::write(&full, "first")?;
        let scan = Scan::new(directory.path(), &|| false)
            .map_err(io::Error::other)?.observing();
        assert_eq!(scan.manifest(path).as_deref(), Some("first"));
        std::fs::write(&full, "other")?;
        assert_eq!(scan.manifest(path).as_deref(), Some("other"));
        std::fs::write(&full, "first")?;
        assert_eq!(scan.manifest(path).as_deref(), Some("first"));
        assert!(scan.read_limit_reached());
        let sources = scan.into_sources();
        assert!(sources.unavailable(path));
        assert_eq!(sources.file(path), None);
        Ok(())
    }
}
