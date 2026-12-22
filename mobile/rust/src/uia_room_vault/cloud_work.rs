//! One immutable operation per local room, pinned to its authenticated remote peer.
use super::*;

const MAGIC_WORK: &[u8; 8] = b"HUWC\x01\0\0\0";
const INFO_WORK: &[u8] = b"harw/android/vault/manual-cloud-work/v1";
const MAX_WORK_FILE: u64 = 8192;

impl SealedRoomVault {
    /// The returned true flag is unique: it exists only in the call that durably
    /// reserved this intent. Reopening an existing intent always resolves.
    pub(crate) fn cloud_work_intent(
        &self,
        peer: [u8; 32],
        explicitly_create: bool,
    ) -> Result<Option<(String, bool)>, VaultError> {
        let keys = self.active_keys()?;
        self.confirm_private_root()?;
        let _exclusive = self.lock()?;
        self.require_active()?;
        if self.load_record(&keys, &self.id)?.is_none() {
            return Err(VaultError::Corrupt);
        }
        let name = self.cloud_work_name();
        let aad = [
            MAGIC_WORK.as_slice(),
            &self.scope,
            self.id.as_str().as_bytes(),
        ]
        .concat();
        match open_beneath(self.root_fd.as_fd(), &name, OpenMode::read_only()) {
            Ok(file) => {
                check_private_file(&file)?;
                let mut bytes = Vec::new();
                file.take(MAX_WORK_FILE + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_WORK_FILE {
                    return Err(VaultError::Corrupt);
                }
                let (signature, wire) = bytes
                    .strip_prefix(MAGIC_WORK)
                    .ok_or(VaultError::Corrupt)?
                    .split_at_checked(SIGNATURE_BYTES)
                    .ok_or(VaultError::Corrupt)?;
                MlDsa65Impl::verify(
                    &keys.trusted_verifier,
                    signature_digest(&aad, wire).as_bytes(),
                    &MlDsaSignature::from_bytes(signature.to_vec()),
                )
                .map_err(|_| VaultError::Corrupt)?;
                let envelope = HpkeEnvelope::from_bytes(wire).map_err(|_| VaultError::Corrupt)?;
                if envelope.suite() != SUITE {
                    return Err(VaultError::Corrupt);
                }
                let plain = envelope
                    .open_zeroizing(keys.recipient.private_key(), INFO_WORK, &aad)
                    .map_err(|_| VaultError::Corrupt)?;
                let (scope, id) = plain.split_at_checked(32).ok_or(VaultError::Corrupt)?;
                if scope != peer.as_slice() {
                    return Err(VaultError::InvalidKeyScope);
                }
                let id = valid_id(id)?;
                self.require_active()?;
                return Ok(Some((id, false)));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if !explicitly_create {
            return Ok(None);
        }
        let id = harw_types::SessionId::new();
        let id = valid_id(id.as_str().as_bytes())?;
        let plain = Zeroizing::new([peer.as_slice(), id.as_bytes()].concat());
        let wire = HpkeEnvelope::seal(SUITE, keys.recipient.public_key(), INFO_WORK, &aad, &plain)
            .map_err(|_| VaultError::Crypto)?
            .try_to_bytes()
            .map_err(|_| VaultError::Crypto)?;
        let signature =
            MlDsa65Impl::sign(&keys.signing_key, signature_digest(&aad, &wire).as_bytes())
                .map_err(|_| VaultError::Crypto)?;
        let record = [MAGIC_WORK.as_slice(), signature.as_ref(), &wire].concat();
        if record.len() as u64 > MAX_WORK_FILE || signature.as_ref().len() != SIGNATURE_BYTES {
            return Err(VaultError::Crypto);
        }
        self.confirm_private_root()?;
        self.require_active()?;
        match write_atomic_with_outcome(
            &self.root.join(name),
            &record,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => self
                .root_fd
                .sync_all()
                .map_err(|_| VaultError::UncertainCommit)?,
            AtomicWriteOutcome::DurabilityUncertain(_) => return Err(VaultError::UncertainCommit),
        }
        self.require_active()?;
        Ok(Some((id, true)))
    }

    /// The anchor room keeps the name it had before a vault held more than one
    /// room, so its reserved intent stays readable.
    fn cloud_work_name(&self) -> PathBuf {
        if self.is_anchor {
            PathBuf::from("manual-cloud-work.cgr")
        } else {
            PathBuf::from(format!(
                "{}.cloud-work.cgr",
                blake3::hash(self.id.as_str().as_bytes())
            ))
        }
    }
}

fn valid_id(bytes: &[u8]) -> Result<String, VaultError> {
    if !(1..=128).contains(&bytes.len())
        || !bytes
            .iter()
            .copied()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(VaultError::Corrupt);
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| VaultError::Corrupt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia_room_vault::tests::{TestResult, Unlock, uia_room};

    const PEER: [u8; 32] = [3; 32];

    #[test]
    fn anchor_keeps_its_file_and_a_sibling_reserves_its_own() -> TestResult {
        let unlock = Unlock::new()?;
        let anchor = unlock.anchor_with_room();
        assert!(matches!(anchor.cloud_work_intent(PEER, false), Ok(None)));
        let (work, created) = anchor
            .cloud_work_intent(PEER, true)
            .expect("reserve")
            .expect("intent");
        assert!(created);
        let anchor_path = unlock.dir.path().join("manual-cloud-work.cgr");
        let sealed = std::fs::read(&anchor_path)?;
        drop(anchor);

        let anchor = unlock.anchor();
        for create in [false, true] {
            let reopened = anchor.cloud_work_intent(PEER, create).expect("existing");
            assert!(reopened == Some((work.clone(), false)));
        }

        let id = uia_room("reader");
        let sibling = anchor.sibling(id.clone()).expect("sibling");
        assert!(matches!(sibling.create_sibling_room(), Ok(true)));
        assert!(matches!(sibling.cloud_work_intent(PEER, false), Ok(None)));
        let (own, created) = sibling
            .cloud_work_intent(PEER, true)
            .expect("reserve")
            .expect("intent");
        assert!(created);
        assert_ne!(own, work);
        let own_name = format!("{}.cloud-work.cgr", blake3::hash(id.as_str().as_bytes()));
        assert!(unlock.dir.path().join(own_name).exists());
        let reopened = sibling.cloud_work_intent(PEER, false).expect("existing");
        assert!(reopened == Some((own, false)));
        assert_eq!(std::fs::read(&anchor_path)?, sealed);
        Ok(())
    }
}
