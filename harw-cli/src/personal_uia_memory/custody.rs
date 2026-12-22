//! Purpose-separated instance custody with the existing Harw V3 envelope.
//!
//! The key files are an owner-only *local* custodian. Backups must exclude the
//! key directories or protect them separately. An encrypted memory backup uses
//! its own recovery key and never contains a seed of this custodian. This does
//! not claim a hardware boundary or protection from code already running as
//! the same OS user. Opening never creates state, contacts a service or falls
//! back to another key. Only the creator of a new private key directory can
//! initialize it.
//!
//! A purpose starts with `kek`, which is generation 0. Later seeds are
//! `kek.<n>`, and the file `generation` names the current one. It moves before
//! anything is sealed under the new seed. An envelope names its generation, so
//! data under the old and the new seed opens until the old one is retired.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, read_dir_names, same_file_at, unlink_at,
    write_atomic_at_with_outcome,
};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper, SecretId, SecretRecord, envelope};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use secrecy_08::{ExposeSecret as _, SecretBox};
use zeroize::Zeroizing;

use super::storage::{open_private_child, same_identity};

const SEED: &str = "kek";
const SEED_BYTES: usize = 32;
const POINTER: &str = "generation";
// Digits of the largest generation.
const MAX_POINTER: u64 = 10;
/// First line of a recovery key file, so that a seed of this custodian is
/// never accepted as one.
const RECOVERY: &[u8] = b"harw-memory-recovery-v1\n";

type Seed = Zeroizing<[u8; SEED_BYTES]>;

fn locked() -> HostError {
    HostError::Denied(
        "Lokaler Personal-UIA-Schlüssel oder versiegelter Datensatz nicht verfügbar.".into(),
    )
}

fn no_recovery() -> HostError {
    HostError::Denied("Wiederherstellungsschlüssel nicht lesbar oder ungültig.".into())
}

fn fresh() -> Result<Seed, HostError> {
    let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
    getrandom::fill(seed.as_mut()).map_err(|_| locked())?;
    Ok(seed)
}

fn seed_name(generation: u32) -> String {
    if generation == 0 {
        SEED.to_owned()
    } else {
        format!("{SEED}.{generation}")
    }
}

/// One generation has exactly one spelling.
fn canonical(text: &str) -> Option<u32> {
    text.parse::<u32>()
        .ok()
        .filter(|value| value.to_string() == text)
}

/// Generation of a seed file. Any other name is none.
fn seed_generation(name: &OsStr) -> Option<u32> {
    let name = name.to_str()?;
    if name == SEED {
        return Some(0);
    }
    name.strip_prefix(SEED)?
        .strip_prefix('.')
        .and_then(canonical)
        .filter(|generation| *generation > 0)
}

/// Write a new private file and never replace one. A failed write leaves
/// nothing behind.
pub(super) fn write_new(directory: &File, name: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = open_beneath(
        directory.as_fd(),
        name,
        OpenMode::write_create_new(0o600),
    )?;
    let written = ensure_private_regular(&file)
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all())
        .and_then(|()| directory.sync_all());
    if written.is_err() {
        // The first error counts, the caller gets it either way.
        let _ = unlink_at(directory.as_fd(), name).and_then(|()| directory.sync_all());
    }
    written
}

/// The key directory of a purpose, None if it has none. Creating one also
/// writes its first seed.
fn directory(instance: &File, purpose: &str, create: bool) -> Result<Option<File>, HostError> {
    if purpose.is_empty()
        || purpose.len() > 96
        || !purpose
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(locked());
    }
    ensure_owned_directory(instance).map_err(|_| locked())?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(locked());
    }
    let name = format!(".uia-key-{purpose}");
    let created =
        create && mkdir_at(instance.as_fd(), Path::new(&name), 0o700).map_err(|_| locked())?;
    let directory = match open_private_child(instance, &name) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.map_err(|_| locked())?,
    };
    if created {
        write_new(&directory, Path::new(SEED), fresh()?.as_ref())?;
        instance.sync_all()?;
    }
    Ok(Some(directory))
}

fn existing(instance: &File, purpose: &str) -> Result<File, HostError> {
    directory(instance, purpose, false)?.ok_or_else(locked)
}

/// The directory is still the one that belongs to the purpose.
fn settled(instance: &File, purpose: &str, directory: &File) -> Result<(), HostError> {
    let live = open_private_child(instance, &format!(".uia-key-{purpose}"))?;
    if !same_identity(directory, &live)? {
        return Err(locked());
    }
    Ok(())
}

/// An owner-only file of one link, None only for a missing name.
fn entry(directory: &File, name: &str) -> Result<Option<File>, HostError> {
    let file = match open_beneath(directory.as_fd(), Path::new(name), OpenMode::read_only()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.map_err(|_| locked())?,
    };
    ensure_private_regular(&file).map_err(|_| locked())?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.mode() & 0o7777 != 0o600 {
        return Err(locked());
    }
    Ok(Some(file))
}

/// The current generation. Without a pointer it is the first one.
fn current(directory: &File) -> Result<u32, HostError> {
    let Some(mut file) = entry(directory, POINTER)? else {
        return Ok(0);
    };
    let mut text = String::new();
    (&mut file)
        .take(MAX_POINTER + 1)
        .read_to_string(&mut text)
        .map_err(|_| locked())?;
    if !same_file_at(directory.as_fd(), Path::new(POINTER), &file)? {
        return Err(locked());
    }
    canonical(&text).ok_or_else(locked)
}

/// Exactly this seed. A missing one is never replaced by another generation.
fn load(directory: &File, generation: u32) -> Result<Seed, HostError> {
    let name = seed_name(generation);
    let mut file = entry(directory, &name)?.ok_or_else(locked)?;
    if file.metadata()?.len() != SEED_BYTES as u64 {
        return Err(locked());
    }
    let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
    file.read_exact(seed.as_mut()).map_err(|_| locked())?;
    if !same_file_at(directory.as_fd(), Path::new(&name), &file)? {
        return Err(locked());
    }
    Ok(seed)
}

/// Seeds below the current one, oldest first. Unknown names and a seed whose
/// change never moved the pointer do not count.
fn older(directory: &File, current: u32) -> Result<Vec<u32>, HostError> {
    let mut older: Vec<u32> = read_dir_names(directory.as_fd())
        .map_err(|_| locked())?
        .iter()
        .filter_map(|name| seed_generation(name))
        .filter(|generation| *generation < current)
        .collect();
    older.sort_unstable();
    Ok(older)
}

fn publish(directory: &File, name: &str, bytes: &[u8]) -> Result<(), HostError> {
    let result = write_atomic_at_with_outcome(
        directory.as_fd(),
        OsStr::new(name),
        bytes,
        AtomicWriteOptions::private(),
    )
    .map_err(|_| locked())?;
    if !matches!(result, AtomicWriteOutcome::Committed) {
        return Err(locked());
    }
    Ok(())
}

/// key_id participates in the V3 wrapper AAD. Reconstruct the expected
/// identity from trusted coordinates, never from a serialized envelope.
fn expected_id(purpose: &str, scope: &[u8]) -> Result<String, HostError> {
    if scope.is_empty() {
        return Err(locked());
    }
    Ok(format!("uia-{purpose}/{}", ContentDigest::of(scope)))
}

/// The binding a value was sealed with, only for a change of its key. Whoever
/// opens the value afterwards still demands the expected identity.
fn recorded_id(purpose: &str, record: &SecretRecord) -> Result<String, HostError> {
    record
        .key_id
        .as_deref()
        .filter(|id| id.starts_with(&format!("uia-{purpose}/")))
        .map(str::to_owned)
        .ok_or_else(locked)
}

fn wrapper(
    key_id: String,
    generation: u32,
    seed: &Seed,
) -> Result<LocalHpkeDekWrapper, HostError> {
    LocalHpkeDekWrapper::new(
        key_id,
        generation,
        CryptoPolicy::default(),
        SecretBox::new(seed.to_vec().into_boxed_slice()),
    )
    .map_err(|_| locked())
}

/// Wrapper of the current generation. Only `create` can initialize a purpose.
fn newest(
    instance: &File,
    purpose: &str,
    key_id: String,
    create: bool,
) -> Result<LocalHpkeDekWrapper, HostError> {
    let directory = directory(instance, purpose, create)?.ok_or_else(locked)?;
    let generation = current(&directory)?;
    let seed = load(&directory, generation)?;
    settled(instance, purpose, &directory)?;
    wrapper(key_id, generation, &seed)
}

/// Wrapper of exactly the generation that sealed this value.
fn recorded(
    instance: &File,
    purpose: &str,
    key_id: String,
    record: &SecretRecord,
) -> Result<LocalHpkeDekWrapper, HostError> {
    let directory = existing(instance, purpose)?;
    let newest = current(&directory)?;
    let generation = record
        .key_generation
        .filter(|generation| *generation <= newest)
        .ok_or_else(locked)?;
    let seed = load(&directory, generation)?;
    settled(instance, purpose, &directory)?;
    wrapper(key_id, generation, &seed)
}

/// The caller supplies the pinned instance and a stable, purpose-specific
/// binding including its own record ID and revision. No plaintext temporary.
pub(crate) fn seal(
    instance: &File,
    purpose: &str,
    scope: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, HostError> {
    let wrapper = newest(instance, purpose, expected_id(purpose, scope)?, true)?;
    let sealed = envelope::seal_v3(&wrapper, &wrapper.policy(), SecretId::new(), plaintext)
        .map_err(|_| locked())?;
    serde_json::to_vec(&sealed).map_err(|_| locked())
}

/// The caller must enforce the ciphertext byte limit before reading from disk.
pub(crate) fn open(
    instance: &File,
    purpose: &str,
    scope: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, HostError> {
    let sealed: SecretRecord = serde_json::from_slice(ciphertext).map_err(|_| locked())?;
    let wrapper = recorded(instance, purpose, expected_id(purpose, scope)?, &sealed)?;
    let plaintext = envelope::open_v3(&wrapper, &sealed).map_err(|_| locked())?;
    Ok(Zeroizing::new(plaintext.expose_secret().to_vec()))
}

/// The seeds that a purpose has now.
pub(crate) struct Generations {
    pub(crate) current: u32,
    pub(crate) older: Vec<u32>,
}

impl Generations {
    /// Generation that a change of the key ends with. An older seed means
    /// that the last change is unfinished, so it is continued.
    pub(crate) fn next(&self) -> Result<u32, HostError> {
        if self.older.is_empty() {
            self.current.checked_add(1).ok_or_else(locked)
        } else {
            Ok(self.current)
        }
    }
}

/// None: this purpose has no key yet. Creates nothing.
pub(crate) fn generations(
    instance: &File,
    purpose: &str,
) -> Result<Option<Generations>, HostError> {
    let Some(directory) = directory(instance, purpose, false)? else {
        return Ok(None);
    };
    let current = current(&directory)?;
    let older = older(&directory, current)?;
    settled(instance, purpose, &directory)?;
    Ok(Some(Generations { current, older }))
}

/// Create the next seed and move the pointer. An unfinished change is
/// continued and never stacked. Everything sealed before still opens.
pub(crate) fn advance(instance: &File, purpose: &str) -> Result<u32, HostError> {
    let directory = existing(instance, purpose)?;
    let generation = current(&directory)?;
    // A lost key cannot be replaced by a new one.
    load(&directory, generation)?;
    if !older(&directory, generation)?.is_empty() {
        return Ok(generation);
    }
    let next = generation.checked_add(1).ok_or_else(locked)?;
    let name = seed_name(next);
    // A seed that exists may already be in use. It is never overwritten.
    if entry(&directory, &name)?.is_none() {
        publish(&directory, &name, fresh()?.as_ref())?;
    }
    load(&directory, next)?;
    publish(&directory, POINTER, next.to_string().as_bytes())?;
    if current(&directory)? != next {
        return Err(locked());
    }
    settled(instance, purpose, &directory)?;
    Ok(next)
}

/// Remove every seed below the current one. The caller has proved that
/// nothing uses them any more.
pub(crate) fn retire(instance: &File, purpose: &str) -> Result<(), HostError> {
    let directory = existing(instance, purpose)?;
    let generation = current(&directory)?;
    load(&directory, generation)?;
    settled(instance, purpose, &directory)?;
    for old in older(&directory, generation)? {
        unlink_at(directory.as_fd(), Path::new(&seed_name(old))).map_err(|_| locked())?;
    }
    directory.sync_all()?;
    Ok(())
}

/// The same value with the same binding under the current generation.
pub(crate) fn renew(
    instance: &File,
    purpose: &str,
    record: &SecretRecord,
) -> Result<SecretRecord, HostError> {
    let key_id = recorded_id(purpose, record)?;
    let old = recorded(instance, purpose, key_id.clone(), record)?;
    let new = newest(instance, purpose, key_id, false)?;
    envelope::rewrap_v3(&old, record, &new).map_err(|_| locked())
}

/// The same value with the same binding under the recovery key.
pub(crate) fn export(
    instance: &File,
    purpose: &str,
    record: &SecretRecord,
    key: &RecoveryKey,
) -> Result<SecretRecord, HostError> {
    let key_id = recorded_id(purpose, record)?;
    let old = recorded(instance, purpose, key_id.clone(), record)?;
    envelope::rewrap_v3(&old, record, &key.wrapper(key_id)?).map_err(|_| locked())
}

/// The reverse of `export`. Like `seal` it may create the key directory of a
/// purpose that has none.
pub(crate) fn import(
    instance: &File,
    purpose: &str,
    record: &SecretRecord,
    key: &RecoveryKey,
) -> Result<SecretRecord, HostError> {
    let key_id = recorded_id(purpose, record)?;
    let old = key.wrapper(key_id.clone())?;
    let new = newest(instance, purpose, key_id, true)?;
    envelope::rewrap_v3(&old, record, &new).map_err(|_| locked())
}

/// Key of an encrypted backup. The operator keeps its file apart from both
/// the backup and the home. Deliberately without `Debug` and `Clone`.
pub(crate) struct RecoveryKey(Seed);

impl RecoveryKey {
    /// Write a new key file. An existing file is never replaced.
    pub(crate) fn create(directory: &File, name: &Path) -> Result<(), HostError> {
        let seed = fresh()?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(RECOVERY.len() + SEED_BYTES));
        bytes.extend_from_slice(RECOVERY);
        bytes.extend_from_slice(seed.as_slice());
        write_new(directory, name, &bytes).map_err(|_| {
            HostError::Storage(
                "Wiederherstellungsschlüssel konnte nicht neu geschrieben werden.".into(),
            )
        })
    }

    pub(crate) fn load(directory: &File, name: &Path) -> Result<Self, HostError> {
        let mut file = open_beneath(directory.as_fd(), name, OpenMode::read_only())
            .map_err(|_| no_recovery())?;
        ensure_private_regular(&file).map_err(|_| no_recovery())?;
        let meta = file.metadata()?;
        if meta.nlink() != 1 || meta.len() != (RECOVERY.len() + SEED_BYTES) as u64 {
            return Err(no_recovery());
        }
        let mut prefix = [0u8; RECOVERY.len()];
        let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
        file.read_exact(&mut prefix)
            .and_then(|()| file.read_exact(seed.as_mut()))
            .map_err(|_| no_recovery())?;
        if prefix.as_slice() != RECOVERY || !same_file_at(directory.as_fd(), name, &file)? {
            return Err(no_recovery());
        }
        Ok(Self(seed))
    }

    fn wrapper(&self, key_id: String) -> Result<LocalHpkeDekWrapper, HostError> {
        wrapper(key_id, 0, &self.0)
    }

    pub(crate) fn seal(
        &self,
        purpose: &str,
        scope: &[u8],
        plaintext: &[u8],
    ) -> Result<SecretRecord, HostError> {
        let wrapper = self.wrapper(expected_id(purpose, scope)?)?;
        envelope::seal_v3(&wrapper, &wrapper.policy(), SecretId::new(), plaintext)
            .map_err(|_| locked())
    }

    pub(crate) fn open(
        &self,
        purpose: &str,
        scope: &[u8],
        record: &SecretRecord,
    ) -> Result<Zeroizing<Vec<u8>>, HostError> {
        let wrapper = self.wrapper(expected_id(purpose, scope)?)?;
        let plaintext = envelope::open_v3(&wrapper, record).map_err(|_| locked())?;
        Ok(Zeroizing::new(plaintext.expose_secret().to_vec()))
    }

    /// Authenticate a nested value under its own recorded binding.
    pub(crate) fn check(&self, purpose: &str, record: &SecretRecord) -> Result<(), HostError> {
        let wrapper = self.wrapper(recorded_id(purpose, record)?)?;
        envelope::open_v3(&wrapper, record).map_err(|_| locked())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::*;
    use crate::{
        personal_uia_provision::open_private,
        test_support::{TestResult, ctx},
    };

    #[test]
    fn custody_fences_purpose_scope_key_loss_and_hardlinks() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("instance"))?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))
            .map_err(ctx("owner mode"))?;
        let instance = open_private(root.path()).map_err(ctx("instance handle"))?;
        let body = b"private synthetic memory";
        let scope = b"owner / instance / source / record / 7";
        let sealed = seal(&instance, "memory", scope, body).map_err(ctx("seal"))?;
        assert!(!sealed.windows(body.len()).any(|part| part == body));
        assert_eq!(
            open(&instance, "memory", scope, &sealed)
                .map_err(ctx("open"))?
                .as_slice(),
            body
        );
        assert!(open(&instance, "memory", b"another revision", &sealed).is_err());
        assert!(open(&instance, "other", scope, &sealed).is_err());
        assert!(!root.path().join(".uia-key-other").exists());
        assert!(seal(&instance, "../other", scope, body).is_err());

        let mut modified: SecretRecord = serde_json::from_slice(&sealed).map_err(ctx("record"))?;
        modified.ciphertext[0] ^= 1;
        let modified = serde_json::to_vec(&modified).map_err(ctx("encode"))?;
        assert!(open(&instance, "memory", scope, &modified).is_err());
        let path = root.path().join(".uia-key-memory/kek");
        let alias = root.path().join("alias");
        fs::hard_link(&path, &alias).map_err(ctx("hard link"))?;
        assert!(open(&instance, "memory", scope, &sealed).is_err());
        fs::remove_file(alias).map_err(ctx("remove link"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))
            .map_err(ctx("permissions"))?;
        assert!(open(&instance, "memory", scope, &sealed).is_err());
        fs::remove_file(&path).map_err(ctx("lost key"))?;
        assert!(open(&instance, "memory", scope, &sealed).is_err());
        assert!(seal(&instance, "memory", scope, body).is_err());
        assert!(!path.exists());
        Ok(())
    }

    fn instance() -> TestResult<(tempfile::TempDir, File)> {
        let root = tempfile::tempdir().map_err(ctx("instance"))?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))
            .map_err(ctx("owner mode"))?;
        let instance = open_private(root.path()).map_err(ctx("instance handle"))?;
        Ok((root, instance))
    }

    fn generation(sealed: &[u8]) -> TestResult<Option<u32>> {
        let record: SecretRecord = serde_json::from_slice(sealed).map_err(ctx("record"))?;
        Ok(record.key_generation)
    }

    #[test]
    fn a_key_change_keeps_old_values_readable_until_it_is_finished() -> TestResult {
        let (root, instance) = instance()?;
        let (scope, body) = (b"record / 1", b"synthetic");
        let old = seal(&instance, "memory", scope, body).map_err(ctx("old"))?;
        let other = seal(&instance, "other", scope, body).map_err(ctx("other"))?;
        assert_eq!(generation(&old)?, Some(0));
        assert!(advance(&instance, "absent").is_err());
        assert!(!root.path().join(".uia-key-absent").exists());

        assert_eq!(advance(&instance, "memory").map_err(ctx("advance"))?, 1);
        // Interrupted here, the same change is continued and never stacked.
        assert_eq!(advance(&instance, "memory").map_err(ctx("again"))?, 1);
        let keys = generations(&instance, "memory")
            .map_err(ctx("generations"))?
            .ok_or_else(locked)
            .map_err(ctx("key"))?;
        assert_eq!((keys.current, keys.older.as_slice()), (1, [0].as_slice()));
        assert_eq!(keys.next().map_err(ctx("next"))?, 1);
        let read = |bytes: &[u8]| open(&instance, "memory", scope, bytes);
        assert_eq!(read(&old).map_err(ctx("open old"))?.as_slice(), body);
        let new = seal(&instance, "memory", scope, body).map_err(ctx("new"))?;
        assert_eq!(generation(&new)?, Some(1));
        let record: SecretRecord = serde_json::from_slice(&old).map_err(ctx("record"))?;
        let renewed = renew(&instance, "memory", &record).map_err(ctx("renew"))?;
        assert_eq!(renewed.ciphertext, record.ciphertext);
        assert!(renew(&instance, "other", &record).is_err());
        let renewed = serde_json::to_vec(&renewed).map_err(ctx("encode"))?;

        retire(&instance, "memory").map_err(ctx("retire"))?;
        assert!(!root.path().join(".uia-key-memory/kek").exists());
        assert!(read(&old).is_err());
        for bytes in [&new, &renewed] {
            assert_eq!(read(bytes).map_err(ctx("open new"))?.as_slice(), body);
        }
        // Another purpose never notices any of this.
        let names = read_dir_names(
            open_private_child(&instance, ".uia-key-other")
                .map_err(ctx("other directory"))?
                .as_fd(),
        )
        .map_err(ctx("names"))?;
        assert_eq!(names, [SEED]);
        assert!(open(&instance, "other", scope, &other).is_ok());
        assert_eq!(advance(&instance, "memory").map_err(ctx("second"))?, 2);
        Ok(())
    }

    #[test]
    fn a_seed_without_pointer_is_reused_and_a_damaged_pointer_is_refused() -> TestResult {
        let (root, instance) = instance()?;
        let scope = b"record / 1";
        let old = seal(&instance, "memory", scope, b"synthetic").map_err(ctx("old"))?;
        let keys = root.path().join(".uia-key-memory");
        advance(&instance, "memory").map_err(ctx("advance"))?;
        let new = seal(&instance, "memory", scope, b"synthetic").map_err(ctx("new"))?;
        let seed = fs::read(keys.join("kek.1")).map_err(ctx("seed"))?;

        // As if the run had stopped before the pointer moved.
        fs::remove_file(keys.join(POINTER)).map_err(ctx("pointer"))?;
        assert!(open(&instance, "memory", scope, &old).is_ok());
        assert!(open(&instance, "memory", scope, &new).is_err());
        assert_eq!(advance(&instance, "memory").map_err(ctx("continue"))?, 1);
        assert_eq!(fs::read(keys.join("kek.1")).map_err(ctx("same"))?, seed);
        assert!(open(&instance, "memory", scope, &new).is_ok());

        for damaged in ["", "01", "+1", "1\n", "4294967296", "x"] {
            fs::write(keys.join(POINTER), damaged).map_err(ctx("damage"))?;
            assert!(open(&instance, "memory", scope, &new).is_err());
            assert!(seal(&instance, "memory", scope, b"synthetic").is_err());
            assert!(advance(&instance, "memory").is_err());
        }
        // The named seed is missing. No other one takes its place.
        fs::write(keys.join(POINTER), "2").map_err(ctx("pointer"))?;
        assert!(seal(&instance, "memory", scope, b"synthetic").is_err());
        assert!(retire(&instance, "memory").is_err());
        assert!(keys.join(SEED).exists());
        Ok(())
    }

    #[test]
    fn a_recovery_key_is_no_local_seed_and_is_never_replaced() -> TestResult {
        let (root, instance) = instance()?;
        let scope = b"record / 1";
        let sealed = seal(&instance, "memory", scope, b"synthetic").map_err(ctx("seal"))?;
        let record: SecretRecord = serde_json::from_slice(&sealed).map_err(ctx("record"))?;
        let name = Path::new("recovery");
        RecoveryKey::create(&instance, name).map_err(ctx("create"))?;
        let bytes = fs::read(root.path().join(name)).map_err(ctx("key file"))?;
        assert!(RecoveryKey::create(&instance, name).is_err());
        assert_eq!(
            fs::read(root.path().join(name)).map_err(ctx("kept"))?,
            bytes
        );
        let keys =
            open_private_child(&instance, ".uia-key-memory").map_err(ctx("key directory"))?;
        assert!(RecoveryKey::load(&keys, Path::new(SEED)).is_err());

        let key = RecoveryKey::load(&instance, name).map_err(ctx("load"))?;
        let moved = export(&instance, "memory", &record, &key).map_err(ctx("export"))?;
        assert!(export(&instance, "other", &record, &key).is_err());
        key.check("memory", &moved).map_err(ctx("check"))?;
        assert!(key.check("memory", &record).is_err());
        let plain = key.open("memory", scope, &moved).map_err(ctx("open"))?;
        assert_eq!(plain.as_slice(), b"synthetic");

        let (_target, target) = self::instance()?;
        let back = import(&target, "memory", &moved, &key).map_err(ctx("import"))?;
        let back = serde_json::to_vec(&back).map_err(ctx("encode"))?;
        assert!(open(&target, "memory", scope, &back).is_ok());
        assert!(open(&target, "memory", b"record / 2", &back).is_err());
        Ok(())
    }
}
