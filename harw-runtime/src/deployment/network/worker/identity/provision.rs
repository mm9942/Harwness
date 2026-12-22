//! One-shot delivery of a worker's private files over its own stdin. The
//! operator's launcher writes them into the container it just created. They
//! never pass through an image, an argument, the environment or a log.
use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Write as _},
    os::fd::{AsFd as _, BorrowedFd},
    path::Path,
    sync::OnceLock,
};

use harw_fsutil::{OpenMode, ensure_owned_directory, mkdir_at, open_beneath, open_dir_nofollow};
use harw_types::ContentDigest;
use zeroize::Zeroizing;

use super::super::MountedNetworkWorker;

const SELECTOR: &str = "HARW_EMBEDDED_WORKER_PROVISION";
/// Private directory on the container's own scratch file system.
const ROOT: &str = "/work/harw-worker";
const MAGIC: &[u8] = b"harw-worker-provision/1\n";
const DIGEST_BYTES: usize = 32;
/// Every file of a complete set with its largest size. Nothing else is
/// written, and none of them may be absent.
const FILES: [(&str, usize); 11] = [
    ("deployment.json", 64 * 1024),
    ("worker.toml", 128 * 1024),
    ("task.txt", 16 * 1024),
    ("issuer.pub", 1952),
    ("sender.credential", 8192),
    ("recipient.credential", 8192),
    ("route-transport.pub", 1952),
    ("sender-signing.seed", 32),
    ("transport.seed", 32),
    ("artifact.sig", 3309),
    ("publisher.pub", 1952),
];
/// All files at their largest size plus names and framing.
const MAX_WIRE: usize = 256 * 1024;
/// Own directories the worker expects below its root.
const DIRECTORIES: [&str; 3] = ["state", "cache", "session"];

/// Outcome of the only read of this process: refused, not selected, received.
static RECEIVED: OnceLock<Option<bool>> = OnceLock::new();

type Files = Vec<(&'static str, Zeroizing<Vec<u8>>)>;

impl MountedNetworkWorker {
    /// Where a provisioned worker finds its files.
    #[must_use]
    pub const fn provision_root() -> &'static str {
        ROOT
    }

    /// The exact bytes a launcher writes to the worker's stdin. `None` for an
    /// incomplete, unknown, repeated or oversized file.
    #[must_use]
    pub fn encode_provision(files: &[(&str, &[u8])]) -> Option<Zeroizing<Vec<u8>>> {
        if files.len() != FILES.len() {
            return None;
        }
        // Reserved up front so that a seed is never copied by a reallocation.
        let mut wire = Zeroizing::new(Vec::with_capacity(MAX_WIRE));
        wire.extend_from_slice(MAGIC);
        wire.extend_from_slice(&u32::try_from(files.len()).ok()?.to_be_bytes());
        for (index, (name, bytes)) in files.iter().enumerate() {
            let (_, limit) = FILES.iter().find(|(known, _)| known == name)?;
            if bytes.is_empty()
                || bytes.len() > *limit
                || files[..index].iter().any(|(earlier, _)| earlier == name)
            {
                return None;
            }
            wire.push(u8::try_from(name.len()).ok()?);
            wire.extend_from_slice(name.as_bytes());
            wire.extend_from_slice(&u32::try_from(bytes.len()).ok()?.to_be_bytes());
            wire.extend_from_slice(bytes);
        }
        let digest = ContentDigest::of(&wire);
        wire.extend_from_slice(digest.as_bytes());
        (wire.len() <= MAX_WIRE).then_some(wire)
    }
}

/// Receive this process's files if its launcher selected that. Without the
/// selector stdin is never touched. The set is read once per process.
pub(in crate::deployment::network::worker) fn receive() -> Option<()> {
    RECEIVED
        .get_or_init(|| {
            // The raw descriptor, because the shared stdin buffer would keep
            // a copy of the seeds.
            admit(
                std::env::var_os(SELECTOR).as_deref(),
                || {
                    std::io::stdin()
                        .as_fd()
                        .try_clone_to_owned()
                        .ok()
                        .map(File::from)
                },
                Path::new(ROOT),
            )
        })
        .map(|_| ())
}

/// Whether this process runs on files it received from its launcher.
pub(super) fn received() -> bool {
    matches!(RECEIVED.get(), Some(Some(true)))
}

fn admit<R: Read>(
    selector: Option<&OsStr>,
    input: impl FnOnce() -> Option<R>,
    root: &Path,
) -> Option<bool> {
    match selector {
        None => Some(false),
        Some(value) if value == "stdin" => {
            install(root, &decode(&mut input()?)?)?;
            Some(true)
        }
        Some(_) => None,
    }
}

/// Append exactly `count` bytes and return where they start.
fn fill(input: &mut impl Read, wire: &mut Vec<u8>, count: usize) -> Option<usize> {
    let start = wire.len();
    let end = start.checked_add(count).filter(|end| *end <= MAX_WIRE)?;
    wire.resize(end, 0);
    input.read_exact(&mut wire[start..]).ok()?;
    Some(start)
}

fn length(input: &mut impl Read, wire: &mut Vec<u8>) -> Option<usize> {
    let start = fill(input, wire, 4)?;
    usize::try_from(u32::from_be_bytes(wire[start..].try_into().ok()?)).ok()
}

/// Read one complete set. It ends at its declared end, not at end of input.
fn decode(input: &mut impl Read) -> Option<Files> {
    let mut wire = Zeroizing::new(Vec::with_capacity(MAX_WIRE));
    fill(input, &mut wire, MAGIC.len())?;
    if wire.as_slice() != MAGIC || length(input, &mut wire)? != FILES.len() {
        return None;
    }
    let mut files = Files::with_capacity(FILES.len());
    for _ in 0..FILES.len() {
        let at = fill(input, &mut wire, 1)?;
        let size = usize::from(wire[at]);
        let at = fill(input, &mut wire, size)?;
        let (name, limit) = *FILES
            .iter()
            .find(|(name, _)| name.as_bytes() == &wire[at..])?;
        let size = length(input, &mut wire)?;
        if size == 0 || size > limit || files.iter().any(|(known, _)| *known == name) {
            return None;
        }
        let at = fill(input, &mut wire, size)?;
        files.push((name, Zeroizing::new(wire[at..].to_vec())));
    }
    let digest = ContentDigest::of(&wire);
    let at = fill(input, &mut wire, DIGEST_BYTES)?;
    (wire[at..] == *digest.as_bytes()).then_some(files)
}

/// Create the root and everything in it. An existing root is never reused.
fn install(root: &Path, files: &[(&'static str, Zeroizing<Vec<u8>>)]) -> Option<()> {
    let parent = open_dir_nofollow(root.parent()?).ok()?;
    let name = Path::new(root.file_name()?);
    let directory = fresh(parent.as_fd(), name)?;
    for child in DIRECTORIES {
        fresh(directory.as_fd(), Path::new(child))?;
    }
    for (name, bytes) in files {
        let mut file = open_beneath(
            directory.as_fd(),
            Path::new(name),
            OpenMode::write_create_new(0o600),
        )
        .ok()?;
        file.write_all(bytes).ok()?;
        file.sync_all().ok()?;
    }
    Some(())
}

fn fresh(parent: BorrowedFd<'_>, name: &Path) -> Option<File> {
    if !mkdir_at(parent, name, 0o700).ok()? {
        return None;
    }
    let directory = open_beneath(parent, name, OpenMode::read_only()).ok()?;
    ensure_owned_directory(&directory).ok()?;
    Some(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn set() -> Vec<(&'static str, &'static [u8])> {
        FILES
            .iter()
            .map(|(name, _)| (*name, name.as_bytes()))
            .collect()
    }

    fn wire() -> Result<Vec<u8>, &'static str> {
        Ok(MountedNetworkWorker::encode_provision(&set())
            .ok_or("encode")?
            .to_vec())
    }

    /// The same frame with a correct digest over changed content.
    fn sealed(mut body: Vec<u8>) -> Vec<u8> {
        let digest = ContentDigest::of(&body);
        body.extend_from_slice(digest.as_bytes());
        body
    }

    #[test]
    fn a_complete_set_arrives_once_in_private_files() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("worker");
        let mut bytes = wire()?;
        // The declared end counts, not the end of the input.
        bytes.extend_from_slice(b"later");
        let mut input = bytes.as_slice();
        let selected = Some(OsStr::new("stdin"));
        let reader = &mut input;
        assert_eq!(admit(selected, move || Some(reader), &root), Some(true));
        assert_eq!(input, b"later");
        assert_eq!(fs::metadata(&root)?.permissions().mode() & 0o777, 0o700);
        for (name, content) in set() {
            let path = root.join(name);
            assert_eq!(fs::read(&path)?, content);
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        }
        for name in DIRECTORIES {
            assert_eq!(
                fs::metadata(root.join(name))?.permissions().mode() & 0o777,
                0o700
            );
        }
        // An existing root is never filled a second time.
        let bytes = wire()?;
        assert_eq!(admit(selected, || Some(bytes.as_slice()), &root), None);
        Ok(())
    }

    #[test]
    fn nothing_is_read_without_the_exact_selector() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("worker");
        let mut asked = false;
        let input = || {
            asked = true;
            None::<&[u8]>
        };
        assert_eq!(admit(None, input, &root), Some(false));
        assert!(!asked && !root.exists());
        let bytes = wire()?;
        for value in ["", "STDIN", "file"] {
            let input = || Some(bytes.as_slice());
            assert_eq!(admit(Some(OsStr::new(value)), input, &root), None);
        }
        assert!(!root.exists());
        Ok(())
    }

    #[test]
    fn a_truncated_or_changed_set_is_refused() -> TestResult {
        let bytes = wire()?;
        assert!(decode(&mut bytes.as_slice()).is_some());
        for length in [0, 3, MAGIC.len() + 4, bytes.len() / 2, bytes.len() - 1] {
            assert!(decode(&mut &bytes[..length]).is_none(), "{length}");
        }
        for at in [0, MAGIC.len() + 3, bytes.len() / 2, bytes.len() - 1] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            assert!(decode(&mut changed.as_slice()).is_none(), "{at}");
        }
        Ok(())
    }

    #[test]
    fn unknown_repeated_and_oversized_files_are_refused_on_both_sides() -> TestResult {
        let mut unknown = set();
        unknown[0].0 = "authorized_keys";
        let mut repeated = set();
        repeated[1] = repeated[0];
        let mut empty = set();
        empty[2].1 = b"";
        let large = vec![7; 33];
        let mut oversized: Vec<(&str, &[u8])> = set();
        oversized[7].1 = &large;
        for files in [&unknown, &repeated, &empty, &oversized, &set()[1..].to_vec()] {
            assert!(MountedNetworkWorker::encode_provision(files).is_none());
        }

        // A foreign writer with a valid digest gets no further.
        for files in [&unknown, &repeated, &empty, &oversized] {
            let mut body = MAGIC.to_vec();
            body.extend_from_slice(&u32::try_from(files.len())?.to_be_bytes());
            for (name, bytes) in files {
                body.push(u8::try_from(name.len())?);
                body.extend_from_slice(name.as_bytes());
                body.extend_from_slice(&u32::try_from(bytes.len())?.to_be_bytes());
                body.extend_from_slice(bytes);
            }
            assert!(decode(&mut sealed(body).as_slice()).is_none());
        }
        Ok(())
    }

    #[test]
    fn the_largest_set_fits_the_total_limit() {
        let content: usize = FILES.iter().map(|(name, size)| name.len() + size + 5).sum();
        assert!(MAGIC.len() + 4 + content + DIGEST_BYTES <= MAX_WIRE);
    }
}
