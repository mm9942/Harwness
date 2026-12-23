//! Independent, owner-private custody of recipient journals, receipt sets
//! and sender metadata. Keys are siblings outside the copied state trees.
//! The sender's external floor carries only a commitment, never a journal key.

use std::{io::Write as _, os::unix::fs::FileExt as _};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use zeroize::Zeroizing;

use super::*;

const MAGIC: &[u8; 4] = b"HJM1";
const KEY_MAGIC: &[u8; 4] = b"HJK1";
const NONCE: usize = 24;
const PREFIX: usize = MAGIC.len() + NONCE;
const KEY_BYTES: usize = 4 + 32 + 32 + 32;
pub(super) const OVERHEAD: u64 = (PREFIX + 16) as u64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum Role {
    Sender,
    Recipient,
    Receipts,
    Enrollment,
    EnrollmentFloor,
}

impl Role {
    fn label(self) -> &'static [u8] {
        match self {
            Self::Sender => b"outbox",
            Self::Recipient => b"reservations",
            Self::Receipts => b"receipts",
            Self::Enrollment => b"endpoint-enrollment",
            Self::EnrollmentFloor => b"endpoint-enrollment-floor",
        }
    }

    pub(super) fn records(self) -> Vec<(String, u64)> {
        let wire_limit = MAX_SEALED_CONTROL_FRAME_BYTES as u64;
        match self {
            Self::Enrollment => vec![(history::ARCHIVE.into(), history::MAX_ARCHIVE)],
            Self::EnrollmentFloor => vec![(history::HEAD.into(), history::MAX_HEAD)],
            Self::Sender => {
                use super::super::child_info_outbox::{MAX_STATE, STATE};
                vec![(STATE.into(), MAX_STATE)]
            }
            Self::Recipient => {
                let mut records = vec![
                    (
                        CHILD_INFO_REFERENCES.into(),
                        MAX_CHILD_INFO_REFERENCES_BYTES,
                    ),
                    (CHILD_INFO_STAGED.into(), wire_limit),
                ];
                records.extend(
                    (0..MAX_ACTIVE)
                        .filter_map(|index| u8::try_from(index).ok())
                        .map(|slot| (child_info_slot(slot), wire_limit)),
                );
                records.push((STATE.into(), MAX_BYTES));
                records
            }
            Self::Receipts => vec![
                (CHILD_INFO_RECOVERY_FLOOR.into(), MAX_RECOVERY_FLOOR_BYTES),
                (
                    "child-info-receipts-a-v1.json".into(),
                    retained::MAX_SET_BYTES,
                ),
                (
                    "child-info-receipts-b-v1.json".into(),
                    retained::MAX_SET_BYTES,
                ),
                (FLOOR.into(), MAX_FLOOR_BYTES),
            ],
        }
    }
}

struct Location {
    parent: File,
    name: PathBuf,
    binding: ContentDigest,
}

pub(super) fn key_path(root: &Path) -> PathBuf {
    let root: PathBuf = root.components().collect();
    let path = ContentDigest::of(root.as_os_str().as_encoded_bytes());
    root.with_file_name(format!(".harw-child-info-{path}.key"))
}

impl Location {
    fn new(root: &Path, role: Role, scope: ContentDigest) -> Result<Self, Error> {
        if scope.as_bytes() == &[0; 32] || !root.is_absolute() {
            return Err(Error::NotAdmitted);
        }
        let base = root.parent().ok_or(Error::Storage)?;
        let parent = File::from(open_dir_nofollow(base).map_err(|_| Error::Storage)?);
        ensure_owned_directory(&parent).map_err(|_| Error::Storage)?;
        if parent.metadata().map_err(|_| Error::Storage)?.mode() & 0o022 != 0
            || root.canonicalize().map_err(|_| Error::Storage)? != root
        {
            return Err(Error::Storage);
        }
        let normalized: PathBuf = root.components().collect();
        let path = ContentDigest::of(normalized.as_os_str().as_encoded_bytes());
        let name = PathBuf::from(key_path(root).file_name().ok_or(Error::Storage)?);
        let binding = ContentDigest::of(
            &[
                b"harw:child-info:metadata-custody:v1\0".as_slice(),
                role.label(),
                scope.as_bytes(),
                path.as_bytes(),
            ]
            .concat(),
        );
        Ok(Self {
            parent,
            name,
            binding,
        })
    }

    fn key(&self) -> Result<Option<File>, Error> {
        match open_beneath(self.parent.as_fd(), &self.name, OpenMode::read_only()) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Error::Storage),
        }
    }

    fn create(&self, legacy: Option<ContentDigest>) -> Result<File, Error> {
        let mut bytes = Zeroizing::new([0u8; KEY_BYTES]);
        bytes[..4].copy_from_slice(KEY_MAGIC);
        bytes[4..36].copy_from_slice(self.binding.as_bytes());
        if let Some(approval) = legacy {
            bytes[36..68].copy_from_slice(approval.as_bytes());
        }
        getrandom::fill(&mut bytes[68..]).map_err(|_| Error::Storage)?;
        let mut file = open_beneath(
            self.parent.as_fd(),
            &self.name,
            OpenMode {
                read: true,
                ..OpenMode::write_create_new(0o600)
            },
        )
        .map_err(|_| Error::Storage)?;
        check_file(&file)?;
        file.write_all(&bytes[..])
            .and_then(|_| file.sync_all())
            .and_then(|_| self.parent.sync_all())
            .map_err(|_| Error::Uncertain)?;
        Ok(file)
    }
}

/// A mounted handle stops working on replacement, removal, new hard links
/// or in-place key changes. The raw key is never part of a diagnostic.
pub(super) struct Custody {
    location: Location,
    file: File,
    fingerprint: ContentDigest,
    cipher: XChaCha20Poly1305,
    pub(super) migration: [u8; 32],
}

fn material(file: &File) -> Result<Zeroizing<[u8; KEY_BYTES]>, Error> {
    check_file(file)?;
    if file.metadata().map_err(|_| Error::Storage)?.len() != KEY_BYTES as u64 {
        return Err(Error::Storage);
    }
    let mut bytes = Zeroizing::new([0u8; KEY_BYTES]);
    file.read_exact_at(&mut bytes[..], 0)
        .map_err(|_| Error::Storage)?;
    Ok(bytes)
}

impl Custody {
    fn load(location: Location, file: File) -> Result<Self, Error> {
        let bytes = material(&file)?;
        if bytes[..4] != KEY_MAGIC[..]
            || bytes[4..36] != location.binding.as_bytes()[..]
            || bytes[68..].iter().all(|byte| *byte == 0)
        {
            return Err(Error::Conflict);
        }
        let key = Self {
            cipher: XChaCha20Poly1305::new_from_slice(&bytes[68..]).map_err(|_| Error::Storage)?,
            migration: bytes[36..68].try_into().map_err(|_| Error::Storage)?,
            fingerprint: ContentDigest::of(&bytes[..]),
            location,
            file,
        };
        key.check()?;
        Ok(key)
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if !same_file_at(
            self.location.parent.as_fd(),
            &self.location.name,
            &self.file,
        )
        .map_err(|_| Error::Storage)?
            || ContentDigest::of(&material(&self.file)?[..]) != self.fingerprint
        {
            return Err(Error::Storage);
        }
        Ok(())
    }

    fn aad(&self, name: &str) -> Vec<u8> {
        [
            MAGIC.as_slice(),
            self.location.binding.as_bytes(),
            name.as_bytes(),
        ]
        .concat()
    }

    pub(super) fn seal(&self, name: &str, bytes: &[u8]) -> Result<Vec<u8>, Error> {
        self.check()?;
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).map_err(|_| Error::Storage)?;
        let sealed = self
            .cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: bytes,
                    aad: &self.aad(name),
                },
            )
            .map_err(|_| Error::Storage)?;
        let mut wire = MAGIC.to_vec();
        wire.extend_from_slice(&nonce);
        wire.extend_from_slice(&sealed);
        Ok(wire)
    }

    pub(super) fn open(&self, name: &str, wire: &[u8], limit: u64) -> Result<Vec<u8>, Error> {
        self.check()?;
        if !wire.starts_with(MAGIC)
            || u64::try_from(wire.len())
                .map_or(true, |length| length > limit.saturating_add(OVERHEAD))
        {
            return Err(Error::Storage);
        }
        let nonce: [u8; NONCE] = wire
            .get(4..PREFIX)
            .ok_or(Error::Storage)?
            .try_into()
            .map_err(|_| Error::Storage)?;
        self.cipher
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &wire[PREFIX..],
                    aad: &self.aad(name),
                },
            )
            .map_err(|_| Error::Storage)
    }

    pub(super) fn encrypted(bytes: &[u8]) -> bool {
        bytes.starts_with(MAGIC)
    }

    pub(super) fn existing(
        root: &Path,
        role: Role,
        scope: ContentDigest,
    ) -> Result<Option<Self>, Error> {
        let location = Location::new(root, role, scope)?;
        location
            .key()?
            .map(|file| Self::load(location, file))
            .transpose()
    }

    pub(super) fn create(
        root: &Path,
        role: Role,
        scope: ContentDigest,
        legacy: Option<ContentDigest>,
    ) -> Result<Self, Error> {
        let location = Location::new(root, role, scope)?;
        let file = location.create(legacy)?;
        Self::load(location, file)
    }
}

impl PrivateDirectory {
    /// Only an unpublished empty directory may acquire a fresh key. Recovery
    /// after a partial initialization can reuse its originally installed key.
    pub(in super::super) fn protected(
        mut self,
        role: Role,
        scope: ContentDigest,
        create: bool,
    ) -> Result<Self, Error> {
        let existing = Custody::existing(&self.root, role, scope)?;
        self.custody = Some(match existing {
            Some(key) => key,
            None if create => {
                for (name, limit) in role.records() {
                    if self
                        .raw_optional(&name, limit.saturating_add(OVERHEAD))?
                        .is_some()
                    {
                        return Err(Error::Conflict);
                    }
                }
                Custody::create(&self.root, role, scope, None)?
            }
            None => return Err(Error::Storage),
        });
        self.check_location()?;
        Ok(self)
    }
}
