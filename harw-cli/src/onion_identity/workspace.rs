//! Identity custody for the managed Workspace. The caller holds the Workspace
//! publisher lock across provisioning, verification and publication.

use std::{ffi::OsStr, fs::File, io, os::fd::AsFd as _, path::Path};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, entry_type_at, read_dir_names, write_atomic_at_checked,
};
use harw_onion::{OnionLocator, OnionServer, OnionServerConfig, rotation::LocatorGeneration};
use harw_types::NodeId;
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{
    KEY_FILE, backup_dir,
    client::SEALED,
    sealed::{Authority, Custody, MAX_KEY, Pin, child, directory, read, remove_matching},
};

pub(crate) const NICKNAME: &str = "harw-workspace";
const DIRECTORY: &str = "r18-workspace-onion";
const LOCATOR: &str = "locator";
const POLICY: &str = "r18-agent-tools.toml";
const MAX_POLICY: usize = 16 * 1024;
const MAX_SEALED: usize = 64 * 1024;
/// Plaintext record of earlier releases. It is migration evidence only.
const RECORD: &str = "harw-workspace.v1";
const MAX_RECORD: usize = MAX_KEY + 160;
const INVALID: &str = "incompatible or unsafe Workspace Onion identity";
const LOST: &str = "Workspace Onion key and its encrypted backup are both missing";
const FLOORLESS: &str = "Workspace Onion backup has no matching identity custody";
const MIGRATE: &str =
    "legacy plaintext Workspace Onion backup needs the original live identity to migrate";
const UNTRUSTED: &str = "invalid Workspace listener authority in the owner policy";

/// The listener pin from the owner policy. Its remaining fields belong to
/// the publisher, which has validated the whole document before this runs.
#[derive(Deserialize)]
struct ListenerPolicy {
    listener_node: NodeId,
    listener_fingerprint_hex: String,
}

fn listener_authority(home: &File) -> Result<Authority, String> {
    let Some(bytes) = read(home, POLICY, MAX_POLICY)? else {
        // Offline publisher tests provision without an owner policy. A
        // policy that appears later selects another scope and is refused.
        #[cfg(test)]
        return Ok(Authority::fixture(0));
        #[cfg(not(test))]
        return Err(UNTRUSTED.into());
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| UNTRUSTED)?;
    let policy: ListenerPolicy = toml::from_str(text).map_err(|_| UNTRUSTED)?;
    let fingerprint: [u8; 32] =
        crate::session_listener::decode_hex(&policy.listener_fingerprint_hex)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(UNTRUSTED)?;
    Ok(Authority::pinned(&policy.listener_node, fingerprint))
}

fn existing(parent: &File, name: &Path) -> Result<Option<File>, String> {
    if entry_type_at(parent.as_fd(), name)
        .map_err(|_| INVALID)?
        .is_none()
    {
        return Ok(None);
    }
    child(parent, name, false).map(Some)
}

fn key_directory(root: &File, create: bool) -> Result<Option<File>, String> {
    let mut current = root.try_clone().map_err(|_| INVALID)?;
    for part in ["state", "keystore", "hss", NICKNAME] {
        if part == NICKNAME
            && read_dir_names(current.as_fd())
                .map_err(|_| INVALID)?
                .iter()
                .any(|name| name != NICKNAME)
        {
            return Err(INVALID.into());
        }
        let next = if create {
            child(&current, Path::new(part), true)?
        } else {
            let Some(next) = existing(&current, Path::new(part))? else {
                return Ok(None);
            };
            next
        };
        if part == "state"
            && let Some(runtime) = existing(&next, Path::new("hss"))?
        {
            if entry_type_at(runtime.as_fd(), Path::new(super::NICKNAME))
                .map_err(|_| INVALID)?
                .is_some()
            {
                return Err(INVALID.into());
            }
            let _slot = existing(&runtime, Path::new(NICKNAME))?;
        }
        current = next;
    }
    Ok(Some(current))
}

fn write_new(dir: &File, name: &str, bytes: &[u8]) -> Result<(), String> {
    let outcome = write_atomic_at_checked(
        dir.as_fd(),
        OsStr::new(name),
        bytes,
        AtomicWriteOptions::private(),
        || match entry_type_at(dir.as_fd(), Path::new(name))? {
            None => Ok(()),
            Some(_) => Err(io::Error::other(INVALID)),
        },
    )
    .map_err(|_| INVALID)?;
    match outcome {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(INVALID.into()),
    }
}

fn parse_locator(bytes: &[u8]) -> Result<OnionLocator, String> {
    std::str::from_utf8(bytes)
        .map_err(|_| INVALID)?
        .trim()
        .parse()
        .map_err(|_| INVALID.into())
}

/// A digest-checked plaintext record: `blake3 || locator "\n" || key`.
struct Plaintext {
    bytes: Zeroizing<Vec<u8>>,
    key: usize,
    pin: Pin,
}

impl Plaintext {
    fn parse(bytes: Zeroizing<Vec<u8>>) -> Result<Self, String> {
        let (digest, body) = bytes.split_at_checked(32).ok_or(INVALID)?;
        if digest != blake3::hash(body).as_bytes() {
            return Err(INVALID.into());
        }
        let split = body.iter().position(|c| *c == b'\n').ok_or(INVALID)?;
        let locator = parse_locator(&body[..split])?;
        let key = &body[split + 1..];
        if !(1..=MAX_KEY).contains(&key.len()) {
            return Err(INVALID.into());
        }
        let pin = Pin::new(LocatorGeneration::FIRST, &locator, key);
        let key = digest.len() + split + 1;
        Ok(Self { bytes, key, pin })
    }

    fn key(&self) -> &[u8] {
        &self.bytes[self.key..]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Restore,
    Inspect,
    Backup,
}

struct Store<'a> {
    path: &'a Path,
    authority: Authority,
    parent: File,
    root: File,
    slot: Option<File>,
    live: Option<Zeroizing<Vec<u8>>>,
    locator: Option<OnionLocator>,
    backup: Option<File>,
    sealed: bool,
    plaintext: Option<Plaintext>,
    custody: Option<Custody>,
}

impl<'a> Store<'a> {
    /// Read all identity evidence without creating or changing any of it.
    fn open(path: &'a Path) -> Result<Self, String> {
        if path.file_name() != Some(OsStr::new(DIRECTORY)) {
            return Err(INVALID.into());
        }
        let home = path.parent().ok_or(INVALID)?;
        let parent = directory(home)?;
        let authority = listener_authority(&parent)?;
        let root = child(&parent, Path::new(DIRECTORY), false)?;
        let _cache = existing(&root, Path::new("cache"))?;
        let slot = key_directory(&root, false)?;
        let live = slot
            .as_ref()
            .map(|dir| read(dir, KEY_FILE, MAX_KEY))
            .transpose()?
            .flatten();
        let locator = read(&root, LOCATOR, 128)?
            .map(|bytes| parse_locator(&bytes))
            .transpose()?;
        let sibling = backup_dir(path);
        let backup = existing(&parent, Path::new(sibling.file_name().ok_or(INVALID)?))?;
        let mut sealed = false;
        let mut plaintext = None;
        if let Some(dir) = &backup {
            if read_dir_names(dir.as_fd())
                .map_err(|_| INVALID)?
                .iter()
                .any(|name| !(name == SEALED || name == RECORD))
            {
                return Err(INVALID.into());
            }
            sealed = read(dir, SEALED, MAX_SEALED)?.is_some();
            plaintext = read(dir, RECORD, MAX_RECORD)?
                .map(Plaintext::parse)
                .transpose()?;
        }
        let mut store = Self {
            path,
            authority,
            parent,
            root,
            slot,
            live,
            locator,
            backup,
            sealed,
            plaintext,
            custody: None,
        };
        if Custody::exists(home, path)? {
            store.custody = Some(store.open_custody(false)?);
        }
        Ok(store)
    }

    fn open_custody(&self, initialize: bool) -> Result<Custody, String> {
        Custody::open(
            self.path.parent().ok_or(INVALID)?,
            self.path,
            &backup_dir(self.path),
            ("workspace-agent", NICKNAME, NICKNAME),
            &self.authority,
            initialize,
        )
    }

    /// The recorded pin, or `None` while no backup or custody exists. An
    /// empty or damaged backup and a lost floor must never look like first use.
    fn pin(&self) -> Result<Option<Pin>, String> {
        if let Some(record) = &self.plaintext {
            let live = self.live.as_ref().ok_or(MIGRATE)?;
            if live.as_slice() != record.key() {
                return Err(INVALID.into());
            }
        }
        let recorded = self.plaintext.as_ref().map(|record| &record.pin);
        let Some(custody) = &self.custody else {
            if self.sealed {
                return Err(FLOORLESS.into());
            }
            if self.backup.is_some() && recorded.is_none() {
                return Err(INVALID.into());
            }
            return Ok(recorded.cloned());
        };
        let pin = custody.current()?;
        let changed = recorded.is_some_and(|old| *old != pin);
        if changed || pin.generation()? != LocatorGeneration::FIRST {
            return Err(INVALID.into());
        }
        Ok(Some(pin))
    }

    /// Arti itself must load the live key under this exact nickname.
    fn verify(&self, expected: Option<&OnionLocator>) -> Result<(), String> {
        let mut config = OnionServerConfig::new(self.path.join("state"), self.path.join("cache"));
        config.nickname = NICKNAME.into();
        if let Some(locator) = expected {
            config.virtual_port = locator.port();
        }
        let actual = OnionServer::stored_identity(&config)
            .map_err(|_| INVALID)?
            .ok_or(INVALID)?;
        if expected.is_some_and(|locator| *locator != actual) {
            return Err(INVALID.into());
        }
        Ok(())
    }

    /// First use, or an identity whose first publication was interrupted.
    fn unbacked(&self, op: Operation) -> Result<(bool, Option<OnionLocator>), String> {
        let Some(live) = &self.live else {
            if self.locator.is_some() || op == Operation::Backup {
                return Err(INVALID.into());
            }
            if let Some(dir) = &self.slot
                && !read_dir_names(dir.as_fd())
                    .map_err(|_| INVALID)?
                    .is_empty()
            {
                return Err(INVALID.into());
            }
            return Ok((false, None));
        };
        if op != Operation::Restore {
            self.verify(self.locator.as_ref())?;
        }
        if op == Operation::Backup {
            let locator = self.locator.as_ref().ok_or(INVALID)?;
            self.seal(&Pin::new(LocatorGeneration::FIRST, locator, live), live)?;
        }
        Ok((op == Operation::Backup, self.locator.clone()))
    }

    fn restore_live(&self, key: &[u8]) -> Result<(), String> {
        let slot = key_directory(&self.root, true)?.ok_or(INVALID)?;
        write_new(&slot, KEY_FILE, key)?;
        if read(&slot, KEY_FILE, MAX_KEY)?
            .as_deref()
            .map(Vec::as_slice)
            != Some(key)
        {
            return Err(INVALID.into());
        }
        Ok(())
    }

    /// The caller has verified `key` as the live identity of `pin`. A crash
    /// after the floor is recorded resumes here on the next publication.
    fn seal(&self, pin: &Pin, key: &[u8]) -> Result<(), String> {
        let created;
        let custody = if let Some(custody) = &self.custody {
            custody
        } else {
            created = self.open_custody(true)?;
            if !created.fresh {
                return Err(INVALID.into());
            }
            created.record(pin)?;
            &created
        };
        let sibling = backup_dir(self.path);
        let name = Path::new(sibling.file_name().ok_or(INVALID)?);
        let dir = child(&self.parent, name, true)?;
        if !self.sealed {
            custody.backup(&dir, SEALED, pin, key)?;
        }
        if custody.restore(&dir, SEALED, pin)?.as_slice() != key {
            return Err(INVALID.into());
        }
        // No deletion until the floor and the exact readback both exist.
        if let Some(record) = &self.plaintext {
            remove_matching(&dir, RECORD, &record.bytes)?;
        }
        Ok(())
    }
}

fn check(path: &Path, op: Operation) -> Result<(bool, Option<OnionLocator>), String> {
    let store = Store::open(path)?;
    let Some(pin) = store.pin()? else {
        return store.unbacked(op);
    };
    let locator = pin.locator()?;
    if store.locator.as_ref().is_some_and(|value| *value != locator) {
        return Err(INVALID.into());
    }
    let saved = match (&store.custody, &store.backup) {
        (Some(custody), Some(dir)) if store.sealed => Some(custody.restore(dir, SEALED, &pin)?),
        _ => None,
    };
    let Some(live) = &store.live else {
        let key = saved.ok_or(LOST)?;
        if op != Operation::Restore {
            return Err(INVALID.into());
        }
        store.restore_live(&key)?;
        return Ok((true, Some(locator)));
    };
    pin.check(live)?;
    if saved
        .as_ref()
        .is_some_and(|key| key.as_slice() != live.as_slice())
    {
        return Err(INVALID.into());
    }
    if op != Operation::Restore {
        store.verify(Some(&locator))?;
    }
    if op != Operation::Backup || (saved.is_some() && store.plaintext.is_none()) {
        return Ok((false, Some(locator)));
    }
    // Migration also needs the locator recorded by this publication.
    if store.plaintext.is_some() && store.locator.is_none() {
        return Err(INVALID.into());
    }
    store.seal(&pin, live)?;
    Ok((true, Some(locator)))
}

/// Reinstall a missing live key from the sealed backup only. `false` means
/// that a live key exists or that no identity was ever recorded.
pub(crate) fn restore_if_missing(path: &Path) -> Result<bool, String> {
    check(path, Operation::Restore).map(|result| result.0)
}

pub(crate) fn expected_locator(path: &Path) -> Result<Option<OnionLocator>, String> {
    check(path, Operation::Inspect).map(|result| result.1)
}

/// Seal the published identity, or migrate its earlier plaintext record.
/// `false` means that a matching sealed backup already exists.
pub(crate) fn backup_now(path: &Path) -> Result<bool, String> {
    check(path, Operation::Backup).map(|result| result.0)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    use harw_fsutil::open_dir_nofollow;

    use super::super::{key_path, private_dirs, write_private};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn setup(parent: &Path) -> TestResult<PathBuf> {
        private_dirs(parent)?;
        let path = parent.canonicalize()?.join(DIRECTORY);
        for dir in [path.clone(), path.join("state"), path.join("cache")] {
            private_dirs(&dir)?;
        }
        Ok(path)
    }

    fn key(path: &Path) -> PathBuf {
        path.join("state/keystore/hss")
            .join(NICKNAME)
            .join(KEY_FILE)
    }

    fn custody(path: &Path) -> PathBuf {
        path.with_file_name(".onion-identity-custody")
    }

    fn custody_slot(path: &Path) -> PathBuf {
        custody(path).join(
            blake3::hash(path.as_os_str().as_encoded_bytes())
                .to_hex()
                .as_str(),
        )
    }

    fn write_policy(path: &Path, fingerprint: &str) -> TestResult {
        let text = format!(
            r#"service_nickname = "{NICKNAME}"
listener_node = "fixture-workspace"
listener_fingerprint_hex = "{fingerprint}"
tools = ["fs.read"]
"#
        );
        write_private(&path.with_file_name(POLICY), text.as_bytes())?;
        Ok(())
    }

    /// The plaintext format written by earlier releases.
    fn plaintext(locator: &OnionLocator, key: &[u8]) -> Vec<u8> {
        let mut body = format!("{locator}\n").into_bytes();
        body.extend_from_slice(key);
        let mut record = blake3::hash(&body).as_bytes().to_vec();
        record.extend_from_slice(&body);
        record
    }

    fn write_plaintext(path: &Path, record: &[u8]) -> TestResult<PathBuf> {
        let dir = backup_dir(path);
        private_dirs(&dir)?;
        write_private(&dir.join(RECORD), record)?;
        Ok(dir.join(RECORD))
    }

    fn refused(path: &Path) -> bool {
        restore_if_missing(path).is_err()
            && expected_locator(path).is_err()
            && backup_now(path).is_err()
    }

    /// A published identity that has not been backed up yet.
    struct Published {
        _home: tempfile::TempDir,
        dir: PathBuf,
        pin: OnionLocator,
        key: Vec<u8>,
    }

    fn published() -> TestResult<Published> {
        let home = tempfile::tempdir()?;
        let dir = setup(home.path())?;
        write_policy(&dir, &"07".repeat(32))?;
        let mut config = OnionServerConfig::new(dir.join("state"), dir.join("cache"));
        config.nickname = NICKNAME.into();
        let pin = OnionServer::provision_identity(&config)?;
        write_private(&dir.join(LOCATOR), format!("{pin}\n").as_bytes())?;
        let key = fs::read(key(&dir))?;
        Ok(Published {
            _home: home,
            dir,
            pin,
            key,
        })
    }

    #[test]
    fn workspace_round_trip_keeps_the_arti_pin_and_ignores_the_legacy_backup() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dir = setup(tmp.path())?;
        let legacy = tmp.path().join("r18-agent-tools-onion");
        let old = backup_dir(&legacy).join(KEY_FILE);
        private_dirs(&backup_dir(&legacy))?;
        write_private(&old, b"legacy")?;
        assert!(restore_if_missing(&legacy).is_err());
        assert!(!restore_if_missing(&dir)?);
        assert!(expected_locator(&dir)?.is_none());
        assert!(!key(&dir).exists());

        let mut config = OnionServerConfig::new(dir.join("state"), dir.join("cache"));
        config.nickname = NICKNAME.into();
        let pin = OnionServer::provision_identity(&config)?;
        assert!(expected_locator(&dir)?.is_none());
        assert!(backup_now(&dir).is_err());
        assert!(!custody(&dir).exists());
        write_private(&dir.join(LOCATOR), format!("{pin}\n").as_bytes())?;
        assert!(backup_now(&dir)?);
        assert!(!backup_now(&dir)?);
        fs::remove_dir_all(dir.join("state"))?;
        let wrong = OnionLocator::new(pin.host(), if pin.port() == 443 { 80 } else { 443 })?;
        write_private(&dir.join(LOCATOR), wrong.to_string().as_bytes())?;
        assert!(restore_if_missing(&dir).is_err());
        assert!(!key(&dir).exists());
        fs::remove_file(dir.join(LOCATOR))?;
        assert!(expected_locator(&dir).is_err());
        assert!(restore_if_missing(&dir)?);
        assert!(!restore_if_missing(&dir)?);
        assert_eq!(expected_locator(&dir)?.as_ref(), Some(&pin));
        assert_eq!(OnionServer::stored_identity(&config)?, Some(pin));
        assert!(!key_path(&dir).exists());
        assert_eq!(fs::read(old)?, b"legacy");

        fs::remove_file(key(&dir))?;
        write_private(&backup_dir(&dir).join(SEALED), b"damaged")?;
        assert!(refused(&dir));
        assert!(!key(&dir).exists());
        Ok(())
    }

    #[test]
    fn workspace_rejects_foreign_slots_and_aliased_stores_before_writing() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dir = setup(tmp.path())?;
        let root = File::from(open_dir_nofollow(&dir)?);
        let fresh = key_directory(&root, true)?.ok_or("missing slot")?;
        write_new(&fresh, "foreign-key", b"unrecognized")?;
        assert!(write_new(&fresh, "foreign-key", b"replacement").is_err());
        assert!(expected_locator(&dir).is_err());
        fs::remove_file(key(&dir).with_file_name("foreign-key"))?;
        assert!(expected_locator(&dir)?.is_none());
        let old = key_path(&dir);
        private_dirs(old.parent().ok_or("no parent")?)?;
        assert!(restore_if_missing(&dir).is_err());
        assert!(expected_locator(&dir).is_err());
        fs::remove_dir_all(dir.join("state/keystore"))?;
        let other = tmp.path().join("other");
        private_dirs(&other)?;
        symlink(&other, dir.join("state/keystore"))?;
        assert!(restore_if_missing(&dir).is_err());
        fs::remove_file(dir.join("state/keystore"))?;
        symlink(&other, backup_dir(&dir))?;
        assert!(backup_now(&dir).is_err());
        assert!(expected_locator(&dir).is_err());
        fs::remove_file(backup_dir(&dir))?;
        symlink(&other, custody(&dir))?;
        assert!(refused(&dir));
        fs::remove_file(custody(&dir))?;
        symlink(other.join("missing"), dir.join(LOCATOR))?;
        assert!(restore_if_missing(&dir).is_err());
        fs::remove_file(dir.join(LOCATOR))?;
        let target = key(&dir);
        let _slot = key_directory(&root, true)?.ok_or("missing slot")?;
        write_private(&target, b"linked")?;
        assert!(expected_locator(&dir).is_err());
        fs::hard_link(&target, other.join("alias"))?;
        assert!(restore_if_missing(&dir).is_err());
        assert!(!backup_dir(&dir).exists());
        assert!(!custody(&dir).exists());
        Ok(())
    }

    #[test]
    fn first_use_creates_neither_custody_nor_backup() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let dir = setup(tmp.path())?;
        write_policy(&dir, &"07".repeat(32))?;
        assert!(!restore_if_missing(&dir)?);
        assert!(expected_locator(&dir)?.is_none());
        assert!(backup_now(&dir).is_err());
        assert!(!custody(&dir).exists());
        assert!(!backup_dir(&dir).exists());
        private_dirs(&backup_dir(&dir))?;
        assert!(refused(&dir));
        assert!(!custody(&dir).exists());
        Ok(())
    }

    #[test]
    fn sealed_backup_hides_the_key_and_restores_it_after_state_loss() -> TestResult {
        let Published {
            _home,
            dir,
            pin,
            key: secret,
        } = published()?;
        assert!(!restore_if_missing(&dir)?);
        assert!(backup_now(&dir)?);
        let mut files = Vec::new();
        for store in [backup_dir(&dir), custody_slot(&dir)] {
            for entry in fs::read_dir(store)? {
                files.push(entry?.path());
            }
        }
        // One envelope, the local wrapping key and the generation floor.
        assert_eq!(files.len(), 3);
        for file in files {
            assert!(
                !fs::read(file)?
                    .windows(secret.len())
                    .any(|part| part == secret.as_slice())
            );
        }
        fs::remove_dir_all(dir.join("state"))?;
        assert!(expected_locator(&dir).is_err());
        assert!(backup_now(&dir).is_err());
        assert!(!key(&dir).exists());
        assert!(restore_if_missing(&dir)?);
        assert!(fs::read(key(&dir))? == secret);
        assert_eq!(expected_locator(&dir)?, Some(pin));
        assert!(!backup_now(&dir)?);
        Ok(())
    }

    #[test]
    fn interrupted_backup_is_resealed_only_from_the_verified_live_key() -> TestResult {
        let Published {
            _home,
            dir,
            pin,
            key: secret,
        } = published()?;
        assert!(backup_now(&dir)?);
        let sealed = backup_dir(&dir).join(SEALED);
        fs::remove_file(&sealed)?;
        assert!(!restore_if_missing(&dir)?);
        assert_eq!(expected_locator(&dir)?, Some(pin));
        assert!(backup_now(&dir)?);
        assert!(!backup_now(&dir)?);
        fs::remove_dir_all(backup_dir(&dir))?;
        assert!(backup_now(&dir)?);

        write_private(&key(&dir), b"another identity")?;
        assert!(refused(&dir));
        fs::remove_file(&sealed)?;
        assert!(refused(&dir));
        assert!(!sealed.exists());
        fs::remove_file(key(&dir))?;
        assert_eq!(restore_if_missing(&dir), Err(LOST.into()));
        assert!(refused(&dir));
        assert!(!key(&dir).exists());
        write_private(&key(&dir), &secret)?;
        assert!(backup_now(&dir)?);
        Ok(())
    }

    #[test]
    fn plaintext_record_migrates_once_and_an_interrupted_migration_resumes() -> TestResult {
        let Published {
            _home,
            dir,
            pin,
            key: secret,
        } = published()?;
        let record = plaintext(&pin, &secret);
        let old = write_plaintext(&dir, &record)?;
        assert!(!restore_if_missing(&dir)?);
        assert_eq!(expected_locator(&dir)?.as_ref(), Some(&pin));
        assert!(old.exists());
        assert!(!custody(&dir).exists());
        fs::remove_file(dir.join(LOCATOR))?;
        assert!(backup_now(&dir).is_err());
        assert!(old.exists());
        write_private(&dir.join(LOCATOR), format!("{pin}\n").as_bytes())?;
        assert!(backup_now(&dir)?);
        assert!(!old.exists());
        assert!(!backup_now(&dir)?);

        // Interrupted after the envelope was written but before removal.
        let sealed = backup_dir(&dir).join(SEALED);
        write_plaintext(&dir, &record)?;
        let envelope = fs::read(&sealed)?;
        assert!(!restore_if_missing(&dir)?);
        assert!(backup_now(&dir)?);
        assert!(!old.exists());
        assert!(fs::read(&sealed)? == envelope);
        assert!(!backup_now(&dir)?);

        // Interrupted after the floor was recorded but before sealing.
        fs::remove_file(&sealed)?;
        write_plaintext(&dir, &record)?;
        assert!(backup_now(&dir)?);
        assert!(!old.exists());
        assert!(sealed.exists());

        fs::remove_dir_all(dir.join("state"))?;
        assert!(restore_if_missing(&dir)?);
        assert!(fs::read(key(&dir))? == secret);
        Ok(())
    }

    #[test]
    fn plaintext_record_is_never_restored_or_removed_on_mismatch() -> TestResult {
        let Published {
            _home,
            dir,
            pin,
            key: secret,
        } = published()?;
        let record = plaintext(&pin, &secret);
        let old = write_plaintext(&dir, &record)?;
        fs::remove_file(key(&dir))?;
        assert_eq!(restore_if_missing(&dir), Err(MIGRATE.into()));
        assert!(refused(&dir));
        assert!(!key(&dir).exists());
        assert!(!custody(&dir).exists());
        assert!(fs::read(&old)? == record);

        write_private(&key(&dir), &secret)?;
        let other = plaintext(&pin, b"another identity");
        let mut damaged = record.clone();
        damaged[0] ^= 0x80;
        for invalid in [&other, &damaged] {
            write_plaintext(&dir, invalid)?;
            assert!(refused(&dir));
            assert!(fs::read(&old)? == *invalid);
        }
        assert!(!custody(&dir).exists());

        // An older key next to a valid envelope stays untouched as well.
        fs::remove_dir_all(backup_dir(&dir))?;
        assert!(backup_now(&dir)?);
        write_plaintext(&dir, &other)?;
        assert!(refused(&dir));
        assert!(fs::read(&old)? == other);
        assert!(fs::read(key(&dir))? == secret);
        Ok(())
    }

    #[test]
    fn lost_custody_is_refused_and_never_recreated() -> TestResult {
        let Published { _home, dir, .. } = published()?;
        assert!(backup_now(&dir)?);
        let slot = custody_slot(&dir);
        let floor = slot.join("floor.v3");
        let current = fs::read(&floor)?;
        fs::remove_file(&floor)?;
        assert!(refused(&dir));
        assert!(!floor.exists());
        write_private(&floor, &current)?;
        assert!(!backup_now(&dir)?);

        fs::remove_dir_all(&slot)?;
        assert_eq!(backup_now(&dir), Err(FLOORLESS.into()));
        assert!(refused(&dir));
        fs::remove_file(key(&dir))?;
        assert!(refused(&dir));
        assert!(!key(&dir).exists());
        assert!(!slot.exists());
        Ok(())
    }

    #[test]
    fn changed_or_malformed_listener_authority_is_refused() -> TestResult {
        let Published {
            _home,
            dir,
            pin,
            key: secret,
        } = published()?;
        let policy = dir.with_file_name(POLICY);
        let original = fs::read(&policy)?;
        write_policy(&dir, "07")?;
        assert!(refused(&dir));
        assert!(!custody(&dir).exists());
        write_private(&policy, &original)?;
        assert!(backup_now(&dir)?);

        write_policy(&dir, &"08".repeat(32))?;
        assert!(refused(&dir));
        let node = String::from_utf8(original.clone())?.replace("fixture-workspace", "other-node");
        write_private(&policy, node.as_bytes())?;
        assert!(refused(&dir));
        for malformed in [
            "listener_node = \"fixture-workspace\"\n",
            "listener_node = \" \"\nlistener_fingerprint_hex = \"\"\n",
            "not a policy",
        ] {
            write_private(&policy, malformed.as_bytes())?;
            assert_eq!(expected_locator(&dir), Err(UNTRUSTED.into()));
            assert!(refused(&dir));
        }
        fs::remove_file(key(&dir))?;
        write_policy(&dir, &"08".repeat(32))?;
        assert!(refused(&dir));
        assert!(!key(&dir).exists());
        write_private(&policy, &original)?;
        assert!(restore_if_missing(&dir)?);
        assert!(fs::read(key(&dir))? == secret);
        assert_eq!(expected_locator(&dir)?, Some(pin));
        Ok(())
    }
}
