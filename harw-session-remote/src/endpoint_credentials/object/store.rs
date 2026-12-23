//! Private staging of sealed objects at the producer and at a recipient.
//!
//! The directory holds only ciphertext, signed manifests and done markers. The
//! seed, the file name, the plaintext and its digest never reach it.

use std::{
    cell::Cell,
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File},
    io,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, open_dir_nofollow, write_atomic_at_checked,
};
use harw_protocol::e2ee::object::{
    MAX_SEALED_OBJECT_MANIFEST_BYTES, SEALED_OBJECT_CHUNK_BYTES, SEALED_OBJECT_TAG_BYTES,
    SealedObjectHeader, SealedObjectManifest,
};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{AuthenticatedSealedObject, SealedObject, matches_chunk};
use crate::endpoint_credentials::{
    SealedDeliveryError as Error, SealedRecipientKey,
    replay::{LOCK, PrivateDirectory, check_dir},
};

const STEM_DOMAIN: &[u8] = b"harw:sealed-object:store:v1\0";
const STEM_LEN: usize = 64;
const MANIFEST: &str = "manifest";
const DONE: &str = "done";
const MAX_STAGED: usize = 8;
const MAX_DONE: usize = 128;
const MAX_DONE_BYTES: u64 = 512;
const MAX_MANIFEST_BYTES: u64 = MAX_SEALED_OBJECT_MANIFEST_BYTES as u64;
const MAX_CHUNK_BYTES: u64 = SEALED_OBJECT_CHUNK_BYTES as u64 + SEALED_OBJECT_TAG_BYTES as u64;

/// Staging directory of one grant and one side, either producer or recipient.
/// Every method holds the directory lock, so a parallel call gets `Conflict`.
///
/// Expired and refused objects are removed here. A file that was already
/// published is outside this store and cannot be recalled.
pub struct SealedObjectStore {
    files: PrivateDirectory,
}

/// A completely verified file. `name` is untrusted display text from the
/// producer and never part of `path`. `Debug` is omitted because both fields
/// describe the content.
pub struct PublishedObject {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u32,
}

/// Blocks a second publication until the manifest itself has expired.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Done {
    manifest: ContentDigest,
    expires_at_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Manifest,
    Chunk,
    Done,
}

struct Entry {
    stem: String,
    name: String,
    kind: Kind,
}

impl SealedObjectStore {
    /// Create the directory of a new grant. An existing one is refused.
    pub fn provision(root: &Path) -> Result<Self, Error> {
        Self::created(PrivateDirectory::create(root)?)
    }

    pub fn reopen(root: &Path) -> Result<Self, Error> {
        let files = PrivateDirectory::open(root)?;
        drop(files.lock()?);
        Ok(Self { files })
    }

    /// Reopen the directory of a current grant, or create it on first use. An
    /// empty directory is a first use that stopped before its lock file. One
    /// with content but no lock file is not a store and stays untouched.
    pub fn open_or_provision(root: &Path) -> Result<Self, Error> {
        let has_content = fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_some());
        if has_content && root.join(LOCK).symlink_metadata().is_err() {
            return Err(Error::Storage);
        }
        Self::created(PrivateDirectory::open_or_create_unpublished(root)?)
    }

    fn created((files, parent): (PrivateDirectory, File)) -> Result<Self, Error> {
        drop(files.lock()?);
        parent.sync_all().map_err(|_| Error::Uncertain)?;
        Ok(Self { files })
    }

    /// Producer: keep the complete ciphertext before anything is sent. The
    /// manifest is written last, so chunks without one were never released.
    /// An existing manifest is never replaced: `Duplicate` means these exact
    /// bytes are already retained, `Conflict` means other bytes are. Chunks
    /// that an interrupted call left without a manifest are removed first.
    pub fn retain(&self, object: &SealedObject) -> Result<(), Error> {
        let manifest =
            SealedObjectManifest::decode(object.manifest()).map_err(|_| Error::Conflict)?;
        let count = manifest.header().chunk_count();
        if u32::try_from(object.chunks().len()).ok() != Some(count)
            || !(0..)
                .zip(object.chunks())
                .all(|(index, chunk)| matches_chunk(&manifest, index, chunk))
        {
            return Err(Error::Conflict);
        }
        let _lock = self.files.lock()?;
        let stem = stem_of(manifest.header());
        if let Some(existing) = self.manifest(&stem)? {
            if existing != object.manifest() {
                return Err(Error::Conflict);
            }
            self.files.sync()?;
            return Err(Error::Duplicate);
        }
        self.remove_unlisted()?;
        self.require_room()?;
        for (index, chunk) in (0..).zip(object.chunks()) {
            self.files
                .write(&chunk_name(&stem, index), chunk, MAX_CHUNK_BYTES)?;
        }
        self.files.write(
            &file_name(&stem, MANIFEST),
            object.manifest(),
            MAX_MANIFEST_BYTES,
        )
    }

    /// Producer: the identical signed bytes for a first send or a resend.
    pub fn retained_manifest(
        &self,
        sender: ContentDigest,
        object_id: &[u8; 16],
        version: u64,
    ) -> Result<Option<Vec<u8>>, Error> {
        let _lock = self.files.lock()?;
        let manifest = self.manifest(&stem(sender.as_bytes(), object_id, version))?;
        if manifest.is_some() {
            // An earlier write may have ended without a confirmed sync.
            self.files.sync()?;
        }
        Ok(manifest)
    }

    /// Producer: the identical ciphertext of one chunk.
    pub fn retained_chunk(
        &self,
        sender: ContentDigest,
        object_id: &[u8; 16],
        version: u64,
        index: u32,
    ) -> Result<Vec<u8>, Error> {
        let _lock = self.files.lock()?;
        let stem = stem(sender.as_bytes(), object_id, version);
        let wire = self.manifest(&stem)?.ok_or(Error::Sequence)?;
        let manifest = SealedObjectManifest::decode(&wire).map_err(|_| Error::Storage)?;
        if index >= manifest.header().chunk_count() {
            return Err(Error::Sequence);
        }
        let chunk = self
            .files
            .read(&chunk_name(&stem, index), MAX_CHUNK_BYTES)?;
        if !matches_chunk(&manifest, index, &chunk) {
            return Err(Error::Storage);
        }
        Ok(chunk)
    }

    /// Recipient: accept an authenticated manifest before any of its chunks.
    /// The same bytes again are fine. A finished object gives `Duplicate`.
    pub fn stage_manifest(&self, object: &AuthenticatedSealedObject<'_>) -> Result<(), Error> {
        let _lock = self.files.lock()?;
        let stem = stem_of(object.header());
        self.require_open(&stem, object)?;
        if let Some(existing) = self.manifest(&stem)? {
            if existing != object.wire {
                return Err(Error::Conflict);
            }
            return self.files.sync();
        }
        self.require_room()?;
        self.files
            .write(&file_name(&stem, MANIFEST), object.wire, MAX_MANIFEST_BYTES)
    }

    /// Recipient: accept one chunk of exactly the signed size and digest.
    /// `Conflict` refuses only this chunk; what is staged stays unchanged.
    pub fn stage_chunk(
        &self,
        object: &AuthenticatedSealedObject<'_>,
        index: u32,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let _lock = self.files.lock()?;
        let stem = self.require_staged(object)?;
        if !object.matches_chunk(index, bytes) {
            return Err(Error::Conflict);
        }
        let name = chunk_name(&stem, index);
        if self
            .files
            .read_optional(&name, MAX_CHUNK_BYTES)?
            .is_some_and(|existing| existing == bytes)
        {
            return self.files.sync();
        }
        self.files.write(&name, bytes, MAX_CHUNK_BYTES)
    }

    /// Recipient: the chunks still needed, after checking those on disk.
    pub fn missing_chunks(
        &self,
        object: &AuthenticatedSealedObject<'_>,
    ) -> Result<Vec<u32>, Error> {
        let _lock = self.files.lock()?;
        let stem = self.require_staged(object)?;
        self.missing(&stem, object)
    }

    /// Recipient: verify the whole object and only then publish it in an
    /// existing private directory other than this one. The file is named after
    /// the digest of its verified content.
    ///
    /// `now` and `current` are asked again right before the file appears. After
    /// `Uncertain` nothing is reported as published, and a retry writes the
    /// same file. `Duplicate` from that retry means the marker had become
    /// visible after all: the file is already in `published` under the digest
    /// of its content, but its path and name are not reported again. A crash
    /// can leave a private temporary copy in `published`.
    pub fn publish(
        &self,
        object: &AuthenticatedSealedObject<'_>,
        key: &SealedRecipientKey,
        published: &Path,
        now: &dyn Fn() -> Option<u64>,
        current: &dyn Fn() -> bool,
    ) -> Result<PublishedObject, Error> {
        if !published.is_absolute() {
            return Err(Error::NotAdmitted);
        }
        let _lock = self.files.lock()?;
        let stem = self.require_staged(object)?;
        let target = File::from(open_dir_nofollow(published).map_err(|_| Error::Storage)?);
        check_dir(&target)?;
        self.files.require_other(&target)?;
        if !self.missing(&stem, object)?.is_empty() {
            return Err(Error::Sequence);
        }
        let (name, plaintext) = object.open(
            key,
            |index| self.files.read(&chunk_name(&stem, index), MAX_CHUNK_BYTES),
            now,
            current,
        )?;
        let file = ContentDigest::of(&plaintext).to_string();
        let refused = Cell::new(false);
        let outcome = write_atomic_at_checked(
            target.as_fd(),
            OsStr::new(&file),
            &plaintext,
            AtomicWriteOptions::private(),
            || {
                if object.is_live(now, current) {
                    return Ok(());
                }
                refused.set(true);
                Err(io::ErrorKind::PermissionDenied.into())
            },
        )
        .map_err(|_| {
            if refused.get() {
                Error::NotAdmitted
            } else {
                Error::Storage
            }
        })?;
        if matches!(outcome, AtomicWriteOutcome::DurabilityUncertain(_)) {
            return Err(Error::Uncertain);
        }
        let done = serde_json::to_vec(&Done {
            manifest: ContentDigest::of(object.wire),
            expires_at_ms: object.header().expires_at_ms,
        })
        .map_err(|_| Error::Uncertain)?;
        // The file is visible, so a missing marker leaves the result open.
        self.files
            .write(&file_name(&stem, DONE), &done, MAX_DONE_BYTES)
            .map_err(|_| Error::Uncertain)?;
        // The marker already ends this object. `retire_expired` removes any
        // ciphertext that stays behind here.
        let _ = self
            .entries()
            .and_then(|entries| self.remove_staged(&entries, &stem));
        Ok(PublishedObject {
            path: published.join(file),
            name,
            bytes: object.header().total_bytes,
        })
    }

    /// Both sides: remove expired and finished objects with their chunks,
    /// expired markers and leftover temporary files. Chunks without a manifest
    /// stay; the next [`Self::retain`] of a producer removes them, a recipient
    /// uses [`Self::remove_unlisted_chunks`].
    pub fn retire_expired(&self, now_ms: u64) -> Result<(), Error> {
        let _lock = self.files.lock()?;
        self.remove_temporary()?;
        let entries = self.entries()?;
        for entry in entries.iter().filter(|entry| entry.kind == Kind::Manifest) {
            let finished = entries
                .iter()
                .any(|other| other.kind == Kind::Done && other.stem == entry.stem);
            // A manifest that cannot be read back can never be used again.
            let live = self.manifest(&entry.stem)?.is_some_and(|wire| {
                SealedObjectManifest::decode(&wire)
                    .is_ok_and(|manifest| now_ms < manifest.header().expires_at_ms)
            });
            if finished || !live {
                self.remove_staged(&entries, &entry.stem)?;
            }
        }
        for entry in entries.iter().filter(|entry| entry.kind == Kind::Done) {
            if self
                .done(&entry.stem)?
                .is_some_and(|done| now_ms >= done.expires_at_ms)
            {
                self.files.remove(&entry.name)?;
            }
        }
        Ok(())
    }

    /// Recipient only: remove chunks that have no manifest. A recipient always
    /// stages the manifest first, so these are leftovers of a removed object.
    pub fn remove_unlisted_chunks(&self) -> Result<(), Error> {
        let _lock = self.files.lock()?;
        self.remove_unlisted()
    }

    /// Remove all ciphertext after a refusal or a withdrawn grant. The markers
    /// stay, so a finished object cannot return. Copies that were already
    /// published cannot be recalled.
    pub fn clear(&self) -> Result<(), Error> {
        let _lock = self.files.lock()?;
        self.remove_temporary()?;
        let entries = self.entries()?;
        for kind in [Kind::Chunk, Kind::Manifest] {
            for entry in entries.iter().filter(|entry| entry.kind == kind) {
                self.files.remove(&entry.name)?;
            }
        }
        Ok(())
    }

    // The helpers below expect the caller to hold the directory lock.

    fn manifest(&self, stem: &str) -> Result<Option<Vec<u8>>, Error> {
        self.files
            .read_optional(&file_name(stem, MANIFEST), MAX_MANIFEST_BYTES)
    }

    fn done(&self, stem: &str) -> Result<Option<Done>, Error> {
        self.files
            .read_optional(&file_name(stem, DONE), MAX_DONE_BYTES)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| Error::Storage))
            .transpose()
    }

    /// Refuse an object version that was already published.
    fn require_open(
        &self,
        stem: &str,
        object: &AuthenticatedSealedObject<'_>,
    ) -> Result<(), Error> {
        match self.done(stem)? {
            None => Ok(()),
            Some(done) if done.manifest == ContentDigest::of(object.wire) => Err(Error::Duplicate),
            Some(_) => Err(Error::Conflict),
        }
    }

    fn require_staged(&self, object: &AuthenticatedSealedObject<'_>) -> Result<String, Error> {
        let stem = stem_of(object.header());
        self.require_open(&stem, object)?;
        match self.manifest(&stem)? {
            Some(existing) if existing == object.wire => Ok(stem),
            Some(_) => Err(Error::Conflict),
            None => Err(Error::Sequence),
        }
    }

    /// Every staged object may still need a marker, so both share the limit.
    fn require_room(&self) -> Result<(), Error> {
        let entries = self.entries()?;
        let count = |kind| entries.iter().filter(|entry| entry.kind == kind).count();
        let staged = count(Kind::Manifest);
        if staged >= MAX_STAGED || staged + count(Kind::Done) >= MAX_DONE {
            return Err(Error::Capacity);
        }
        Ok(())
    }

    fn missing(
        &self,
        stem: &str,
        object: &AuthenticatedSealedObject<'_>,
    ) -> Result<Vec<u32>, Error> {
        let mut missing = Vec::new();
        for index in 0..object.header().chunk_count() {
            if !self
                .files
                .read_optional(&chunk_name(stem, index), MAX_CHUNK_BYTES)?
                .is_some_and(|chunk| object.matches_chunk(index, &chunk))
            {
                missing.push(index);
            }
        }
        Ok(missing)
    }

    fn entries(&self) -> Result<Vec<Entry>, Error> {
        Ok(self
            .files
            .names()?
            .iter()
            .filter_map(|name| Entry::parse(name.to_str()?))
            .collect())
    }

    /// Remove every chunk whose object has no manifest here.
    fn remove_unlisted(&self) -> Result<(), Error> {
        let entries = self.entries()?;
        let listed: BTreeSet<&str> = entries
            .iter()
            .filter(|entry| entry.kind == Kind::Manifest)
            .map(|entry| entry.stem.as_str())
            .collect();
        for entry in &entries {
            if entry.kind == Kind::Chunk && !listed.contains(entry.stem.as_str()) {
                self.files.remove(&entry.name)?;
            }
        }
        Ok(())
    }

    /// Chunks first: an interrupted removal then still has its manifest.
    fn remove_staged(&self, entries: &[Entry], stem: &str) -> Result<(), Error> {
        for kind in [Kind::Chunk, Kind::Manifest] {
            for entry in entries
                .iter()
                .filter(|entry| entry.kind == kind && entry.stem == stem)
            {
                self.files.remove(&entry.name)?;
            }
        }
        Ok(())
    }

    /// All writers hold the lock, so a temporary file here has no owner left.
    fn remove_temporary(&self) -> Result<(), Error> {
        for name in self.files.names()? {
            if let Some(name) = name.to_str()
                && name.starts_with('.')
                && name.ends_with(".tmp")
            {
                self.files.remove(name)?;
            }
        }
        Ok(())
    }
}

impl Entry {
    fn parse(name: &str) -> Option<Self> {
        let (stem, suffix) = name.split_once('.')?;
        let is_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if stem.len() != STEM_LEN || !stem.bytes().all(is_hex) {
            return None;
        }
        let kind = match suffix {
            MANIFEST => Kind::Manifest,
            DONE => Kind::Done,
            index if index.len() == 5 && index.bytes().all(|byte| byte.is_ascii_digit()) => {
                Kind::Chunk
            }
            _ => return None,
        };
        Some(Self {
            stem: stem.to_owned(),
            name: name.to_owned(),
            kind,
        })
    }
}

fn stem_of(header: &SealedObjectHeader) -> String {
    stem(&header.sender_credential, &header.object_id, header.version)
}

fn stem(sender: &[u8; 32], object_id: &[u8; 16], version: u64) -> String {
    let mut bytes = Vec::from(STEM_DOMAIN);
    bytes.extend_from_slice(sender);
    bytes.extend_from_slice(object_id);
    bytes.extend_from_slice(&version.to_be_bytes());
    ContentDigest::of(&bytes).to_string()
}

fn file_name(stem: &str, suffix: &str) -> String {
    format!("{stem}.{suffix}")
}

fn chunk_name(stem: &str, index: u32) -> String {
    format!("{stem}.{index:05}")
}
