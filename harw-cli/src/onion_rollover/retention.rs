//! The operator's explicit choice for the private key of a superseded
//! generation. It is recorded before its effect and never withdrawn. Without
//! an entry the key stays. No timer, start or default decides anything here.
use super::*;
use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, write_atomic_at_with_outcome};

const FILE: &str = "retired-keys-v1.json";
const MAX: u64 = 64 * 1024;
const UNREADABLE: &str = "retired key choices are unavailable or belong to another service";
const CONFLICT: &str = "another choice was already recorded for this retired generation";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Policy {
    /// A removed recipient never confirmed its replacement.
    Held,
    Archive,
    Delete,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    generation: u64,
    locator: String,
    /// Commitment of the Commit that superseded this generation.
    record: Digest,
    policy: Policy,
    requested_at_ms: u64,
    completed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Choices {
    version: u16,
    anchor: Digest,
    entries: Vec<Entry>,
}

impl Choices {
    fn find(&self, generation: u64) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.generation == generation)
    }

    pub(super) fn is_held(&self, generation: u64) -> bool {
        self.find(generation)
            .is_some_and(|entry| entry.policy == Policy::Held)
    }

    /// The recorded choice and whether its effect is complete.
    pub(super) fn describe(&self, generation: u64) -> (&'static str, bool) {
        self.find(generation).map_or(("keep", false), |entry| {
            let policy = match entry.policy {
                Policy::Held => "held",
                Policy::Archive => "archive",
                Policy::Delete => "delete",
            };
            (policy, entry.completed)
        })
    }

    /// The existing choice for exactly this superseded version.
    fn matching(&mut self, version: &RouteVersion, record: Digest) -> Result<Option<&mut Entry>> {
        let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.generation == version.generation || entry.locator == version.locator
        }) else {
            return Ok(None);
        };
        if entry.generation != version.generation
            || entry.locator != version.locator
            || entry.record != record
        {
            return Err(CONFLICT);
        }
        Ok(Some(entry))
    }

    fn save(&self, directory: &PrivateDirectory) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(|_| UNREADABLE)?;
        if bytes.len() as u64 > MAX {
            return Err(UNREADABLE);
        }
        directory.still_owned()?;
        directory.file(FILE)?;
        match write_atomic_at_with_outcome(
            directory.dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            _ => Err("retired key choice durability is uncertain"),
        }
    }
}

fn entry(version: &RouteVersion, record: Digest, policy: Policy) -> Result<Entry> {
    locator(version)?;
    Ok(Entry {
        generation: version.generation,
        locator: version.locator.clone(),
        record,
        policy,
        requested_at_ms: now_ms()?,
        completed: false,
    })
}

/// An absent file means no choice. Any unusable file is an error.
pub(super) fn load(directory: &PrivateDirectory, anchor: Digest) -> Result<Choices> {
    directory.still_owned()?;
    let Some(file) = directory.file(FILE)? else {
        return Ok(Choices {
            version: VERSION,
            anchor,
            entries: Vec::new(),
        });
    };
    let mut bytes = Vec::new();
    (&file)
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNREADABLE)?;
    if bytes.len() as u64 > MAX || !directory.same_file(FILE, &file)? {
        return Err(UNREADABLE);
    }
    let choices: Choices = serde_json::from_slice(&bytes).map_err(|_| UNREADABLE)?;
    let mut known = std::collections::HashSet::new();
    if choices.version != VERSION
        || choices.anchor != anchor
        || choices
            .entries
            .iter()
            .any(|entry| entry.generation == 0 || !known.insert(entry.generation))
    {
        return Err(UNREADABLE);
    }
    Ok(choices)
}

/// Keep a key although the recipient that never confirmed its replacement is
/// about to leave the roster. The caller holds the journal's writer lease.
pub(super) fn hold(
    directory: &PrivateDirectory,
    anchor: Digest,
    version: &RouteVersion,
    record: Digest,
) -> Result<()> {
    let mut choices = load(directory, anchor)?;
    if let Some(known) = choices.matching(version, record)? {
        return if known.policy == Policy::Held {
            Ok(())
        } else {
            Err(CONFLICT)
        };
    }
    choices.entries.push(entry(version, record, Policy::Held)?);
    choices.save(directory)
}

/// Record the reviewed choice before the first effect on the key. An
/// interrupted archive may still be finished by deletion.
pub(super) fn begin(
    directory: &PrivateDirectory,
    anchor: Digest,
    version: &RouteVersion,
    record: Digest,
    policy: Policy,
) -> Result<()> {
    if policy == Policy::Held {
        return Err(CONFLICT);
    }
    let mut choices = load(directory, anchor)?;
    match choices.matching(version, record)? {
        Some(known) if known.policy == policy => return Ok(()),
        Some(known) if known.policy != Policy::Held && !known.completed => {
            known.policy = policy;
            known.requested_at_ms = now_ms()?;
        }
        Some(_) => return Err(CONFLICT),
        None => choices.entries.push(entry(version, record, policy)?),
    }
    choices.save(directory)
}

pub(super) fn complete(
    directory: &PrivateDirectory,
    anchor: Digest,
    generation: u64,
) -> Result<()> {
    let mut choices = load(directory, anchor)?;
    let known = choices
        .entries
        .iter_mut()
        .find(|entry| entry.generation == generation && entry.policy != Policy::Held)
        .ok_or(CONFLICT)?;
    if known.completed {
        return Ok(());
    }
    known.completed = true;
    choices.save(directory)
}

/// An archived or deleted identity is never restored or published again, even
/// while its removal is still incomplete.
pub(super) fn refuse(
    directory: &PrivateDirectory,
    anchor: Digest,
    version: &RouteVersion,
) -> Result<()> {
    if load(directory, anchor)?.entries.iter().any(|entry| {
        entry.policy != Policy::Held
            && (entry.generation == version.generation || entry.locator == version.locator)
    }) {
        return Err("this Onion identity was retired and cannot be used again");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
    const FIRST: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const SECOND: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const ANCHOR: Digest = [7; 32];
    const RECORD: Digest = [8; 32];

    fn directory()
    -> std::result::Result<(tempfile::TempDir, PrivateDirectory), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = PrivateDirectory::open(root.path())?;
        Ok((root, directory))
    }

    fn version(generation: u64, locator: &str) -> RouteVersion {
        RouteVersion {
            generation,
            locator: locator.into(),
        }
    }

    #[test]
    fn a_choice_blocks_the_identity_before_and_after_its_effect() -> TestResult {
        let (root, dir) = directory()?;
        let old = version(1, FIRST);
        assert_eq!(load(&dir, ANCHOR)?.describe(1), ("keep", false));
        refuse(&dir, ANCHOR, &old)?;
        assert!(complete(&dir, ANCHOR, 1).is_err());
        assert!(dir.file(FILE)?.is_none());

        begin(&dir, ANCHOR, &old, RECORD, Policy::Delete)?;
        assert_eq!(load(&dir, ANCHOR)?.describe(1), ("delete", false));
        // Neither its generation nor its address can come back.
        assert!(refuse(&dir, ANCHOR, &old).is_err());
        assert!(refuse(&dir, ANCHOR, &version(1, SECOND)).is_err());
        assert!(refuse(&dir, ANCHOR, &version(5, FIRST)).is_err());
        refuse(&dir, ANCHOR, &version(2, SECOND))?;
        complete(&dir, ANCHOR, 1)?;
        assert_eq!(load(&dir, ANCHOR)?.describe(1), ("delete", true));
        assert!(refuse(&dir, ANCHOR, &old).is_err());
        let mode = std::fs::metadata(root.path().join(FILE))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn only_an_unfinished_choice_can_change() -> TestResult {
        let (_root, dir) = directory()?;
        let old = version(1, FIRST);
        begin(&dir, ANCHOR, &old, RECORD, Policy::Archive)?;
        begin(&dir, ANCHOR, &old, RECORD, Policy::Archive)?;
        assert!(begin(&dir, ANCHOR, &old, [9; 32], Policy::Archive).is_err());
        assert!(begin(&dir, ANCHOR, &version(1, SECOND), RECORD, Policy::Archive).is_err());
        assert!(begin(&dir, ANCHOR, &old, RECORD, Policy::Held).is_err());
        begin(&dir, ANCHOR, &old, RECORD, Policy::Delete)?;
        complete(&dir, ANCHOR, 1)?;
        // The same choice may be verified again, any other is refused.
        begin(&dir, ANCHOR, &old, RECORD, Policy::Delete)?;
        assert_eq!(load(&dir, ANCHOR)?.describe(1), ("delete", true));
        assert!(begin(&dir, ANCHOR, &old, RECORD, Policy::Archive).is_err());
        assert!(hold(&dir, ANCHOR, &old, RECORD).is_err());
        Ok(())
    }

    #[test]
    fn a_held_key_stays_usable_and_refuses_disposal() -> TestResult {
        let (_root, dir) = directory()?;
        let old = version(1, FIRST);
        hold(&dir, ANCHOR, &old, RECORD)?;
        hold(&dir, ANCHOR, &old, RECORD)?;
        let choices = load(&dir, ANCHOR)?;
        assert!(choices.is_held(1) && !choices.is_held(2));
        assert_eq!(choices.describe(1), ("held", false));
        for policy in [Policy::Archive, Policy::Delete] {
            assert!(begin(&dir, ANCHOR, &old, RECORD, policy).is_err());
        }
        assert!(complete(&dir, ANCHOR, 1).is_err());
        refuse(&dir, ANCHOR, &old)?;
        Ok(())
    }

    #[test]
    fn an_unusable_file_is_never_an_empty_list() -> TestResult {
        let (root, dir) = directory()?;
        let old = version(1, FIRST);
        begin(&dir, ANCHOR, &old, RECORD, Policy::Delete)?;
        assert!(load(&dir, [1; 32]).is_err());
        assert!(refuse(&dir, [1; 32], &version(2, SECOND)).is_err());
        let path = root.path().join(FILE);
        let valid: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let mut unknown = valid.clone();
        unknown["entries"][0]["note"] = "x".into();
        let mut twice = valid.clone();
        twice["entries"] = serde_json::json!([valid["entries"][0], valid["entries"][0]]);
        for bytes in [
            serde_json::to_vec(&unknown)?,
            serde_json::to_vec(&twice)?,
            Vec::new(),
            vec![b' '; 64 * 1024 + 1],
        ] {
            std::fs::write(&path, bytes)?;
            assert!(load(&dir, ANCHOR).is_err());
            assert!(refuse(&dir, ANCHOR, &version(2, SECOND)).is_err());
            assert!(begin(&dir, ANCHOR, &old, RECORD, Policy::Delete).is_err());
        }
        std::fs::write(&path, serde_json::to_vec(&valid)?)?;
        assert_eq!(load(&dir, ANCHOR)?.describe(1), ("delete", false));
        Ok(())
    }
}
