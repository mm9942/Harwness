//! Sealed records and approvals of the device memory.
//!
//! The 32-byte seed lives only in the platform keystore. As soon as any file
//! exists, a missing or wrong seed locks the store; it never leads to a new
//! seed, which would orphan the files under another key.

use std::{
    fs,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper, SecretId, SecretRecord, envelope};
use secrecy_08::{ExposeSecret as _, SecretBox};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::{Zeroize as _, Zeroizing};

use super::{MemoryResult, MobileDeviceMemoryOrigin, hash_fields, turn};
use crate::{
    MobileDeviceMemoryApproval, MobileDeviceMemoryError, MobileDeviceMemoryRow,
    MobileDeviceMemorySpace,
    home::{AppHome, create_private_dir, write_private_atomic},
    secrets::PlatformKeystore,
};

pub(super) const SEED_SLOT: &str = "device-memory-v1";
const SEED_BYTES: usize = 32;
const FORMAT: u32 = 1;
const KEY_FILE: &str = "key.json";
const APPROVALS_FILE: &str = "approvals.json";
const KEY_CHECK: &[u8] = b"harw mobile device memory key check v1";
const MAX_RECORD_FILE_BYTES: u64 = 64 * 1024;
const MAX_APPROVALS_FILE_BYTES: u64 = 512 * 1024;
const MAX_TEXT_BYTES: usize = 3072;
const MAX_NAME_CHARS: usize = 60;
const MAX_APPROVALS: usize = 64;
// Every record costs a post-quantum unwrap, so the tests use smaller limits.
const MAX_RECORDS: usize = if cfg!(test) { 4 } else { 256 };
const MAX_TOMBSTONES: usize = if cfg!(test) { 2 } else { 768 };

/// Covers every operation of every store instance of the process.
static STORE_LOCK: Mutex<()> = Mutex::new(());

type Seed = Zeroizing<[u8; SEED_BYTES]>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedFile {
    v: u32,
    revision: u64,
    sealed: SecretRecord,
}

/// Sealed content of a record. No `Debug`: it holds the text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    updated_at_ms: i64,
    /// `None` = forgotten.
    text: Option<String>,
    mutation_id: String,
    /// Only in a copy of a server entry. Every other record keeps its form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<MobileDeviceMemoryOrigin>,
}

impl Payload {
    fn new(
        text: Option<&str>,
        mutation_id: &str,
        origin: Option<MobileDeviceMemoryOrigin>,
    ) -> Self {
        Self {
            updated_at_ms: now_ms(),
            text: text.map(str::to_owned),
            mutation_id: mutation_id.to_owned(),
            origin,
        }
    }
}

impl Drop for Payload {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

struct Record {
    revision: u64,
    payload: Payload,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedApproval {
    destination: String,
    provider: String,
    model: String,
    origin: String,
    approved_at_ms: i64,
}

/// What a sealed file is. Rebuilt from its place and header when opening, never
/// from the sealed content, so a moved or renamed file does not open.
struct Binding<'a> {
    kind: &'a str,
    space: &'a str,
    id: &'a str,
    revision: u64,
}

impl<'a> Binding<'a> {
    const KEY_CHECK: Binding<'static> = Binding {
        kind: "key-check",
        space: "",
        id: "",
        revision: 1,
    };

    fn record(space: MobileDeviceMemorySpace, id: &'a str, revision: u64) -> Self {
        Self {
            kind: "record",
            space: space.key(),
            id,
            revision,
        }
    }

    fn approvals(revision: u64) -> Self {
        Self {
            kind: "approvals",
            space: "",
            id: "",
            revision,
        }
    }

    fn wrapper(&self, seed: &Seed) -> MemoryResult<LocalHpkeDekWrapper> {
        let digest = hash_fields(
            blake3::Hasher::new_derive_key("harw mobile device memory binding v1"),
            &[
                self.kind.as_bytes(),
                self.space.as_bytes(),
                self.id.as_bytes(),
                &self.revision.to_be_bytes(),
            ],
        );
        LocalHpkeDekWrapper::new(
            format!("device-memory/{}", digest.to_hex()),
            0,
            CryptoPolicy::default(),
            SecretBox::new(seed.to_vec().into_boxed_slice()),
        )
        .map_err(|_| MobileDeviceMemoryError::Locked)
    }
}

/// The store with its lock held.
pub(super) struct Store<'a> {
    home: &'a AppHome,
    dir: PathBuf,
    keystore: &'a dyn PlatformKeystore,
    _guard: MutexGuard<'static, ()>,
}

impl<'a> Store<'a> {
    pub(super) fn open(home: &'a AppHome, keystore: &'a dyn PlatformKeystore) -> Self {
        Self {
            home,
            dir: home.device_memory_dir(),
            keystore,
            _guard: STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }

    pub(super) fn home(&self) -> &AppHome {
        self.home
    }

    pub(super) fn rows(
        &self,
        space: MobileDeviceMemorySpace,
    ) -> MemoryResult<Vec<MobileDeviceMemoryRow>> {
        let Some(seed) = self.seed()? else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        for id in self.ids(space)? {
            let record = self.present(&seed, space, &id)?;
            rows.extend(row(space, &id, record));
        }
        Ok(rows)
    }

    pub(super) fn get(
        &self,
        space: MobileDeviceMemorySpace,
        id: &str,
    ) -> MemoryResult<MobileDeviceMemoryRow> {
        check_id(id)?;
        let seed = self.seed()?.ok_or(MobileDeviceMemoryError::NotFound)?;
        self.load(&seed, space, id)?
            .and_then(|record| row(space, id, record))
            .ok_or(MobileDeviceMemoryError::NotFound)
    }

    pub(super) fn create(
        &self,
        space: MobileDeviceMemorySpace,
        text: &str,
        mutation_id: &str,
        origin: Option<MobileDeviceMemoryOrigin>,
    ) -> MemoryResult<MobileDeviceMemoryRow> {
        check_text(text)?;
        check_mutation(mutation_id)?;
        let seed = self.seed_for_write()?;
        // The same call again finds the record of the first one.
        let id_key = Zeroizing::new(blake3::derive_key(
            "harw mobile device memory record id v1",
            &seed[..],
        ));
        let id = hash_fields(
            blake3::Hasher::new_keyed(&id_key),
            &[space.key().as_bytes(), mutation_id.as_bytes()],
        )
        .to_hex()[..32]
            .to_owned();
        if let Some(existing) = self.load(&seed, space, &id)? {
            return if existing.is(text, mutation_id) {
                row(space, &id, existing).ok_or(MobileDeviceMemoryError::Conflict)
            } else {
                Err(MobileDeviceMemoryError::Conflict)
            };
        }
        let ids = self.ids(space)?;
        if ids.len() >= MAX_RECORDS {
            let mut live = 0;
            for id in &ids {
                live += usize::from(self.present(&seed, space, id)?.payload.text.is_some());
            }
            if live >= MAX_RECORDS {
                return Err(MobileDeviceMemoryError::Full);
            }
        }
        let payload = Payload::new(Some(text), mutation_id, origin);
        let record = self.write_record(&seed, space, &id, 1, payload)?;
        row(space, &id, record).ok_or(MobileDeviceMemoryError::Storage)
    }

    pub(super) fn update(
        &self,
        space: MobileDeviceMemorySpace,
        id: &str,
        expected: u64,
        text: &str,
        mutation_id: &str,
    ) -> MemoryResult<MobileDeviceMemoryRow> {
        check_id(id)?;
        check_text(text)?;
        check_mutation(mutation_id)?;
        let seed = self.seed()?.ok_or(MobileDeviceMemoryError::NotFound)?;
        let current = self
            .load(&seed, space, id)?
            .filter(|record| record.payload.text.is_some())
            .ok_or(MobileDeviceMemoryError::NotFound)?;
        let next = expected
            .checked_add(1)
            .ok_or(MobileDeviceMemoryError::Conflict)?;
        if current.revision == next && current.is(text, mutation_id) {
            return row(space, id, current).ok_or(MobileDeviceMemoryError::NotFound);
        }
        if current.revision != expected {
            return Err(MobileDeviceMemoryError::Conflict);
        }
        // An edited text is no longer the copy of a server entry.
        let payload = Payload::new(Some(text), mutation_id, None);
        let record = self.write_record(&seed, space, id, next, payload)?;
        turn::forget_record(space, id);
        row(space, id, record).ok_or(MobileDeviceMemoryError::Storage)
    }

    pub(super) fn forget(
        &self,
        space: MobileDeviceMemorySpace,
        id: &str,
        expected: u64,
        mutation_id: &str,
    ) -> MemoryResult<()> {
        check_id(id)?;
        check_mutation(mutation_id)?;
        let seed = self.seed()?.ok_or(MobileDeviceMemoryError::NotFound)?;
        let current = self
            .load(&seed, space, id)?
            .ok_or(MobileDeviceMemoryError::NotFound)?;
        if current.payload.text.is_none() {
            return if current.payload.mutation_id == mutation_id {
                Ok(())
            } else {
                Err(MobileDeviceMemoryError::NotFound)
            };
        }
        if current.revision != expected {
            return Err(MobileDeviceMemoryError::Conflict);
        }
        let next = expected
            .checked_add(1)
            .ok_or(MobileDeviceMemoryError::Conflict)?;
        let payload = Payload::new(None, mutation_id, None);
        self.write_record(&seed, space, id, next, payload)?;
        turn::forget_record(space, id);
        // The record is gone either way; the next forget prunes again.
        let _ = self.prune_tombstones(&seed, space, id);
        Ok(())
    }

    pub(super) fn approved(&self, destination: &str) -> MemoryResult<bool> {
        let Some(seed) = self.seed()? else {
            return Ok(false);
        };
        Ok(self
            .load_approvals(&seed)?
            .1
            .iter()
            .any(|saved| saved.destination == destination))
    }

    pub(super) fn approvals(&self) -> MemoryResult<Vec<MobileDeviceMemoryApproval>> {
        let Some(seed) = self.seed()? else {
            return Ok(Vec::new());
        };
        let (_, mut saved) = self.load_approvals(&seed)?;
        saved.sort_by(|a, b| b.approved_at_ms.cmp(&a.approved_at_ms));
        Ok(saved
            .into_iter()
            .map(|saved| MobileDeviceMemoryApproval {
                destination: saved.destination,
                provider: saved.provider,
                model: saved.model,
                origin: saved.origin,
                approved_at_ms: saved.approved_at_ms,
            })
            .collect())
    }

    /// The caller compared `resolved` with what the owner was shown.
    pub(super) fn approve(&self, resolved: &turn::Resolved) -> MemoryResult<()> {
        let seed = self.seed_for_write()?;
        let (revision, mut saved) = self.load_approvals(&seed)?;
        if saved
            .iter()
            .any(|saved| saved.destination == resolved.digest)
        {
            return Ok(());
        }
        if saved.len() >= MAX_APPROVALS {
            return Err(MobileDeviceMemoryError::Full);
        }
        saved.push(SavedApproval {
            destination: resolved.digest.clone(),
            provider: resolved.provider.clone(),
            model: resolved.model.clone(),
            origin: resolved.origin.clone(),
            approved_at_ms: now_ms(),
        });
        self.write_approvals(&seed, revision, &saved)
    }

    pub(super) fn revoke(&self, destination: &str) -> MemoryResult<()> {
        // First, so that a failing disk cannot keep an armed message.
        turn::revoke(destination);
        let Some(seed) = self.seed()? else {
            return Ok(());
        };
        let (revision, mut saved) = self.load_approvals(&seed)?;
        let before = saved.len();
        saved.retain(|saved| saved.destination != destination);
        if saved.len() == before {
            return Ok(());
        }
        self.write_approvals(&seed, revision, &saved)
    }

    /// The seed for reading; `None` = nothing was ever stored.
    fn seed(&self) -> MemoryResult<Option<Seed>> {
        let sample = self.sample()?;
        if sample.is_none()
            && !self
                .keystore
                .contains(SEED_SLOT.to_owned())
                .map_err(|_| MobileDeviceMemoryError::Locked)?
        {
            return Ok(None);
        }
        let seed = self.unwrap_seed()?;
        match sample {
            None => {}
            Some(Sample::KeyCheck) => {
                let file = self
                    .read(&self.dir.join(KEY_FILE), MAX_RECORD_FILE_BYTES)?
                    .ok_or(MobileDeviceMemoryError::Storage)?;
                if file.revision != Binding::KEY_CHECK.revision
                    || unseal(&seed, &Binding::KEY_CHECK, &file.sealed)?.as_slice() != KEY_CHECK
                {
                    return Err(MobileDeviceMemoryError::Locked);
                }
            }
            // Without the check file any data file still proves the seed.
            Some(Sample::Approvals) => {
                self.load_approvals(&seed)?;
            }
            Some(Sample::Record(space, id)) => {
                self.present(&seed, space, &id)?;
            }
        }
        Ok(Some(seed))
    }

    /// The seed for the first file as well. Creates one only when neither data
    /// nor a slot exists.
    fn seed_for_write(&self) -> MemoryResult<Seed> {
        let seed = match self.seed()? {
            Some(seed) => seed,
            None => {
                let mut seed = Zeroizing::new([0_u8; SEED_BYTES]);
                aws_lc_rs::rand::fill(seed.as_mut())
                    .map_err(|_| MobileDeviceMemoryError::Storage)?;
                self.keystore
                    .wrap(SEED_SLOT.to_owned(), seed.to_vec())
                    .map_err(|_| MobileDeviceMemoryError::Locked)?;
                if self.unwrap_seed()? != seed {
                    return Err(MobileDeviceMemoryError::Locked);
                }
                seed
            }
        };
        let key = self.dir.join(KEY_FILE);
        if self.read(&key, MAX_RECORD_FILE_BYTES)?.is_none() {
            self.write(
                &key,
                &seed,
                &Binding::KEY_CHECK,
                KEY_CHECK,
                MAX_RECORD_FILE_BYTES,
            )?;
        }
        Ok(seed)
    }

    fn unwrap_seed(&self) -> MemoryResult<Seed> {
        let bytes = Zeroizing::new(
            self.keystore
                .unwrap(SEED_SLOT.to_owned())
                .map_err(|_| MobileDeviceMemoryError::Locked)?,
        );
        if bytes.len() != SEED_BYTES {
            return Err(MobileDeviceMemoryError::Locked);
        }
        let mut seed = Zeroizing::new([0_u8; SEED_BYTES]);
        seed.copy_from_slice(&bytes);
        Ok(seed)
    }

    /// The file that proves the seed; `None` = no data at all.
    fn sample(&self) -> MemoryResult<Option<Sample>> {
        if exists(&self.dir.join(KEY_FILE))? {
            return Ok(Some(Sample::KeyCheck));
        }
        if exists(&self.dir.join(APPROVALS_FILE))? {
            return Ok(Some(Sample::Approvals));
        }
        for space in MobileDeviceMemorySpace::ALL {
            if let Some(id) = self.ids(space)?.into_iter().next() {
                return Ok(Some(Sample::Record(space, id)));
            }
        }
        Ok(None)
    }

    fn record_path(&self, space: MobileDeviceMemorySpace, id: &str) -> PathBuf {
        self.dir.join(space.key()).join(format!("{id}.json"))
    }

    /// Record ids of a space, tombstones included. Other names are not ours.
    fn ids(&self, space: MobileDeviceMemorySpace) -> MemoryResult<Vec<String>> {
        let entries = match fs::read_dir(self.dir.join(space.key())) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(MobileDeviceMemoryError::Storage),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| MobileDeviceMemoryError::Storage)?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| check_id(id).is_ok())
            {
                ids.push(id.to_owned());
            }
        }
        Ok(ids)
    }

    fn load(
        &self,
        seed: &Seed,
        space: MobileDeviceMemorySpace,
        id: &str,
    ) -> MemoryResult<Option<Record>> {
        let Some(file) = self.read(&self.record_path(space, id), MAX_RECORD_FILE_BYTES)? else {
            return Ok(None);
        };
        let payload: Payload = open(
            seed,
            &Binding::record(space, id, file.revision),
            &file.sealed,
        )?;
        Ok(Some(Record {
            revision: file.revision,
            payload,
        }))
    }

    /// A record whose file was just listed.
    fn present(
        &self,
        seed: &Seed,
        space: MobileDeviceMemorySpace,
        id: &str,
    ) -> MemoryResult<Record> {
        self.load(seed, space, id)?
            .ok_or(MobileDeviceMemoryError::Storage)
    }

    fn write_record(
        &self,
        seed: &Seed,
        space: MobileDeviceMemorySpace,
        id: &str,
        revision: u64,
        payload: Payload,
    ) -> MemoryResult<Record> {
        let plain = Zeroizing::new(
            serde_json::to_vec(&payload).map_err(|_| MobileDeviceMemoryError::Storage)?,
        );
        self.write(
            &self.record_path(space, id),
            seed,
            &Binding::record(space, id, revision),
            &plain,
            MAX_RECORD_FILE_BYTES,
        )?;
        Ok(Record { revision, payload })
    }

    /// Removes the oldest tombstones above the limit, never `keep` and never a
    /// live record.
    fn prune_tombstones(
        &self,
        seed: &Seed,
        space: MobileDeviceMemorySpace,
        keep: &str,
    ) -> MemoryResult<()> {
        let ids = self.ids(space)?;
        if ids.len() <= MAX_TOMBSTONES {
            return Ok(());
        }
        let mut old = Vec::new();
        for id in ids {
            let record = self.present(seed, space, &id)?;
            if record.payload.text.is_none() && id != keep {
                old.push((record.payload.updated_at_ms, id));
            }
        }
        old.sort();
        let surplus = (old.len() + 1).saturating_sub(MAX_TOMBSTONES);
        for (_, id) in old.into_iter().take(surplus) {
            fs::remove_file(self.record_path(space, &id))
                .map_err(|_| MobileDeviceMemoryError::Storage)?;
        }
        Ok(())
    }

    /// Header revision and entries; 0 = no file yet.
    fn load_approvals(&self, seed: &Seed) -> MemoryResult<(u64, Vec<SavedApproval>)> {
        let Some(file) = self.read(&self.dir.join(APPROVALS_FILE), MAX_APPROVALS_FILE_BYTES)?
        else {
            return Ok((0, Vec::new()));
        };
        let saved = open(seed, &Binding::approvals(file.revision), &file.sealed)?;
        Ok((file.revision, saved))
    }

    fn write_approvals(
        &self,
        seed: &Seed,
        previous: u64,
        saved: &[SavedApproval],
    ) -> MemoryResult<()> {
        let revision = previous
            .checked_add(1)
            .ok_or(MobileDeviceMemoryError::Full)?;
        let plain = serde_json::to_vec(saved).map_err(|_| MobileDeviceMemoryError::Storage)?;
        self.write(
            &self.dir.join(APPROVALS_FILE),
            seed,
            &Binding::approvals(revision),
            &plain,
            MAX_APPROVALS_FILE_BYTES,
        )
    }

    /// `None` = no such file. Anything but a small, well-formed regular file
    /// is Locked, a failing disk is Storage.
    fn read(&self, path: &Path, limit: u64) -> MemoryResult<Option<SealedFile>> {
        if !exists(path)? {
            return Ok(None);
        }
        let storage = |_| MobileDeviceMemoryError::Storage;
        if !fs::symlink_metadata(path).map_err(storage)?.is_file() {
            return Err(MobileDeviceMemoryError::Locked);
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .map_err(storage)?
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(storage)?;
        if bytes.len() as u64 > limit {
            return Err(MobileDeviceMemoryError::Locked);
        }
        serde_json::from_slice::<SealedFile>(&bytes)
            .ok()
            .filter(|file| file.v == FORMAT)
            .map(Some)
            .ok_or(MobileDeviceMemoryError::Locked)
    }

    fn write(
        &self,
        path: &Path,
        seed: &Seed,
        binding: &Binding<'_>,
        plain: &[u8],
        limit: u64,
    ) -> MemoryResult<()> {
        let storage = MobileDeviceMemoryError::Storage;
        let wrapper = binding.wrapper(seed)?;
        let sealed = envelope::seal_v3(&wrapper, &wrapper.policy(), SecretId::new(), plain)
            .map_err(|_| storage)?;
        let bytes = serde_json::to_vec(&SealedFile {
            v: FORMAT,
            revision: binding.revision,
            sealed,
        })
        .map_err(|_| storage)?;
        // A larger file could never be read again.
        if bytes.len() as u64 > limit {
            return Err(MobileDeviceMemoryError::Full);
        }
        // The original errors name the path.
        create_private_dir(&self.dir).map_err(|_| storage)?;
        write_private_atomic(path, &bytes).map_err(|_| storage)
    }
}

enum Sample {
    KeyCheck,
    Approvals,
    Record(MobileDeviceMemorySpace, String),
}

impl Record {
    fn is(&self, text: &str, mutation_id: &str) -> bool {
        self.payload.mutation_id == mutation_id && self.payload.text.as_deref() == Some(text)
    }
}

/// `None` for a tombstone.
fn row(
    space: MobileDeviceMemorySpace,
    id: &str,
    mut record: Record,
) -> Option<MobileDeviceMemoryRow> {
    let text = record.payload.text.take()?;
    Some(MobileDeviceMemoryRow {
        space,
        id: id.to_owned(),
        revision: record.revision,
        updated_at_ms: record.payload.updated_at_ms,
        name: name_of(&text),
        text,
        origin: record.payload.origin.take(),
    })
}

fn name_of(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(MAX_NAME_CHARS)
        .collect()
}

fn unseal(
    seed: &Seed,
    binding: &Binding<'_>,
    sealed: &SecretRecord,
) -> MemoryResult<Zeroizing<Vec<u8>>> {
    let plain = envelope::open_v3(&binding.wrapper(seed)?, sealed)
        .map_err(|_| MobileDeviceMemoryError::Locked)?;
    Ok(Zeroizing::new(plain.expose_secret().to_vec()))
}

fn open<T: DeserializeOwned>(
    seed: &Seed,
    binding: &Binding<'_>,
    sealed: &SecretRecord,
) -> MemoryResult<T> {
    serde_json::from_slice(&unseal(seed, binding, sealed)?)
        .map_err(|_| MobileDeviceMemoryError::Locked)
}

fn exists(path: &Path) -> MemoryResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(MobileDeviceMemoryError::Storage),
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Checked before an id becomes part of a path.
fn check_id(id: &str) -> MemoryResult<()> {
    let valid = id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    valid.then_some(()).ok_or(MobileDeviceMemoryError::Invalid)
}

fn check_mutation(id: &str) -> MemoryResult<()> {
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    valid.then_some(()).ok_or(MobileDeviceMemoryError::Invalid)
}

fn check_text(text: &str) -> MemoryResult<()> {
    let valid = !text.trim().is_empty()
        && text.len() <= MAX_TEXT_BYTES
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'));
    valid.then_some(()).ok_or(MobileDeviceMemoryError::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        device_memory::test_support::{Fixture, TestResult, contains, files, pick},
        secrets::KeystoreError,
    };
    use MobileDeviceMemorySpace::{Offline, Personal};

    fn path(fixture: &Fixture, space: MobileDeviceMemorySpace, id: &str) -> PathBuf {
        fixture.data().join(space.key()).join(format!("{id}.json"))
    }

    #[test]
    fn records_round_trip_sealed_and_separate() -> TestResult {
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        // Reading an empty store creates neither a key nor a file.
        assert!(memory.list(Personal)?.is_empty() && memory.search(String::new())?.is_empty());
        assert!(memory.approvals()?.is_empty());
        assert!(fixture.keystore.stored(SEED_SLOT).is_none() && !fixture.data().exists());

        let text = "\n  Oat milk only  \nNever the sweet one";
        let first = fixture.add(Personal, text)?;
        let second = fixture.add(Offline, "Oat allergy of a friend")?;
        assert_eq!((first.revision, first.name.as_str()), (1, "Oat milk only"));
        assert!(first.updated_at_ms > 0);
        assert!(memory.get(Personal, first.id.clone())?.text == text);
        assert_eq!(
            memory.get(Offline, first.id.clone()).err(),
            Some(MobileDeviceMemoryError::NotFound)
        );
        assert_eq!(memory.list(Personal)?.len(), 1);
        assert_eq!(memory.search("OAT".into())?.len(), 2);
        let found = memory.search(" milk\tSWEET ".into())?;
        assert!(found.len() == 1 && found[0].id == first.id);
        assert!(memory.search("oat tea".into())?.is_empty());
        assert_eq!(
            memory.search("x".repeat(257)).err(),
            Some(MobileDeviceMemoryError::Invalid)
        );

        // Neither as text nor as the byte array a sealed record is stored as.
        for text in ["Oat milk only", "Oat allergy"] {
            let bytes = serde_json::to_string(text.as_bytes())?;
            for file in files(&fixture.data())? {
                let stored = fs::read(&file)?;
                assert!(!contains(&stored, text));
                assert!(!contains(&stored, bytes.trim_matches(['[', ']'])));
            }
        }
        let reopened = Fixture::reopen(&fixture.dir, &fixture.keystore)?;
        assert!(reopened.get(Offline, second.id)?.text == second.text);
        Ok(())
    }

    #[test]
    fn revisions_and_mutation_ids_make_writes_safe_to_repeat() -> TestResult {
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        let create = |text: &str| memory.save(Personal, None, 0, text.into(), "create-1".into());
        let row = create("one")?;
        let again = create("one")?;
        assert_eq!((&again.id, again.revision), (&row.id, 1));
        assert_eq!(
            create("other").err(),
            Some(MobileDeviceMemoryError::Conflict)
        );
        assert_eq!(memory.list(Personal)?.len(), 1);

        let update = |expected: u64, text: &str, mutation: &str| {
            memory.save(
                Personal,
                Some(row.id.clone()),
                expected,
                text.into(),
                mutation.into(),
            )
        };
        assert_eq!(update(1, "two", "edit-1")?.revision, 2);
        assert_eq!(update(1, "two", "edit-1")?.revision, 2);
        assert_eq!(
            update(1, "three", "edit-2").err(),
            Some(MobileDeviceMemoryError::Conflict)
        );
        assert!(memory.get(Personal, row.id.clone())?.text == "two");
        assert_eq!(create("one").err(), Some(MobileDeviceMemoryError::Conflict));

        let forget = |expected: u64, mutation: &str| {
            memory.forget(Personal, row.id.clone(), expected, mutation.into())
        };
        assert_eq!(
            forget(1, "gone-1").err(),
            Some(MobileDeviceMemoryError::Conflict)
        );
        forget(2, "gone-1")?;
        forget(2, "gone-1")?;
        assert_eq!(
            forget(3, "gone-2").err(),
            Some(MobileDeviceMemoryError::NotFound)
        );
        assert_eq!(
            update(3, "back", "edit-3").err(),
            Some(MobileDeviceMemoryError::NotFound)
        );
        assert_eq!(
            memory.get(Personal, row.id.clone()).err(),
            Some(MobileDeviceMemoryError::NotFound)
        );
        assert!(memory.list(Personal)?.is_empty());
        assert!(path(&fixture, Personal, &row.id).is_file());
        Ok(())
    }

    fn origin() -> MobileDeviceMemoryOrigin {
        MobileDeviceMemoryOrigin {
            space: "household-space".into(),
            fact: "breakfast-fact".into(),
            revision: 4,
        }
    }

    #[test]
    fn only_the_exact_personal_revision_can_leave() -> TestResult {
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        let row = fixture.add(Personal, "one")?;
        assert!(memory.transfer_source(pick(&row))?.text == "one");

        let offline = fixture.add(Offline, "never leaves")?;
        let denied = Some(MobileDeviceMemoryError::DestinationDenied);
        assert_eq!(memory.transfer_source(pick(&offline)).err(), denied);
        // Refused before the id is even looked at.
        let mut unknown = pick(&offline);
        unknown.id = "../../key".into();
        assert_eq!(memory.transfer_source(unknown).err(), denied);

        let edited = memory.save(Personal, Some(row.id.clone()), 1, "two".into(), "e".into())?;
        assert_eq!(
            memory.transfer_source(pick(&row)).err(),
            Some(MobileDeviceMemoryError::Conflict)
        );
        assert!(memory.transfer_source(pick(&edited))?.text == "two");
        memory.forget(Personal, row.id.clone(), 2, "f".into())?;
        assert_eq!(
            memory.transfer_source(pick(&edited)).err(),
            Some(MobileDeviceMemoryError::NotFound)
        );
        Ok(())
    }

    #[test]
    fn a_copy_names_its_origin_until_the_text_changes() -> TestResult {
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        let row = memory.keep_copy(Personal, "Oat milk", origin(), "copy-1")?;
        let again = memory.keep_copy(Personal, "Oat milk", origin(), "copy-1")?;
        assert_eq!((&again.id, again.revision), (&row.id, 1));
        assert!(row.origin == Some(origin()) && again.origin == Some(origin()));
        assert_eq!(memory.list(Personal)?.len(), 1);

        for name in ["household-space", "breakfast-fact"] {
            let bytes = serde_json::to_string(name.as_bytes())?;
            for file in files(&fixture.data())? {
                let stored = fs::read(&file)?;
                assert!(!contains(&stored, name));
                assert!(!contains(&stored, bytes.trim_matches(['[', ']'])));
            }
        }
        let reopened = Fixture::reopen(&fixture.dir, &fixture.keystore)?;
        assert!(reopened.get(Personal, row.id.clone())?.origin == Some(origin()));

        let second = memory.keep_copy(Personal, "Oat milk", origin(), "copy-2")?;
        assert!(second.id != row.id);
        assert_eq!(memory.list(Personal)?.len(), 2);

        let edited = memory.save(Personal, Some(row.id.clone()), 1, "Soy".into(), "e".into())?;
        assert!(edited.origin.is_none());
        assert!(memory.get(Personal, row.id)?.origin.is_none());
        assert!(fixture.add(Personal, "typed here")?.origin.is_none());
        Ok(())
    }

    #[test]
    fn a_record_without_an_origin_keeps_its_form() -> TestResult {
        let old = r#"{"updated_at_ms":5,"text":"kept","mutation_id":"m"}"#;
        let payload: Payload = serde_json::from_str(old)?;
        assert!(payload.text.as_deref() == Some("kept") && payload.origin.is_none());
        assert!(serde_json::to_string(&payload)? == old);

        let copy = serde_json::to_string(&Payload::new(Some("kept"), "m", Some(origin())))?;
        assert!(copy.contains("\"origin\""));
        assert!(serde_json::from_str::<Payload>(&copy)?.origin == Some(origin()));
        Ok(())
    }

    #[test]
    fn a_space_has_a_limit_and_tombstones_do_not_count() -> TestResult {
        let fixture = Fixture::new()?;
        let mut rows = Vec::new();
        for n in 0..MAX_RECORDS {
            rows.push(fixture.add(Personal, &format!("entry {n}"))?);
        }
        let more = || {
            fixture
                .memory
                .save(Personal, None, 0, "more".into(), "more-1".into())
        };
        assert_eq!(more().err(), Some(MobileDeviceMemoryError::Full));
        fixture.add(Offline, "another space")?;
        for row in &rows[..=MAX_TOMBSTONES] {
            fixture
                .memory
                .forget(Personal, row.id.clone(), 1, "gone".into())?;
        }
        more()?;
        let live = MAX_RECORDS - (MAX_TOMBSTONES + 1) + 1;
        assert_eq!(fixture.memory.list(Personal)?.len(), live);
        assert_eq!(
            files(&fixture.data().join("personal"))?.len(),
            live + MAX_TOMBSTONES
        );
        Ok(())
    }

    #[test]
    fn ids_and_texts_are_checked_before_anything_is_read() -> TestResult {
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        let invalid = Some(MobileDeviceMemoryError::Invalid);
        let upper = "A".repeat(32);
        for id in ["", "../../key", "key", upper.as_str()] {
            assert_eq!(memory.get(Personal, id.into()).err(), invalid);
            assert_eq!(
                memory.forget(Personal, id.into(), 1, "m".into()).err(),
                invalid
            );
            let saved = memory.save(Personal, Some(id.into()), 1, "x".into(), "m".into());
            assert_eq!(saved.err(), invalid);
        }
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        for text in ["", " \n\t ", "bell\u{7}", "line\r\n", long.as_str()] {
            let saved = memory.save(Personal, None, 0, text.into(), "m".into());
            assert_eq!(saved.err(), invalid);
        }
        let long = "m".repeat(65);
        for mutation in ["", "a b", "a/b", long.as_str()] {
            let saved = memory.save(Personal, None, 0, "x".into(), mutation.into());
            assert_eq!(saved.err(), invalid);
        }
        assert_eq!(
            memory.save(Personal, None, 1, "x".into(), "m".into()).err(),
            invalid
        );
        assert!(fixture.keystore.stored(SEED_SLOT).is_none() && !fixture.data().exists());
        // The largest text still fits its file, also when JSON escapes it.
        fixture.add(Personal, &"\"".repeat(MAX_TEXT_BYTES))?;
        Ok(())
    }

    #[test]
    fn a_lost_or_replaced_seed_locks_and_is_never_recreated() -> TestResult {
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        fixture.add(Personal, "kept")?;
        let locked = Some(MobileDeviceMemoryError::Locked);
        let assert_locked = || {
            assert_eq!(memory.list(Personal).err(), locked);
            assert_eq!(memory.list(Offline).err(), locked);
            assert_eq!(memory.search(String::new()).err(), locked);
            assert_eq!(memory.approvals().err(), locked);
            let saved = memory.save(Offline, None, 0, "new".into(), "m".into());
            assert_eq!(saved.err(), locked);
        };
        let seed = fixture.keystore.stored(SEED_SLOT).ok_or("no seed")?;
        for error in [KeystoreError::Unavailable, KeystoreError::Corrupt] {
            fixture.keystore.fail_next(error);
            assert_locked();
            fixture.keystore.clear_failure();
        }
        assert_eq!(memory.list(Personal)?.len(), 1);

        fixture.keystore.delete(SEED_SLOT.into())?;
        assert_locked();
        assert!(fixture.keystore.stored(SEED_SLOT).is_none());
        for wrong in [vec![7; SEED_BYTES], vec![7; SEED_BYTES - 1]] {
            fixture.keystore.wrap(SEED_SLOT.into(), wrong.clone())?;
            assert_locked();
            // The records alone still tell the seed is wrong.
            let key = fixture.data().join(KEY_FILE);
            let saved = fs::read(&key)?;
            fs::remove_file(&key)?;
            assert_locked();
            fs::write(&key, saved)?;
            assert_eq!(fixture.keystore.stored(SEED_SLOT), Some(wrong));
        }
        fixture.keystore.wrap(SEED_SLOT.into(), seed)?;
        assert!(memory.list(Personal)?[0].text == "kept");
        Ok(())
    }

    #[test]
    fn a_seed_without_data_is_used_after_an_interrupted_start() -> TestResult {
        let fixture = Fixture::new()?;
        let seed = vec![9; SEED_BYTES];
        fixture.keystore.wrap(SEED_SLOT.into(), seed.clone())?;
        assert!(fixture.memory.list(Personal)?.is_empty());
        fixture.add(Personal, "first")?;
        assert_eq!(fixture.keystore.stored(SEED_SLOT), Some(seed));
        assert!(fixture.data().join(KEY_FILE).is_file());
        Ok(())
    }

    #[test]
    fn a_moved_or_changed_record_locks_its_whole_space() -> TestResult {
        let locked = Some(MobileDeviceMemoryError::Locked);
        let fixture = Fixture::new()?;
        let memory = &fixture.memory;
        let row = fixture.add(Personal, "personal")?;
        fixture.add(Offline, "offline")?;
        let original = path(&fixture, Personal, &row.id);

        let copy = path(&fixture, Offline, &row.id);
        fs::copy(&original, &copy)?;
        assert_eq!(memory.list(Offline).err(), locked);
        fs::remove_file(&copy)?;
        assert_eq!(memory.list(Offline)?.len(), 1);

        let renamed = path(&fixture, Personal, &"a".repeat(32));
        fs::copy(&original, &renamed)?;
        assert_eq!(memory.list(Personal).err(), locked);
        fs::remove_file(&renamed)?;

        let saved = fs::read(&original)?;
        let mut file: serde_json::Value = serde_json::from_slice(&saved)?;
        file["revision"] = 2.into();
        for broken in [serde_json::to_vec(&file)?, b"{}".to_vec(), Vec::new()] {
            fs::write(&original, broken)?;
            assert_eq!(memory.list(Personal).err(), locked);
            assert_eq!(memory.get(Personal, row.id.clone()).err(), locked);
        }
        fs::write(&original, saved)?;
        assert_eq!(memory.list(Personal)?.len(), 1);
        Ok(())
    }
}
