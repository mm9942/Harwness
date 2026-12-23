//! Bounded, immutable pages of signed transitions. The owner writes and
//! syncs every page before referring to it from the journal's existing WAL.
//! A crash can leave an unused page but can never publish a partial prefix.
//! Hashes protect storage integrity; every consumer still replays the
//! original signatures, scope, lineage, high-water and independently held
//! checkpoint before accepting any route.

use std::{
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, same_file_at, write_atomic_at_with_outcome,
};
use harw_protocol::onion_rollover::{Digest, MAX_ROLLOVER_STATE, VERSION, digest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{HISTORY_LIMIT, Result, RolloverError};

/// A small active tail leaves room even for a concurrent recovery plan.
/// Legacy unpaged 32-row images still load before the first compaction.
const PAGE: usize = 8;
const MAX_PAGE_BYTES: usize = PAGE * MAX_ROLLOVER_STATE;
const MAX_HOT: usize = 32;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionArchive {
    pages: Vec<Digest>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page<T> {
    version: u16,
    anchor: Digest,
    sequence: usize,
    previous: Option<Digest>,
    transitions: Vec<T>,
}

impl DecisionArchive {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Compact only a verified owner image under its exclusive writer lease.
    /// This does not publish an active state, advance a checkpoint or replace
    /// any existing page, including files left by an interrupted transition.
    pub fn seal<T: Clone + Serialize>(
        directory: &File,
        anchor: Digest,
        history: &mut Vec<T>,
    ) -> Result<Self> {
        if history.len() > HISTORY_LIMIT {
            return Err(RolloverError::Capacity);
        }
        let count = history.len().saturating_sub(PAGE) / PAGE;
        let mut archive = Self::default();
        for (sequence, rows) in history.chunks_exact(PAGE).take(count).enumerate() {
            let page = Page {
                version: VERSION,
                anchor,
                sequence,
                previous: archive.pages.last().copied(),
                transitions: rows.to_vec(),
            };
            let bytes = serde_json::to_vec(&page).map_err(|_| RolloverError::Invalid)?;
            if bytes.len() > MAX_PAGE_BYTES {
                return Err(RolloverError::Capacity);
            }
            let hash = digest(&bytes);
            write(directory, hash, &bytes)?;
            archive.pages.push(hash);
        }
        history.drain(..count * PAGE);
        Ok(archive)
    }

    /// Reassemble before verifying signed history. An absent, replaced,
    /// reordered or foreign page fails the entire read, never just one row.
    pub fn restore<T: DeserializeOwned>(
        &self,
        directory: &File,
        anchor: Digest,
        history: &mut Vec<T>,
    ) -> Result<()> {
        if history.len() > MAX_HOT
            || self.pages.len() >= HISTORY_LIMIT / PAGE
            || self.pages.len() * PAGE + history.len() > HISTORY_LIMIT
            || (!self.pages.is_empty() && !(PAGE..2 * PAGE).contains(&history.len()))
        {
            return Err(RolloverError::Capacity);
        }
        if self.pages.is_empty() {
            return Ok(());
        }
        let mut rows = Vec::with_capacity(self.pages.len() * PAGE + history.len());
        let mut previous = None;
        for (sequence, &hash) in self.pages.iter().enumerate() {
            let bytes = read(directory, hash)?.ok_or(RolloverError::Storage)?;
            let page: Page<T> =
                serde_json::from_slice(&bytes).map_err(|_| RolloverError::Invalid)?;
            if page.version != VERSION
                || page.anchor != anchor
                || page.sequence != sequence
                || page.previous != previous
                || page.transitions.len() != PAGE
            {
                return Err(RolloverError::Invalid);
            }
            rows.extend(page.transitions);
            previous = Some(hash);
        }
        rows.append(history);
        *history = rows;
        Ok(())
    }
}

fn name(hash: Digest) -> String {
    use std::fmt::Write as _;
    let mut name = String::from("signed-history-v1-");
    for byte in hash {
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(".json");
    name
}

fn read(directory: &File, hash: Digest) -> Result<Option<Vec<u8>>> {
    let bad = |_| RolloverError::Storage;
    ensure_owned_directory(directory).map_err(bad)?;
    if directory.metadata().map_err(bad)?.mode() & 0o077 != 0 {
        return Err(RolloverError::Storage);
    }
    let filename = name(hash);
    let path = Path::new(&filename);
    let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        result => result.map_err(bad)?,
    };
    ensure_private_regular(&file).map_err(bad)?;
    let before = file.metadata().map_err(bad)?;
    if before.nlink() != 1 || before.len() > MAX_PAGE_BYTES as u64 {
        return Err(RolloverError::Storage);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_PAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(bad)?;
    let after = file.metadata().map_err(bad)?;
    if bytes.len() as u64 != before.len()
        || before.len() != after.len()
        || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        || !same_file_at(directory.as_fd(), path, &file).map_err(bad)?
        || digest(&bytes) != hash
    {
        return Err(RolloverError::Storage);
    }
    Ok(Some(bytes))
}

fn write(directory: &File, hash: Digest, bytes: &[u8]) -> Result<()> {
    if let Some(existing) = read(directory, hash)? {
        return if existing == bytes {
            // A prior crash may have left these bytes visible before the
            // parent directory sync. Reestablish durability before the WAL.
            directory
                .sync_all()
                .map_err(|_| RolloverError::OutcomeUncertain)
        } else {
            Err(RolloverError::Conflict)
        };
    }
    let filename = name(hash);
    match write_atomic_at_with_outcome(
        directory.as_fd(),
        OsStr::new(&filename),
        bytes,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) if read(directory, hash)?.as_deref() == Some(bytes) => {
            Ok(())
        }
        _ => Err(RolloverError::OutcomeUncertain),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn only_a_complete_ordered_prefix_under_the_original_anchor_reopens() -> TestResult {
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let root = File::open(temp.path())?;
        let original: Vec<_> = (0u64..51).collect();
        let mut hot = original.clone();
        let archive = DecisionArchive::seal(&root, [2; 32], &mut hot)?;
        assert_eq!(archive.pages.len(), 5);
        assert_eq!(hot.len(), 11);
        let mut restored = hot.clone();
        archive.restore(&root, [2; 32], &mut restored)?;
        assert_eq!(restored, original);
        let same = DecisionArchive::seal(&root, [2; 32], &mut restored)?;
        assert!(same == archive);
        assert!(archive.restore(&root, [1; 32], &mut hot).is_err());
        let mut reversed = archive.clone();
        reversed.pages.reverse();
        assert!(reversed.restore(&root, [2; 32], &mut hot).is_err());
        let first = archive.pages.first().ok_or("missing archive page")?;
        let path = temp.path().join(name(*first));
        std::fs::write(&path, b"{}")?;
        assert!(archive.restore(&root, [2; 32], &mut hot).is_err());
        assert!(DecisionArchive::seal(&root, [2; 32], &mut original.clone()).is_err());
        std::fs::remove_file(path)?;
        assert!(archive.restore(&root, [2; 32], &mut hot).is_err());
        assert_eq!(hot.len(), 11);
        Ok(())
    }
}
