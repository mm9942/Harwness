//! Dormant local enrollment anchor. The root and device proof are delivered
//! only by a future trusted Android PIN/Keystore backend; no FFI exports here.

use std::{
    fs::File,
    io::{self, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crypt_guard::{
    kem::backend::OsRng,
    pq_hpke::{
        Aead, HpkeEnvelope, Kdf, Kem, RecipientKeyPair, Suite, derive_recipient_key_pair,
        generate_recipient_seed,
    },
    sign::{SignAlgorithm, ml_dsa::MlDsa65Impl},
};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, rename_at, write_atomic_with_outcome,
};
use zeroize::Zeroizing;

use crate::{
    uia_room_handoff::{
        AuthenticatedRoomLease, DIRECT_HANDOFF_BYTES, RoomHandoffError, UiaRoomHandoff,
        VerifiedRoomEnrollment,
    },
    uia_room_store::{RoomId, RoomVault as _, open_room},
    uia_room_vault::{
        BookEntry, BookError, SealedRoomVault, UiaBook, UnwrappedMaterial, VaultError,
    },
};

const MAGIC: &[u8; 8] = b"HUAM\x01\0\0\0";
const INFO: &[u8] = b"harw/android/uia/enrollment-manifest/cgh3/v1";
const DEVICE_DOMAIN: &[u8] = b"harw/android/uia/enrollment-device-mac/v1";
const SUITE: Suite = Suite::new(Kem::MlKem1024, Kdf::Shake256, Aead::XChaCha20Poly1305);
const FINAL: &str = "enrollment-v1.cge";
const STAGING: &str = "enrollment-pending-v1.cge";
pub(crate) const ENROLLMENT_LOCK: &str = ".enrollment-lock";
const LEASE_LOCK: &str = ".session-lock";
const MAX_WIRE: usize = 8192;
const ROOM_ID_BYTES: usize = "uia-local-v1:".len() + 32;
const VERIFIER_BYTES: usize = 1952;
const PAYLOAD_BYTES: usize = ROOM_ID_BYTES + 32 + VERIFIER_BYTES;

#[derive(Debug)]
pub(crate) enum EnrollmentError {
    Io(io::ErrorKind),
    UncertainCommit,
    Scope,
    Missing,
    AlreadyProvisioned,
    Interrupted,
    Busy,
    Authentication,
    Crypto,
    Handoff(RoomHandoffError),
}
impl From<io::Error> for EnrollmentError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

struct Scope {
    vault: [u8; 16],
    generation: u64,
}

/// Already validated PIN slot output and non-exportable hardware MAC proof.
/// Private to the trusted app process. Not itself a proof verifier or JNI API.
pub(crate) struct VerifiedDeviceSecrets {
    scope: Scope,
    root: Zeroizing<[u8; 32]>,
    device_proof: Zeroizing<[u8; 32]>,
}

impl VerifiedDeviceSecrets {
    /// Expected hardware operation: HMAC-SHA256(context || PIN-unsealed root)
    /// via the exact device-bound Keystore slot. Separate purpose domain.
    pub(crate) fn device_mac_context(vault: [u8; 16], generation: u64) -> Vec<u8> {
        [DEVICE_DOMAIN, vault.as_slice(), &generation.to_be_bytes()].concat()
    }

    pub(crate) fn from_pin_unwrap(
        vault: [u8; 16],
        generation: u64,
        root: Zeroizing<[u8; 32]>,
        device_proof: Zeroizing<[u8; 32]>,
    ) -> Result<Self, EnrollmentError> {
        if vault == [0; 16]
            || generation == 0
            || generation > i64::MAX as u64
            || *root == [0; 32]
            || *device_proof == [0; 32]
            || *root == *device_proof
        {
            return Err(EnrollmentError::Scope);
        }
        Ok(Self {
            scope: Scope { vault, generation },
            root,
            device_proof,
        })
    }

    fn aad(&self) -> [u8; 32] {
        let mut aad = [0; 32];
        aad[..8].copy_from_slice(MAGIC);
        aad[8..24].copy_from_slice(&self.scope.vault);
        aad[24..].copy_from_slice(&self.scope.generation.to_be_bytes());
        aad
    }

    fn derive(&self, purpose: &'static str) -> Zeroizing<[u8; 32]> {
        let mut kdf = Zeroizing::new(blake3::Hasher::new_derive_key(purpose));
        kdf.update(&self.aad());
        kdf.update(&self.root[..]);
        kdf.update(&self.device_proof[..]);
        Zeroizing::new(*kdf.finalize().as_bytes())
    }

    #[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
    pub(crate) fn library_authority(
        &self,
        profile: [u8; 32],
    ) -> Result<crate::private_library_owner::LibraryAuthority, crate::private_library::LibraryError>
    {
        crate::private_library_owner::LibraryAuthority::new(
            profile,
            self.scope.vault,
            self.scope.generation,
            self.derive("harw android library assets recipient material v1"),
            self.derive("harw android library purposes recipient material v1"),
            self.derive("harw android library purposes authentication material v1"),
        )
    }

    fn recipient(&self) -> Result<RecipientKeyPair, EnrollmentError> {
        let seed = self.derive("harw android uia enrollment recipient v1");
        derive_recipient_key_pair(SUITE.kem(), &seed[..]).map_err(|_| EnrollmentError::Crypto)
    }

    fn authenticate_wire(&self, bytes: &[u8]) -> blake3::Hash {
        let auth = self.derive("harw android uia enrollment manifest authentication v1");
        let mut mac = Zeroizing::new(blake3::Hasher::new_keyed(&auth));
        mac.update(&self.aad());
        mac.update(bytes);
        mac.finalize()
    }
}

struct Anchor {
    room: RoomId,
    sign_seed: Zeroizing<[u8; 32]>,
    verifier: Vec<u8>,
}

pub(crate) struct EnrollmentStore {
    root: PathBuf,
    dir: File,
}

impl EnrollmentStore {
    /// Path is supplied by Android's registered app-private resolver, never
    /// by a request or from the manifest. No directory creation or migration.
    pub(crate) fn open_app_private(root: PathBuf) -> Result<Self, EnrollmentError> {
        if !root.is_absolute() {
            return Err(EnrollmentError::Scope);
        }
        let dir = Self::open_checked(&root)?;
        Ok(Self { root, dir })
    }

    fn open_checked(root: &Path) -> Result<File, EnrollmentError> {
        let dir = File::from(open_dir_nofollow(root)?);
        ensure_owned_directory(&dir)?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(EnrollmentError::Scope);
        }
        Ok(dir)
    }

    fn confirm_path(&self) -> Result<(), EnrollmentError> {
        let pinned = self.dir.metadata()?;
        let checked = Self::open_checked(&self.root)?.metadata()?;
        if (pinned.dev(), pinned.ino()) != (checked.dev(), checked.ino()) {
            return Err(EnrollmentError::Scope);
        }
        Ok(())
    }

    fn read_private(&self, name: &str) -> Result<Option<File>, EnrollmentError> {
        match open_beneath(self.dir.as_fd(), Path::new(name), OpenMode::read_only()) {
            Ok(file) => {
                Self::confirm_file(&file)?;
                Ok(Some(file))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn confirm_file(file: &File) -> Result<(), EnrollmentError> {
        ensure_private_regular(file)?;
        if file.metadata()?.nlink() != 1 {
            return Err(EnrollmentError::Scope);
        }
        Ok(())
    }

    fn try_lock(&self, name: &str, create: bool) -> Result<File, EnrollmentError> {
        let file = open_beneath(
            self.dir.as_fd(),
            Path::new(name),
            OpenMode {
                create,
                ..OpenMode::read_write()
            },
        )
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                EnrollmentError::Missing
            } else {
                error.into()
            }
        })?;
        Self::confirm_file(&file)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(EnrollmentError::Busy),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn lock(&self, create: bool) -> Result<File, EnrollmentError> {
        self.confirm_path()?;
        self.try_lock(ENROLLMENT_LOCK, create)
    }

    fn generate_manifest(
        &self,
        authority: &VerifiedDeviceSecrets,
    ) -> Result<(Vec<u8>, Anchor), EnrollmentError> {
        let room_entropy = generate_recipient_seed().map_err(|_| EnrollmentError::Crypto)?;
        let room_hash = blake3::hash(&room_entropy[..]).to_hex();
        let room = RoomId::parse(&format!("uia-local-v1:{}", &room_hash[..32]))
            .map_err(|_| EnrollmentError::Crypto)?;
        let (signing, verifier) =
            MlDsa65Impl::keypair(&mut OsRng).map_err(|_| EnrollmentError::Crypto)?;
        if signing.as_bytes().len() != 32 || verifier.as_bytes().len() != VERIFIER_BYTES {
            return Err(EnrollmentError::Crypto);
        }
        let mut seed = Zeroizing::new([0; 32]);
        seed.copy_from_slice(signing.as_bytes());
        let anchor = Anchor {
            room,
            sign_seed: seed,
            verifier: verifier.as_bytes().to_vec(),
        };
        let mut plaintext = Zeroizing::new(Vec::with_capacity(PAYLOAD_BYTES));
        plaintext.extend_from_slice(anchor.room.as_str().as_bytes());
        plaintext.extend_from_slice(&anchor.sign_seed[..]);
        plaintext.extend_from_slice(&anchor.verifier);
        let recipient = authority.recipient()?;
        let envelope = HpkeEnvelope::seal(
            SUITE,
            recipient.public_key(),
            INFO,
            &authority.aad(),
            &plaintext,
        )
        .map_err(|_| EnrollmentError::Crypto)?
        .try_to_bytes()
        .map_err(|_| EnrollmentError::Crypto)?;
        let tag = authority.authenticate_wire(&envelope);
        let wire = [MAGIC.as_slice(), tag.as_bytes(), &envelope].concat();
        if wire.len() > MAX_WIRE {
            return Err(EnrollmentError::Crypto);
        }
        Ok((wire, anchor))
    }

    fn unwrap_manifest(
        file: File,
        authority: &VerifiedDeviceSecrets,
    ) -> Result<Anchor, EnrollmentError> {
        let length =
            usize::try_from(file.metadata()?.len()).map_err(|_| EnrollmentError::Authentication)?;
        if !(41..=MAX_WIRE).contains(&length) {
            return Err(EnrollmentError::Authentication);
        }
        let mut bytes = Vec::with_capacity(length);
        file.take(MAX_WIRE as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() != length || !bytes.starts_with(MAGIC) {
            return Err(EnrollmentError::Authentication);
        }
        let expected = authority.authenticate_wire(&bytes[40..]);
        // blake3::Hash comparison is constant-time for exactly 32 bytes.
        if expected != bytes[8..40] {
            return Err(EnrollmentError::Authentication);
        }
        let env =
            HpkeEnvelope::from_bytes(&bytes[40..]).map_err(|_| EnrollmentError::Authentication)?;
        if env.suite() != SUITE {
            return Err(EnrollmentError::Authentication);
        }
        let recipient = authority.recipient()?;
        let plain = env
            .open_zeroizing(recipient.private_key(), INFO, &authority.aad())
            .map_err(|_| EnrollmentError::Authentication)?;
        if plain.len() != PAYLOAD_BYTES {
            return Err(EnrollmentError::Authentication);
        }
        let room = std::str::from_utf8(&plain[..ROOM_ID_BYTES])
            .ok()
            .and_then(|id| RoomId::parse(id).ok())
            .ok_or(EnrollmentError::Authentication)?;
        let mut sign_seed = Zeroizing::new([0; 32]);
        sign_seed.copy_from_slice(&plain[ROOM_ID_BYTES..ROOM_ID_BYTES + 32]);
        Ok(Anchor {
            room,
            sign_seed,
            verifier: plain[ROOM_ID_BYTES + 32..].to_vec(),
        })
    }

    fn write_staged(&self, wire: &[u8]) -> Result<(), EnrollmentError> {
        self.confirm_path()?;
        match write_atomic_with_outcome(
            &self.root.join(STAGING),
            wire,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => self
                .dir
                .sync_all()
                .map_err(|_| EnrollmentError::UncertainCommit),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(EnrollmentError::UncertainCommit),
        }
    }

    /// New-only, invoked after the platform authorizes explicit fresh
    /// registration. Any unrecognized/partial files prevent a second genesis.
    pub(crate) fn provision_new(
        &self,
        authority: &VerifiedDeviceSecrets,
    ) -> Result<(), EnrollmentError> {
        let _guard = self.lock(true)?;
        if self.read_private(FINAL)?.is_some() {
            return Err(EnrollmentError::AlreadyProvisioned);
        }
        if self.read_private(STAGING)?.is_some() {
            return Err(EnrollmentError::Interrupted);
        }
        for entry in std::fs::read_dir(&self.root)? {
            if entry?.file_name() != ENROLLMENT_LOCK {
                return Err(EnrollmentError::Interrupted);
            }
        }
        let (wire, anchor) = self.generate_manifest(authority)?;
        self.write_staged(&wire)?;
        let lease_lock = self.try_lock(LEASE_LOCK, true)?;
        lease_lock.sync_all()?;
        let material = UnwrappedMaterial::from_authenticated_bytes(
            authority.root.clone(),
            authority.scope.vault,
            authority.scope.generation,
            anchor.sign_seed,
            anchor.verifier,
        )
        .map_err(|error| EnrollmentError::Handoff(RoomHandoffError::Vault(error)))?;
        let store =
            SealedRoomVault::open_bound_room(self.root.clone(), anchor.room.clone(), material)
                .map_err(|error| EnrollmentError::Handoff(RoomHandoffError::Vault(error)))?;
        let genesis = open_room(&store, &anchor.room).map_err(|_| EnrollmentError::Interrupted)?;
        if genesis.revision() != 0 {
            return Err(EnrollmentError::Interrupted);
        }
        self.confirm_path()?;
        // Atomic publication only after sealed genesis and lock are durable.
        rename_at(self.dir.as_fd(), Path::new(STAGING), Path::new(FINAL))?;
        self.dir
            .sync_all()
            .map_err(|_| EnrollmentError::UncertainCommit)?;
        Ok(())
    }

    /// Existing-only. No new seed, manifest, or content writes.
    pub(crate) fn open_existing(
        &self,
        authority: VerifiedDeviceSecrets,
    ) -> Result<OpenedEnrollment, EnrollmentError> {
        let _guard = self.lock(false)?;
        if self.read_private(STAGING)?.is_some() {
            return Err(EnrollmentError::Interrupted);
        }
        let current = self.read_private(FINAL)?.ok_or(EnrollmentError::Missing)?;
        self.open_authenticated_anchor(current, &authority)
    }

    /// Dedicated, charged-PIN restart path. A staged but unpublished anchor
    /// can finish only if its exact already-written genesis is authenticated.
    /// Never generate a new anchor, room, signer or lock on this path.
    pub(crate) fn resume_enrollment(
        &self,
        authority: VerifiedDeviceSecrets,
    ) -> Result<OpenedEnrollment, EnrollmentError> {
        let _guard = self.lock(false)?;
        let final_manifest = self.read_private(FINAL)?;
        let staged = self.read_private(STAGING)?;
        match (final_manifest, staged) {
            (Some(finalized), None) => self.open_authenticated_anchor(finalized, &authority),
            (None, Some(staged)) => {
                let opened = self.open_authenticated_anchor(staged, &authority)?;
                let existing = opened
                    .lease()
                    .load(opened.room_id())
                    .map_err(EnrollmentError::Handoff)?
                    .ok_or(EnrollmentError::Interrupted)?;
                if existing.revision() != 0 {
                    return Err(EnrollmentError::Interrupted);
                }
                self.confirm_path()?;
                self.dir
                    .sync_all()
                    .map_err(|_| EnrollmentError::UncertainCommit)?;
                rename_at(self.dir.as_fd(), Path::new(STAGING), Path::new(FINAL))?;
                self.dir
                    .sync_all()
                    .map_err(|_| EnrollmentError::UncertainCommit)?;
                Ok(opened)
            }
            (None, None) => Err(EnrollmentError::Missing),
            (Some(_), Some(_)) => Err(EnrollmentError::Interrupted),
        }
    }

    fn open_authenticated_anchor(
        &self,
        manifest: File,
        authority: &VerifiedDeviceSecrets,
    ) -> Result<OpenedEnrollment, EnrollmentError> {
        let anchor = Self::unwrap_manifest(manifest, authority)?;
        let lease_lock = self.try_lock(LEASE_LOCK, false)?;
        let expected = VerifiedRoomEnrollment::from_authenticated_anchor(
            self.root.clone(),
            anchor.room.clone(),
            authority.scope.vault,
            authority.scope.generation,
            anchor.verifier,
        )
        .map_err(EnrollmentError::Handoff)?;
        let owner =
            UiaRoomHandoff::from_enrollment(Some(expected)).map_err(EnrollmentError::Handoff)?;
        let ticket = owner.reserve().map_err(EnrollmentError::Handoff)?;
        let mut frame = Zeroizing::new([0u8; DIRECT_HANDOFF_BYTES]);
        frame[0] = 1;
        frame[1..17].copy_from_slice(&authority.scope.vault);
        frame[17..25].copy_from_slice(&authority.scope.generation.to_be_bytes());
        frame[25..57].copy_from_slice(&authority.root[..]);
        frame[57..89].copy_from_slice(&anchor.sign_seed[..]);
        // Native-only path uses the same zeroizing binder without crossing JNI.
        let lease = owner
            .accept_authenticated_frame(&ticket, &mut frame[..])
            .map_err(EnrollmentError::Handoff)?;
        Ok(OpenedEnrollment {
            room: anchor.room,
            owner,
            lease,
            lock: Mutex::new(Some(lease_lock)),
            selected: Mutex::new(None),
        })
    }
}

/// The phone UIA of this unlock and its current conversation part.
/// Deliberately without `Debug`: the UIA id is a private identifier.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SelectedUiaRoom {
    pub(crate) uia_id: String,
    pub(crate) segment: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectError {
    Locked,
    Busy,
    /// Another UIA was selected in this unlock.
    AlreadySelected,
    NotSelected,
    /// The caller's part or revision is not the current one.
    Changed,
    /// The current part still admits a message, so it is not continued.
    NotFull,
    /// Something is missing or unreadable. Nothing was replaced.
    Corrupt,
    Limit,
    /// Storage failed, possibly after a commit. The same call may be retried.
    Unavailable,
}

impl From<VaultError> for SelectError {
    fn from(error: VaultError) -> Self {
        match error {
            VaultError::Locked => Self::Locked,
            VaultError::Busy => Self::Busy,
            VaultError::Corrupt | VaultError::InvalidKeyScope => Self::Corrupt,
            VaultError::Io(_) | VaultError::UncertainCommit | VaultError::Crypto => {
                Self::Unavailable
            }
        }
    }
}

impl From<BookError> for SelectError {
    fn from(error: BookError) -> Self {
        match error {
            BookError::Vault(error) => error.into(),
            BookError::Changed => Self::Changed,
            BookError::Limit => Self::Limit,
        }
    }
}

#[derive(Clone)]
struct Selection {
    uia_id: String,
    segment: u32,
    room: RoomId,
    lease: Arc<AuthenticatedRoomLease>,
    /// Part 0, which owns the book.
    first: Arc<AuthenticatedRoomLease>,
}

impl Selection {
    fn summary(&self) -> SelectedUiaRoom {
        SelectedUiaRoom {
            uia_id: self.uia_id.clone(),
            segment: self.segment,
        }
    }
}

pub(crate) struct OpenedEnrollment {
    room: RoomId,
    owner: UiaRoomHandoff,
    lease: Arc<AuthenticatedRoomLease>,
    lock: Mutex<Option<File>>,
    /// Held during file I/O. Revocation must never take it.
    selected: Mutex<Option<Selection>>,
}
impl OpenedEnrollment {
    pub(crate) fn room_id(&self) -> &RoomId {
        &self.room
    }
    pub(crate) fn lease(&self) -> Arc<AuthenticatedRoomLease> {
        Arc::clone(&self.lease)
    }
    pub(crate) fn revoke(&self) {
        drop(self.revoke_and_take_owner_lock());
    }

    /// The OS file lock is not decryption or signing authority. Keep it
    /// with the detached cancellation entry while its exact worker exits,
    /// fencing authenticated opens in other app processes too.
    pub(crate) fn revoke_and_take_owner_lock(&self) -> Option<File> {
        self.owner.revoke();
        self.lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Give this unlock to one phone UIA. The same id again returns the same
    /// selection. A first selection writes the empty part 0 and then the book;
    /// an interrupted first selection or continuation is finished. Any other
    /// gap is `Corrupt` and leaves every file unchanged.
    pub(crate) fn select_uia(&self, uia_id: &str) -> Result<SelectedUiaRoom, SelectError> {
        let mut selected = self.selection()?;
        if let Some(current) = selected.as_ref() {
            return if current.uia_id == uia_id {
                Ok(current.summary())
            } else {
                Err(SelectError::AlreadySelected)
            };
        }
        let (first_room, first) = self.part(uia_id, 0)?;
        let log = first.existing()?;
        let mut book = match (log, first.read_book()?) {
            (Some(_), Some(book)) => book,
            (None, Some(_)) => return Err(SelectError::Corrupt),
            (log, None) => {
                let has_turns = log.as_ref().is_some_and(|log| log.revision() != 0);
                if has_turns || self.part(uia_id, 1)?.1.existing()?.is_some() {
                    return Err(SelectError::Corrupt);
                }
                if log.is_none() && !first.create_sibling_room()? {
                    return Err(SelectError::Changed);
                }
                first.create_book()?
            }
        };
        // A stored book has at least one part.
        let (mut room, mut lease) = if book.segments == 1 {
            (first_room, Arc::clone(&first))
        } else {
            self.part(uia_id, book.segments - 1)?
        };
        lease.existing()?.ok_or(SelectError::Corrupt)?;
        // An interrupted continuation wrote the next part, but not the book.
        let (next_room, next) = self.part(uia_id, book.segments)?;
        if let Some(log) = next.existing()? {
            if log.revision() != 0 {
                return Err(SelectError::Corrupt);
            }
            book = first.raise_book_segments(book.segments)?;
            (room, lease) = (next_room, next);
        }
        self.lease.require_active()?;
        let current = Selection {
            uia_id: uia_id.to_owned(),
            segment: book.segments - 1,
            room,
            lease,
            first,
        };
        let summary = current.summary();
        *selected = Some(current);
        Ok(summary)
    }

    pub(crate) fn selected_uia(&self) -> Option<SelectedUiaRoom> {
        let selected = self
            .selected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Selection::summary);
        self.lease.require_active().ok()?;
        selected
    }

    /// Id and lease from one lock: the current part of the selected UIA, or
    /// the anchor room without a selection. A caller tells the two apart by
    /// comparing the returned id with `room_id()`, not by a separate
    /// `selected_uia()` call, which could see another state.
    pub(crate) fn room(&self) -> (RoomId, Arc<AuthenticatedRoomLease>) {
        let selected = self.selected.lock().unwrap_or_else(PoisonError::into_inner);
        match selected.as_ref() {
            Some(current) => (current.room.clone(), Arc::clone(&current.lease)),
            None => (self.room.clone(), self.lease()),
        }
    }

    /// One conversation part of the selected UIA, for reading earlier turns.
    pub(crate) fn segment(
        &self,
        index: u32,
    ) -> Result<(RoomId, Arc<AuthenticatedRoomLease>), SelectError> {
        let current = self.current()?;
        if index > current.segment {
            return Err(SelectError::Limit);
        }
        let (room, lease) = if index == current.segment {
            (current.room, current.lease)
        } else {
            let (room, lease) = self.part(&current.uia_id, index)?;
            (room, if index == 0 { current.first } else { lease })
        };
        lease.existing()?.ok_or(SelectError::Corrupt)?;
        Ok((room, lease))
    }

    /// Continue the selected UIA in a new, empty part once the current one is
    /// full. Writes the part first and the book second. On an error the old
    /// selection stays, and the same call may be repeated.
    pub(crate) fn continue_uia(
        &self,
        expected_segment: u32,
    ) -> Result<SelectedUiaRoom, SelectError> {
        let mut selected = self.selection()?;
        let mut current = selected.clone().ok_or(SelectError::NotSelected)?;
        let book = current.first.read_book()?.ok_or(SelectError::Corrupt)?;
        let stored = book.segments - 1;
        if stored != current.segment {
            // An earlier call committed the book with an uncertain result.
            if current.segment.checked_add(1) != Some(stored) {
                return Err(SelectError::Corrupt);
            }
            (current.room, current.lease) = self.part(&current.uia_id, stored)?;
            current.segment = stored;
            current.lease.existing()?.ok_or(SelectError::Corrupt)?;
            self.lease.require_active()?;
            *selected = Some(current.clone());
        }
        if expected_segment != current.segment {
            return Err(SelectError::Changed);
        }
        let log = current.lease.existing()?.ok_or(SelectError::Corrupt)?;
        if log.can_admit_max_message() {
            return Err(SelectError::NotFull);
        }
        let segment = current.segment.checked_add(1).ok_or(SelectError::Limit)?;
        let (room, lease) = self.part(&current.uia_id, segment)?;
        match lease.existing()? {
            None => {
                if !lease.create_sibling_room()? {
                    return Err(SelectError::Changed);
                }
            }
            // Left over from an interrupted attempt.
            Some(log) if log.revision() == 0 => {}
            Some(_) => return Err(SelectError::Corrupt),
        }
        current.first.raise_book_segments(book.segments)?;
        self.lease.require_active()?;
        current = Selection {
            segment,
            room,
            lease,
            ..current
        };
        let summary = current.summary();
        *selected = Some(current);
        Ok(summary)
    }

    /// Memory and notes of the selected UIA.
    pub(crate) fn book(&self) -> Result<UiaBook, SelectError> {
        let first = self.current()?.first;
        first.read_book()?.ok_or(SelectError::Corrupt)
    }

    pub(crate) fn replace_book(
        &self,
        expected_revision: u64,
        entries: Vec<BookEntry>,
    ) -> Result<UiaBook, SelectError> {
        let first = self.current()?.first;
        Ok(first.replace_entries(expected_revision, entries)?)
    }

    /// The selection of a live unlock. Checked again after waiting.
    fn selection(&self) -> Result<MutexGuard<'_, Option<Selection>>, SelectError> {
        self.lease.require_active()?;
        let selected = self.selected.lock().map_err(|_| SelectError::Locked)?;
        self.lease.require_active()?;
        Ok(selected)
    }

    /// Copy of the selection, so that no caller holds the mutex during I/O.
    fn current(&self) -> Result<Selection, SelectError> {
        self.selection()?.clone().ok_or(SelectError::NotSelected)
    }

    /// Derived room and lease of one part. No I/O: the part may be missing.
    fn part(
        &self,
        uia_id: &str,
        index: u32,
    ) -> Result<(RoomId, Arc<AuthenticatedRoomLease>), SelectError> {
        let room = RoomId::for_uia(&self.room, uia_id, index).map_err(|_| SelectError::Limit)?;
        let lease = self.lease.sibling(room.clone())?;
        Ok((room, Arc::new(lease)))
    }
}
impl Drop for OpenedEnrollment {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia_room_store::{RoomLog, RoomVault, commit_turn, open_room};
    use crate::uia_room_vault::BookKind;
    use std::{collections::BTreeMap, ffi::OsString, os::unix::fs::PermissionsExt};
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Fixture {
        dir: tempfile::TempDir,
        root: Zeroizing<[u8; 32]>,
        device: Zeroizing<[u8; 32]>,
    }
    impl Fixture {
        fn new() -> Result<Self, Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
            Ok(Self {
                dir,
                root: generate_recipient_seed()?,
                device: generate_recipient_seed()?,
            })
        }
        fn authority(&self) -> VerifiedDeviceSecrets {
            VerifiedDeviceSecrets::from_pin_unwrap(
                [1u8; 16],
                1,
                self.root.clone(),
                self.device.clone(),
            )
            .expect("scoped unseal")
        }
        fn enrollment(&self) -> EnrollmentStore {
            EnrollmentStore::open_app_private(self.dir.path().to_owned()).expect("app directory")
        }
        fn enrolled() -> Result<Self, Box<dyn std::error::Error>> {
            let fixture = Self::new()?;
            fixture
                .enrollment()
                .provision_new(&fixture.authority())
                .expect("durable enrollment");
            Ok(fixture)
        }
        /// The previous owner must be dropped first: it holds the session lock.
        fn unlock(&self) -> OpenedEnrollment {
            self.enrollment()
                .open_existing(self.authority())
                .expect("authentic open")
        }
        fn file(&self, room: &RoomId, suffix: &str) -> PathBuf {
            let name = blake3::hash(room.as_str().as_bytes());
            self.dir.path().join(format!("{name}.{suffix}"))
        }
        /// Every file name with its bytes, for the "unchanged" checks.
        fn files(&self) -> io::Result<BTreeMap<OsString, Vec<u8>>> {
            std::fs::read_dir(self.dir.path())?
                .map(|entry| {
                    let entry = entry?;
                    Ok((entry.file_name(), std::fs::read(entry.path())?))
                })
                .collect()
        }
    }

    type Part = (RoomId, Arc<AuthenticatedRoomLease>);

    fn log(part: &Part) -> RoomLog {
        open_room(part.1.as_ref(), &part.0).expect("existing part")
    }

    fn say(part: &Part, user: &str, answer: &str) {
        commit_turn(part.1.as_ref(), &log(part), user, answer).expect("durable turn");
    }

    fn fill(part: &Part) {
        while log(part).can_admit_max_message() {
            say(part, &"u".repeat(8192), &"a".repeat(16_384));
        }
    }

    fn note(id: u8, text: &str) -> BookEntry {
        BookEntry {
            id: [id; 16],
            kind: BookKind::Note,
            text: text.to_owned(),
            created_at_ms: 1,
            remind_at_ms: None,
        }
    }

    fn chosen(uia_id: &str, segment: u32) -> SelectedUiaRoom {
        SelectedUiaRoom {
            uia_id: uia_id.to_owned(),
            segment,
        }
    }

    #[test]
    fn one_uia_per_unlock_and_its_state_survives_reopen() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        assert!(opened.selected_uia().is_none());
        assert!(opened.room().0 == *opened.room_id());
        assert!(opened.select_uia("reader") == Ok(chosen("reader", 0)));
        let part = opened.room();
        assert!(part.0 != *opened.room_id());
        say(&part, "Question", "Answer");
        let book = opened
            .replace_book(1, vec![note(1, " Müll "), note(2, "b")])
            .expect("saved");
        assert_eq!(book.revision, 2);
        assert!(opened.replace_book(1, Vec::new()).err() == Some(SelectError::Changed));
        let before = fixture.files()?;
        assert!(opened.select_uia("reader") == Ok(chosen("reader", 0)));
        assert!(opened.select_uia("writer") == Err(SelectError::AlreadySelected));
        assert!(opened.selected_uia() == Some(chosen("reader", 0)));
        assert!(fixture.files()? == before);
        drop(opened);

        let opened = fixture.unlock();
        assert!(opened.selected_uia().is_none());
        assert!(opened.select_uia("reader") == Ok(chosen("reader", 0)));
        assert!(opened.room().0 == part.0);
        assert_eq!(log(&opened.room()).completed_turns()[0].answer(), "Answer");
        assert!(opened.book().ok() == Some(book));
        assert!(fixture.files()? == before);
        Ok(())
    }

    #[test]
    fn two_uias_and_the_anchor_stay_separate() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        say(&opened.room(), "Question", "from the anchor");
        let anchor_file = fixture.file(opened.room_id(), "cgr");
        let anchor = std::fs::read(&anchor_file)?;
        opened.select_uia("reader").expect("reader");
        say(&opened.room(), "Question", "from the reader");
        opened
            .replace_book(1, vec![note(1, "reader only")])
            .expect("saved");
        drop(opened);

        let opened = fixture.unlock();
        opened.select_uia("writer").expect("writer");
        assert_eq!(log(&opened.room()).revision(), 0);
        assert!(opened.book().expect("own book").entries.is_empty());
        assert_eq!(std::fs::read(&anchor_file)?, anchor);
        let anchor_part = (opened.room_id().clone(), opened.lease());
        let turns = log(&anchor_part);
        assert_eq!(turns.revision(), 1);
        assert_eq!(turns.completed_turns()[0].answer(), "from the anchor");
        Ok(())
    }

    #[test]
    fn an_invalid_uia_id_selects_and_writes_nothing() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        let before = fixture.files()?;
        for refused in [String::new(), "x".repeat(257)] {
            assert!(opened.select_uia(&refused) == Err(SelectError::Limit));
        }
        assert!(opened.selected_uia().is_none());
        assert!(fixture.files()? == before);
        Ok(())
    }

    #[test]
    fn interrupted_first_selection_gets_its_book() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        let first = opened.part("reader", 0).expect("part").1;
        assert!(matches!(first.create_sibling_room(), Ok(true)));
        drop(opened);
        let opened = fixture.unlock();
        assert!(opened.select_uia("reader") == Ok(chosen("reader", 0)));
        let book = opened.book().expect("written book");
        assert!(book.revision == 1 && book.segments == 1 && book.entries.is_empty());
        Ok(())
    }

    #[test]
    fn interrupted_continuation_is_finished_and_keeps_the_entries() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        opened.select_uia("reader").expect("selected");
        say(&opened.room(), "Question", "Answer");
        let book = opened
            .replace_book(1, vec![note(1, "kept")])
            .expect("saved");
        let next = opened.part("reader", 1).expect("part").1;
        assert!(matches!(next.create_sibling_room(), Ok(true)));
        drop(opened);
        let opened = fixture.unlock();
        assert!(opened.select_uia("reader") == Ok(chosen("reader", 1)));
        let raised = opened.book().expect("book");
        assert!(raised.segments == 2 && raised.revision == book.revision);
        assert!(raised.entries == book.entries);
        assert_eq!(log(&opened.room()).revision(), 0);
        assert_eq!(log(&opened.segment(0).expect("earlier")).revision(), 1);
        Ok(())
    }

    #[test]
    fn every_other_gap_is_corrupt_and_left_unchanged() -> TestResult {
        type Damage = fn(&Fixture, &OpenedEnrollment) -> io::Result<()>;
        fn select(opened: &OpenedEnrollment) -> RoomId {
            opened.select_uia("reader").expect("selected");
            opened.room().0
        }
        let cases: [(&str, Damage); 6] = [
            ("turns without a book", |fixture, opened| {
                let room = select(opened);
                say(&opened.room(), "Question", "Answer");
                std::fs::remove_file(fixture.file(&room, "book.cgr"))
            }),
            ("book without part 0", |fixture, opened| {
                let room = select(opened);
                std::fs::remove_file(fixture.file(&room, "cgr"))
            }),
            ("two parts in the book, one on disk", |_, opened| {
                select(opened);
                let first = opened.room().1;
                first.raise_book_segments(1).expect("raised");
                Ok(())
            }),
            ("turns in the part after the book", |_, opened| {
                select(opened);
                let next = opened.part("reader", 1).expect("part");
                assert!(matches!(next.1.create_sibling_room(), Ok(true)));
                say(&next, "Question", "Answer");
                Ok(())
            }),
            ("part 1 alone", |_, opened| {
                let next = opened.part("reader", 1).expect("part").1;
                assert!(matches!(next.create_sibling_room(), Ok(true)));
                Ok(())
            }),
            ("tampered book", |fixture, opened| {
                let path = fixture.file(&select(opened), "book.cgr");
                let mut wire = std::fs::read(&path)?;
                if let Some(last) = wire.last_mut() {
                    *last ^= 0x80;
                }
                std::fs::write(path, wire)
            }),
        ];
        for (name, damage) in cases {
            let fixture = Fixture::enrolled()?;
            let opened = fixture.unlock();
            damage(&fixture, &opened)?;
            drop(opened);
            let opened = fixture.unlock();
            let before = fixture.files()?;
            assert!(
                opened.select_uia("reader") == Err(SelectError::Corrupt),
                "{name}"
            );
            assert!(opened.selected_uia().is_none(), "{name}");
            assert!(opened.room().0 == *opened.room_id(), "{name}");
            assert!(fixture.files()? == before, "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_full_part_continues_exactly_once() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        opened.select_uia("reader").expect("selected");
        let first = opened.room();
        let book = opened
            .replace_book(1, vec![note(1, "kept")])
            .expect("saved");
        let before = fixture.files()?;
        assert!(opened.continue_uia(0) == Err(SelectError::NotFull));
        assert!(opened.continue_uia(1) == Err(SelectError::Changed));
        assert!(fixture.files()? == before);

        fill(&first);
        let turns = log(&first).revision();
        assert!(opened.continue_uia(0) == Ok(chosen("reader", 1)));
        assert!(opened.continue_uia(0) == Err(SelectError::Changed));
        assert!(opened.continue_uia(1) == Err(SelectError::NotFull));
        assert!(opened.selected_uia() == Some(chosen("reader", 1)));
        let second = opened.room();
        assert!(second.0 != first.0 && second.0 != *opened.room_id());
        assert_eq!(log(&second).revision(), 0);
        let raised = opened.book().expect("book");
        assert!(raised.segments == 2 && raised.revision == book.revision);
        assert!(raised.entries == book.entries);

        let earlier = opened.segment(0).expect("first part");
        assert!(earlier.0 == first.0);
        assert_eq!(log(&earlier).revision(), turns);
        assert!(opened.segment(1).expect("current part").0 == second.0);
        assert!(opened.segment(2).err() == Some(SelectError::Limit));
        drop(opened);

        let opened = fixture.unlock();
        assert!(opened.select_uia("reader") == Ok(chosen("reader", 1)));
        assert!(opened.room().0 == second.0);
        Ok(())
    }

    #[test]
    fn continuation_reuses_an_empty_leftover_but_never_a_used_part() -> TestResult {
        for used in [false, true] {
            let fixture = Fixture::enrolled()?;
            let opened = fixture.unlock();
            opened.select_uia("reader").expect("selected");
            fill(&opened.room());
            let next = opened.part("reader", 1).expect("part");
            assert!(matches!(next.1.create_sibling_room(), Ok(true)));
            if used {
                say(&next, "Question", "Answer");
            }
            let before = fixture.files()?;
            if used {
                assert!(opened.continue_uia(0) == Err(SelectError::Corrupt));
                assert!(opened.selected_uia() == Some(chosen("reader", 0)));
                assert!(fixture.files()? == before);
            } else {
                assert!(opened.continue_uia(0) == Ok(chosen("reader", 1)));
                assert!(opened.room().0 == next.0);
            }
        }
        Ok(())
    }

    #[test]
    fn a_continuation_with_uncertain_result_is_adopted() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        opened.select_uia("reader").expect("selected");
        let next = opened.part("reader", 1).expect("part");
        assert!(matches!(next.1.create_sibling_room(), Ok(true)));
        opened.room().1.raise_book_segments(1).expect("raised");
        assert!(opened.continue_uia(0) == Err(SelectError::Changed));
        assert!(opened.selected_uia() == Some(chosen("reader", 1)));
        assert!(opened.room().0 == next.0);
        Ok(())
    }

    #[test]
    fn uia_methods_need_a_selection_and_a_live_unlock() -> TestResult {
        let fixture = Fixture::enrolled()?;
        let opened = fixture.unlock();
        let refused = |expected: SelectError| {
            assert!(opened.segment(0).err() == Some(expected));
            assert!(opened.continue_uia(0) == Err(expected));
            assert!(opened.book().err() == Some(expected));
            assert!(opened.replace_book(1, Vec::new()).err() == Some(expected));
        };
        refused(SelectError::NotSelected);
        opened.select_uia("reader").expect("selected");
        let part = opened.room();
        opened.revoke();
        refused(SelectError::Locked);
        assert!(opened.select_uia("reader") == Err(SelectError::Locked));
        assert!(opened.selected_uia().is_none());
        assert!(matches!(
            part.1.load(&part.0),
            Err(RoomHandoffError::Vault(VaultError::Locked))
        ));
        let (room, lease) = opened.room();
        assert!(lease.load(&room).is_err());
        Ok(())
    }

    #[test]
    fn provision_then_exact_existing_reopen_and_revoke() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.enrollment();
        assert!(matches!(
            store.open_existing(fixture.authority()),
            Err(EnrollmentError::Missing)
        ));
        assert_eq!(std::fs::read_dir(fixture.dir.path())?.count(), 0);
        store
            .provision_new(&fixture.authority())
            .expect("durable enrollment");
        assert!(matches!(
            store.provision_new(&fixture.authority()),
            Err(EnrollmentError::AlreadyProvisioned)
        ));
        let opened = store
            .open_existing(fixture.authority())
            .expect("existing encrypted room");
        let scope = opened.room_id().clone();
        let arc = opened.lease();
        let empty = open_room(arc.as_ref(), &scope).expect("genesis");
        commit_turn(arc.as_ref(), &empty, "Canary", "Answer").expect("append");
        drop(opened);
        assert!(arc.load(&scope).is_err());
        let reopened = fixture
            .enrollment()
            .open_existing(fixture.authority())
            .expect("authentic re-open");
        assert!(reopened.room_id() == &scope);
        let recovered = open_room(reopened.lease().as_ref(), &scope).expect("history");
        assert_eq!(recovered.completed_turns()[0].answer(), "Answer");
        Ok(())
    }

    #[test]
    fn interrupted_staging_is_not_existing_and_never_restages() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.enrollment();
        let _guard = store.lock(true).expect("authorized fresh setup");
        let (stage, _) = store
            .generate_manifest(&fixture.authority())
            .expect("real manifest");
        store.write_staged(&stage).expect("crash after staging");
        drop(_guard);
        assert!(matches!(
            fixture.enrollment().open_existing(fixture.authority()),
            Err(EnrollmentError::Interrupted)
        ));
        assert!(matches!(
            fixture.enrollment().provision_new(&fixture.authority()),
            Err(EnrollmentError::Interrupted)
        ));
        let wire = std::fs::read(fixture.dir.path().join(STAGING))?;
        assert_eq!(wire, stage);
        Ok(())
    }

    #[test]
    fn tampered_anchor_and_wrong_device_never_create_new_keys() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.enrollment();
        store.provision_new(&fixture.authority()).expect("durable");
        let wrong = VerifiedDeviceSecrets::from_pin_unwrap(
            [1; 16],
            1,
            fixture.root.clone(),
            generate_recipient_seed()?,
        )
        .expect("different device");
        assert!(matches!(
            store.open_existing(wrong),
            Err(EnrollmentError::Authentication)
        ));
        let wrong_epoch = VerifiedDeviceSecrets::from_pin_unwrap(
            [1; 16],
            2,
            fixture.root.clone(),
            fixture.device.clone(),
        )
        .expect("different epoch");
        assert!(matches!(
            store.open_existing(wrong_epoch),
            Err(EnrollmentError::Authentication)
        ));
        let path = fixture.dir.path().join(FINAL);
        let mut wire = std::fs::read(&path)?;
        wire[40] ^= 1;
        std::fs::write(&path, &wire)?;
        assert!(matches!(
            store.open_existing(fixture.authority()),
            Err(EnrollmentError::Authentication)
        ));
        assert!(matches!(
            store.provision_new(&fixture.authority()),
            Err(EnrollmentError::AlreadyProvisioned)
        ));
        assert_eq!(std::fs::read(path)?, wire);
        Ok(())
    }

    #[test]
    fn seal_present_but_crash_before_publication_is_not_an_enrolled_room() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.enrollment();
        let authority = fixture.authority();
        let guard = store.lock(true).expect("fresh claim");
        let (wire, anchor) = store.generate_manifest(&authority).expect("real manifest");
        store.write_staged(&wire).expect("durable stage");
        store
            .try_lock(LEASE_LOCK, true)
            .expect("lease lock")
            .sync_all()?;
        let material = UnwrappedMaterial::from_authenticated_bytes(
            authority.root.clone(),
            authority.scope.vault,
            authority.scope.generation,
            anchor.sign_seed,
            anchor.verifier,
        )
        .expect("fresh independent keys");
        let genesis = SealedRoomVault::open_bound_room(
            fixture.dir.path().to_owned(),
            anchor.room.clone(),
            material,
        )
        .expect("authorized fixture");
        assert_eq!(
            open_room(&genesis, &anchor.room)
                .expect("durable genesis")
                .revision(),
            0
        );
        drop(guard);
        drop(genesis);
        let reopened = fixture.enrollment();
        assert!(matches!(
            reopened.open_existing(fixture.authority()),
            Err(EnrollmentError::Interrupted)
        ));
        assert!(matches!(
            reopened.provision_new(&fixture.authority()),
            Err(EnrollmentError::Interrupted)
        ));
        assert_eq!(std::fs::read(fixture.dir.path().join(STAGING))?, wire);
        assert!(!fixture.dir.path().join(FINAL).exists());
        Ok(())
    }

    #[test]
    fn a_second_native_owner_waits_for_shared_lease_revocation() -> TestResult {
        let fixture = Fixture::new()?;
        let first = fixture.enrollment();
        first.provision_new(&fixture.authority()).expect("new");
        let owner = first
            .open_existing(fixture.authority())
            .expect("first owner");
        let old_lease = owner.lease();
        let second = fixture.enrollment();
        assert!(matches!(
            second.open_existing(fixture.authority()),
            Err(EnrollmentError::Busy)
        ));
        owner.revoke();
        assert!(old_lease.load(owner.room_id()).is_err());
        assert!(second.open_existing(fixture.authority()).is_ok());
        Ok(())
    }

    #[test]
    fn committed_anchor_with_missing_room_is_recovery_only() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.enrollment();
        store.provision_new(&fixture.authority()).expect("durable");
        let record = std::fs::read_dir(fixture.dir.path())?
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "cgr"))
            .ok_or("room")?;
        std::fs::remove_file(record.path())?;
        assert!(matches!(
            store.open_existing(fixture.authority()),
            Err(EnrollmentError::Handoff(RoomHandoffError::RecoveryRequired))
        ));
        assert!(!record.path().exists());
        Ok(())
    }
}
