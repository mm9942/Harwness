//! Purpose-separated instance custody with the existing Harw V3 envelope.
//!
//! The key file is an owner-only *local* custodian. Backups must exclude the
//! key directories or protect them separately. This does not claim a hardware
//! boundary or protection from code already running as the same OS user.
//! Opening never creates state, contacts a service or falls back to another
//! key. Only the creator of a new private key directory can initialize it.

use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, mkdir_at, open_beneath, same_file_at,
};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper, SecretId, SecretRecord, envelope};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use secrecy_08::{ExposeSecret as _, SecretBox};
use zeroize::Zeroizing;

use super::storage::{open_private_child, same_identity};

const SEED: &str = "kek";
const SEED_BYTES: usize = 32;

fn locked() -> HostError {
    HostError::Denied(
        "Lokaler Personal-UIA-Schlüssel oder versiegelter Datensatz nicht verfügbar.".into(),
    )
}

fn key(
    instance: &File,
    purpose: &str,
    scope: &[u8],
    create: bool,
) -> Result<LocalHpkeDekWrapper, HostError> {
    if scope.is_empty()
        || purpose.is_empty()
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
    let directory = open_private_child(instance, &name).map_err(|_| locked())?;
    let path = Path::new(SEED);
    if created {
        let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
        getrandom::fill(seed.as_mut()).map_err(|_| locked())?;
        let mut file = open_beneath(directory.as_fd(), path, OpenMode::write_create_new(0o600))?;
        ensure_private_regular(&file)?;
        file.write_all(seed.as_ref())?;
        file.sync_all()?;
        directory.sync_all()?;
        instance.sync_all()?;
    }
    let mut file =
        open_beneath(directory.as_fd(), path, OpenMode::read_only()).map_err(|_| locked())?;
    ensure_private_regular(&file).map_err(|_| locked())?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() != SEED_BYTES as u64 || meta.mode() & 0o7777 != 0o600 {
        return Err(locked());
    }
    let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
    file.read_exact(seed.as_mut()).map_err(|_| locked())?;
    if !same_file_at(directory.as_fd(), path, &file)?
        || !same_identity(&directory, &open_private_child(instance, &name)?)?
    {
        return Err(locked());
    }
    // key_id participates in the V3 wrapper AAD. Reconstruct the expected
    // identity from trusted coordinates, never from a serialized envelope.
    LocalHpkeDekWrapper::new(
        format!("uia-{purpose}/{}", ContentDigest::of(scope)),
        0,
        CryptoPolicy::default(),
        SecretBox::new(seed.to_vec().into_boxed_slice()),
    )
    .map_err(|_| locked())
}

/// The caller supplies the pinned instance and a stable, purpose-specific
/// binding including its own record ID and revision. No plaintext temporary.
pub(crate) fn seal(
    instance: &File,
    purpose: &str,
    scope: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, HostError> {
    let wrapper = key(instance, purpose, scope, true)?;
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
    let wrapper = key(instance, purpose, scope, false)?;
    let plaintext = envelope::open_v3(&wrapper, &sealed).map_err(|_| locked())?;
    Ok(Zeroizing::new(plaintext.expose_secret().to_vec()))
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
}
