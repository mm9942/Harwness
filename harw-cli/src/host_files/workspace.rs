//! Places in the assistant's own workspace for the transfer engine.
//!
//! Every component is opened without following links, because the assistant can
//! change the workspace while a transfer runs. A place is checked again at each
//! use, also after a restart.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use harw_fsutil::{
    EntryType, OpenMode, WalkLimits, entry_type_at, mkdir_at, open_beneath, open_dir_at,
    open_dir_nofollow, rename_at, same_file_at, unlink_at, walk_beneath_fd,
};
use harw_sealed_files::transfer::{LocalError, LocalFiles, LocalRule, Sink, Source};
use harw_tool_hosts::{HostFail, LocalPlace, is_protected};
use serde::{Deserialize, Serialize};

use super::notice;

type Result<T> = std::result::Result<T, LocalError>;

const PREFIX: &str = "harw-workspace:";
const MAX_NAMES: u32 = 1000;
/// As the limits of a folder on a host.
const MAX_FOLDER_DEPTH: usize = 64;
const MAX_FOLDER_ENTRIES: usize = 10_000;

const UNUSABLE_FOLDER: &str = "The folder in the workspace holds links, special files, names that \
                               are not text, or too many entries. Nothing was started. Copy a \
                               smaller part.";

fn file_error(error: io::Error) -> LocalError {
    match error.kind() {
        io::ErrorKind::NotFound => LocalError::Gone,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => LocalError::NoSpace,
        io::ErrorKind::AlreadyExists => LocalError::Exists,
        _ => LocalError::Failed,
    }
}

/// A path beneath a folder. The last component is what is read or written.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Place {
    root: String,
    path: Vec<String>,
}

/// The stored text of a place. `Failed` for a path that is not plain text or
/// leads elsewhere.
pub(super) fn place_text(root: &Path, path: &Path) -> Result<String> {
    let plain = |part| match part {
        Component::Normal(name) => name.to_str().map(str::to_owned),
        _ => None,
    };
    let place = root
        .to_str()
        .zip(path.components().map(plain).collect::<Option<Vec<_>>>())
        .map(|(root, path)| Place {
            root: root.to_owned(),
            path,
        })
        .filter(Place::is_valid)
        .ok_or(LocalError::Failed)?;
    let json = serde_json::to_string(&place).map_err(|_| LocalError::Failed)?;
    Ok(format!("{PREFIX}{json}"))
}

impl Place {
    fn parse(text: &str) -> Result<Self> {
        text.strip_prefix(PREFIX)
            .and_then(|json| serde_json::from_str::<Self>(json).ok())
            .filter(Self::is_valid)
            .ok_or(LocalError::Failed)
    }

    fn is_valid(&self) -> bool {
        self.root.starts_with('/')
            && !self.root.contains('\0')
            && !self.path.is_empty()
            && self.path.iter().all(|name| {
                !matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\0'])
            })
    }

    /// As for the other tools: nothing is written into the state of git or harw.
    fn writable(&self) -> Result<()> {
        if is_protected(&self.path.iter().collect::<PathBuf>()) {
            return Err(LocalError::Failed);
        }
        Ok(())
    }

    fn name(&self) -> &str {
        self.path.last().map_or("", String::as_str)
    }

    /// The folder that holds the last component. `None` if it does not exist.
    fn parent(&self, create: bool) -> Result<Option<File>> {
        let count = self.path.len().saturating_sub(1);
        self.descend(&self.path[..count], create)
    }

    fn descend(&self, names: &[String], create: bool) -> Result<Option<File>> {
        let root = open_dir_nofollow(Path::new(&self.root)).map_err(file_error)?;
        let mut folder = File::from(root);
        for name in names {
            let name = Path::new(name);
            if create {
                mkdir_at(folder.as_fd(), name, 0o755).map_err(file_error)?;
            }
            match entry_type_at(folder.as_fd(), name).map_err(file_error)? {
                Some(EntryType::Dir) => {}
                Some(_) => return Err(LocalError::Exists),
                None => return Ok(None),
            }
            folder = open_dir_at(folder.as_fd(), name).map_err(file_error)?;
        }
        Ok(Some(folder))
    }
}

/// `report.pdf`, `report (2).pdf`, ...
fn numbered(name: &str, number: u32) -> String {
    match name.rsplit_once('.') {
        _ if number < 2 => name.to_owned(),
        Some((stem, extension)) if !stem.is_empty() => {
            format!("{stem} ({number}).{extension}")
        }
        _ => format!("{name} ({number})"),
    }
}

// --- Reading -------------------------------------------------------------

struct WorkspaceSource {
    file: File,
    size: u64,
    modified: Option<SystemTime>,
    read: u64,
}

impl WorkspaceSource {
    fn open(place: &Place) -> Result<Self> {
        let folder = place.parent(false)?.ok_or(LocalError::Gone)?;
        let name = Path::new(place.name());
        match entry_type_at(folder.as_fd(), name).map_err(file_error)? {
            Some(EntryType::File) => {}
            Some(_) => return Err(LocalError::Failed),
            None => return Err(LocalError::Gone),
        }
        let file = open_beneath(folder.as_fd(), name, OpenMode::read_only()).map_err(file_error)?;
        let metadata = file.metadata().map_err(file_error)?;
        if !metadata.is_file() {
            return Err(LocalError::Failed);
        }
        Ok(Self {
            file,
            size: metadata.len(),
            modified: metadata.modified().ok(),
            read: 0,
        })
    }
}

impl Source for WorkspaceSource {
    fn size(&mut self) -> Result<u64> {
        Ok(self.size)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let read = loop {
            match self.file.read(buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read.map_err(file_error)?,
            }
        };
        self.read = self.read.saturating_add(read as u64);
        if read == 0 && !buf.is_empty() {
            let metadata = self.file.metadata().map_err(file_error)?;
            if self.read != self.size
                || metadata.len() != self.size
                || metadata.modified().ok() != self.modified
            {
                return Err(LocalError::Changed);
            }
        }
        Ok(read)
    }
}

// --- Writing -------------------------------------------------------------

struct WorkspaceSink {
    place: Place,
    rule: LocalRule,
    /// The same after a restart, so that a leftover is found again.
    temporary: String,
    unfinished: Option<Unfinished>,
}

struct Unfinished {
    folder: File,
    file: File,
}

impl WorkspaceSink {
    fn new(place: Place, rule: LocalRule) -> Result<Self> {
        place.writable()?;
        let json = serde_json::to_vec(&place).map_err(|_| LocalError::Failed)?;
        let digest = blake3::hash(&json).to_hex();
        Ok(Self {
            temporary: format!(".harw-part-{}", &digest.as_str()[..16]),
            place,
            rule,
            unfinished: None,
        })
    }

    fn temporary(&self) -> &Path {
        Path::new(&self.temporary)
    }

    /// Removes what an earlier run left. Something else under this name stays.
    fn clear(&self, folder: &File) -> Result<()> {
        match entry_type_at(folder.as_fd(), self.temporary()).map_err(file_error)? {
            None => Ok(()),
            Some(EntryType::File) => {
                unlink_at(folder.as_fd(), self.temporary()).map_err(file_error)
            }
            Some(_) => Err(LocalError::Failed),
        }
    }

    /// Reserves the name with an own empty file, because a rename would replace
    /// whatever is there.
    fn publish_new(&self, folder: &File, name: &Path) -> Result<()> {
        let reserved = open_beneath(folder.as_fd(), name, OpenMode::write_create_new(0o600))
            .map_err(file_error)?;
        let own = || {
            same_file_at(folder.as_fd(), name, &reserved).unwrap_or(false)
                && reserved
                    .metadata()
                    .is_ok_and(|metadata| metadata.len() == 0)
        };
        if !own() {
            return Err(LocalError::Exists);
        }
        rename_at(folder.as_fd(), self.temporary(), name).map_err(|error| {
            if own() {
                let _ = unlink_at(folder.as_fd(), name);
            }
            file_error(error)
        })
    }

    /// The name an earlier run of this rule published under, if it did.
    fn published(&self, folder: &File) -> Result<Option<String>> {
        let mut last = None;
        for number in 1..=MAX_NAMES {
            let name = numbered(self.place.name(), number);
            let taken = entry_type_at(folder.as_fd(), Path::new(&name)).map_err(file_error)?;
            if taken.is_none() {
                break;
            }
            last = Some(name);
            if self.rule != LocalRule::KeepBoth {
                break;
            }
        }
        Ok(last)
    }
}

impl Sink for WorkspaceSink {
    fn holds(&mut self, size: u64, digest: &[u8; 32]) -> Result<bool> {
        let Some(folder) = self.place.parent(false)? else {
            return Ok(false);
        };
        let Some(name) = self.published(&folder)? else {
            return Ok(false);
        };
        let name = Path::new(&name);
        if entry_type_at(folder.as_fd(), name).map_err(file_error)? != Some(EntryType::File) {
            return Ok(false);
        }
        let mut file =
            open_beneath(folder.as_fd(), name, OpenMode::read_only()).map_err(file_error)?;
        let metadata = file.metadata().map_err(file_error)?;
        if !metadata.is_file() || metadata.len() != size {
            return Ok(false);
        }
        let mut hasher = blake3::Hasher::new();
        io::copy(&mut file, &mut hasher).map_err(file_error)?;
        Ok(hasher.finalize().as_bytes() == digest)
    }

    fn restart(&mut self) -> Result<()> {
        self.unfinished = None;
        let folder = self.place.parent(true)?.ok_or(LocalError::Gone)?;
        self.clear(&folder)?;
        let mode = OpenMode::write_create_new(0o600);
        let file = open_beneath(folder.as_fd(), self.temporary(), mode).map_err(file_error)?;
        self.unfinished = Some(Unfinished { folder, file });
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let unfinished = self.unfinished.as_mut().ok_or(LocalError::Failed)?;
        unfinished.file.write_all(bytes).map_err(file_error)
    }

    fn finish(&mut self) -> Result<()> {
        let Unfinished { folder, file } = self.unfinished.take().ok_or(LocalError::Failed)?;
        file.sync_all().map_err(file_error)?;
        if !same_file_at(folder.as_fd(), self.temporary(), &file).map_err(file_error)? {
            return Err(LocalError::Failed);
        }
        let name = Path::new(self.place.name());
        match self.rule {
            LocalRule::Replace => {
                match entry_type_at(folder.as_fd(), name).map_err(file_error)? {
                    None | Some(EntryType::File) => {}
                    Some(_) => return Err(LocalError::Exists),
                }
                rename_at(folder.as_fd(), self.temporary(), name).map_err(file_error)?;
            }
            LocalRule::NewOnly | LocalRule::Skip => self.publish_new(&folder, name)?,
            LocalRule::KeepBoth => {
                let mut names = (1..=MAX_NAMES).map(|it| numbered(self.place.name(), it));
                loop {
                    let name = names.next().ok_or(LocalError::Exists)?;
                    match self.publish_new(&folder, Path::new(&name)) {
                        Err(LocalError::Exists) => {}
                        published => break published?,
                    }
                }
            }
        }
        // The content is synced; a lost name is found by the next run.
        let _ = folder.sync_all();
        Ok(())
    }

    fn discard(&mut self) {
        self.unfinished = None;
        if let Ok(Some(folder)) = self.place.parent(false) {
            // What stays is removed by the next run for the same place.
            let _ = self.clear(&folder);
        }
    }
}

// --- Files of the transfers ----------------------------------------------

pub(super) struct WorkspaceFiles;

impl LocalFiles for WorkspaceFiles {
    fn check(&self, place: &str, rule: LocalRule, _size: Option<u64>) -> Result<()> {
        let place = Place::parse(place)?;
        place.writable()?;
        let Some(folder) = place.parent(false)? else {
            return Ok(());
        };
        let present = entry_type_at(folder.as_fd(), Path::new(place.name())).map_err(file_error)?;
        match (present, rule) {
            (None, _)
            | (Some(_), LocalRule::KeepBoth)
            | (Some(EntryType::File), LocalRule::Replace) => Ok(()),
            (Some(_), LocalRule::NewOnly | LocalRule::Skip | LocalRule::Replace) => {
                Err(LocalError::Exists)
            }
        }
    }

    fn folder(&self, place: &str) -> Result<()> {
        let place = Place::parse(place)?;
        place.writable()?;
        place
            .descend(&place.path, true)?
            .map(drop)
            .ok_or(LocalError::Gone)
    }

    fn source(&self, place: &str) -> Result<Box<dyn Source>> {
        Ok(Box::new(WorkspaceSource::open(&Place::parse(place)?)?))
    }

    fn sink(&self, place: &str, rule: LocalRule) -> Result<Box<dyn Sink>> {
        Ok(Box::new(WorkspaceSink::new(Place::parse(place)?, rule)?))
    }
}

/// Paths are relative to what is copied; the empty one is the source itself.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct LocalTree {
    pub(super) folders: Vec<String>,
    pub(super) files: Vec<String>,
}

/// Everything of a workspace folder or nothing: a part left out would look like
/// a complete copy. Blocks.
pub(super) fn local_tree(place: &LocalPlace) -> std::result::Result<LocalTree, HostFail> {
    let failed = |error: io::Error| HostFail::from(file_error(error));
    let root = open_dir_nofollow(&place.root).map_err(failed)?;
    let source = open_beneath(root.as_fd(), &place.path, OpenMode::read_only()).map_err(failed)?;
    let metadata = source.metadata().map_err(failed)?;
    if metadata.is_file() {
        return Ok(LocalTree {
            folders: Vec::new(),
            files: vec![String::new()],
        });
    }
    let limits = WalkLimits {
        max_depth: MAX_FOLDER_DEPTH,
        max_entries: MAX_FOLDER_ENTRIES,
        deadline: None,
    };
    let mut tree = LocalTree {
        folders: vec![String::new()],
        files: Vec::new(),
    };
    let mut walk = walk_beneath_fd(OwnedFd::from(source), limits).map_err(failed)?;
    for entry in walk.by_ref() {
        let entry = entry.map_err(|_| notice(UNUSABLE_FOLDER))?;
        let path = entry
            .rel_path
            .to_str()
            .ok_or_else(|| notice(UNUSABLE_FOLDER))?
            .to_owned();
        match entry.entry_type {
            EntryType::Dir => tree.folders.push(path),
            EntryType::File => tree.files.push(path),
            EntryType::Symlink | EntryType::Other => return Err(notice(UNUSABLE_FOLDER)),
        }
    }
    if walk.stopped().is_some() {
        return Err(notice(UNUSABLE_FOLDER));
    }
    Ok(tree)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn place(root: &Path, path: &str) -> TestResult<String> {
        Ok(place_text(root, Path::new(path))?)
    }

    fn save(root: &Path, path: &str, rule: LocalRule, text: &str) -> TestResult {
        let mut sink = WorkspaceFiles.sink(&place(root, path)?, rule)?;
        sink.restart()?;
        sink.write(text.as_bytes())?;
        Ok(sink.finish()?)
    }

    #[test]
    fn a_place_is_read_strictly() {
        for wrong in [
            "",
            "{}",
            r#"{"root":"ws","path":["a"]}"#,
            r#"{"root":"/ws","path":[]}"#,
            r#"{"root":"/ws","path":[".."]}"#,
            r#"{"root":"/ws","path":["a/b"]}"#,
            r#"{"root":"/ws","path":["a"],"more":1}"#,
        ] {
            assert!(
                Place::parse(&format!("{PREFIX}{wrong}")).is_err(),
                "{wrong}"
            );
        }
        assert!(Place::parse("/etc/passwd").is_err());
        assert!(place_text(Path::new("/ws"), Path::new("../a")).is_err());
        assert!(place_text(Path::new("ws"), Path::new("a")).is_err());
    }

    #[test]
    fn a_link_that_was_swapped_in_leads_nowhere() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (root, outside) = (dir.path().join("ws"), dir.path().join("outside"));
        fs::create_dir(&root)?;
        fs::create_dir(&outside)?;
        fs::write(outside.join("secret"), "secret")?;
        symlink(&outside, root.join("folder"))?;
        symlink(outside.join("secret"), root.join("file"))?;
        for path in ["folder/secret", "file"] {
            let source = WorkspaceFiles.source(&place(&root, path)?);
            assert!(source.is_err(), "{path}");
        }
        assert!(save(&root, "folder/new", LocalRule::NewOnly, "x").is_err());
        assert!(save(&root, "file", LocalRule::Replace, "x").is_err());
        assert!(WorkspaceFiles.folder(&place(&root, "folder/new")?).is_err());
        assert_eq!(fs::read_to_string(outside.join("secret"))?, "secret");
        assert_eq!(fs::read_dir(&outside)?.count(), 1);
        let whole = LocalPlace {
            root: dir.path().to_owned(),
            path: "ws".into(),
        };
        assert!(local_tree(&whole).is_err());
        Ok(())
    }

    #[test]
    fn protected_places_are_refused() -> TestResult {
        let dir = tempfile::tempdir()?;
        for path in [".git/config", "a/.harw/state"] {
            let place = place(dir.path(), path)?;
            let rule = LocalRule::Replace;
            assert!(WorkspaceFiles.check(&place, rule, None).is_err());
            assert!(WorkspaceFiles.folder(&place).is_err());
            assert!(WorkspaceFiles.sink(&place, rule).is_err());
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_file_is_replaced_only_when_the_rule_says_so() -> TestResult {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let read = |name: &str| fs::read_to_string(root.join("sub").join(name));
        WorkspaceFiles.check(&place(root, "sub/a.txt")?, LocalRule::NewOnly, None)?;
        save(root, "sub/a.txt", LocalRule::NewOnly, "one")?;
        for rule in [LocalRule::NewOnly, LocalRule::Skip] {
            let checked = WorkspaceFiles.check(&place(root, "sub/a.txt")?, rule, None);
            assert_eq!(checked, Err(LocalError::Exists));
            assert!(save(root, "sub/a.txt", rule, "two").is_err());
        }
        assert_eq!(read("a.txt")?, "one");
        save(root, "sub/a.txt", LocalRule::KeepBoth, "two")?;
        assert_eq!(read("a (2).txt")?, "two");
        save(root, "sub/a.txt", LocalRule::Replace, "four")?;
        assert_eq!(read("a.txt")?, "four");
        Ok(())
    }

    #[test]
    fn an_interrupted_download_starts_again_and_is_found_when_it_was_published() -> TestResult {
        let dir = tempfile::tempdir()?;
        let place = place(dir.path(), "a.txt")?;
        let mut first = WorkspaceFiles.sink(&place, LocalRule::NewOnly)?;
        first.restart()?;
        first.write(b"half")?;
        drop(first);
        assert!(!dir.path().join("a.txt").exists());

        let mut second = WorkspaceFiles.sink(&place, LocalRule::NewOnly)?;
        let digest = *blake3::hash(b"whole").as_bytes();
        assert!(!second.holds(5, &digest)?);
        second.restart()?;
        second.write(b"whole")?;
        second.finish()?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        let mut third = WorkspaceFiles.sink(&place, LocalRule::NewOnly)?;
        assert!(third.holds(5, &digest)?);
        assert!(!third.holds(5, &[0; 32])?);
        third.discard();
        assert_eq!(fs::read_to_string(dir.path().join("a.txt"))?, "whole");
        Ok(())
    }

    #[test]
    fn a_source_that_grows_has_changed() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("a"), "one")?;
        let mut source = WorkspaceFiles.source(&place(dir.path(), "a")?)?;
        assert_eq!(source.size()?, 3);
        let mut bytes = [0; 8];
        assert_eq!(source.read(&mut bytes)?, 3);
        fs::write(dir.path().join("a"), "one more")?;
        let mut last = source.read(&mut bytes);
        while matches!(last, Ok(read) if read > 0) {
            last = source.read(&mut bytes);
        }
        assert_eq!(last, Err(LocalError::Changed));
        Ok(())
    }
}
