//! Fixed Onion identities. The publisher validates a service-specific V3
//! backup and independently retained generation before admitting traffic.

#[cfg(all(unix, feature = "onion"))]
pub(crate) mod client;
#[cfg(target_os = "linux")]
pub(crate) mod publication_fence;
#[cfg(all(unix, feature = "onion"))]
pub(crate) mod sealed;
#[cfg(all(unix, feature = "onion-agent-tools"))]
pub(crate) mod workspace;

#[cfg(all(test, unix, feature = "onion"))]
mod tests;

use std::path::{Path, PathBuf};

#[cfg(all(unix, feature = "onion"))]
const NICKNAME: &str = "harw-session";
#[cfg(all(unix, feature = "onion"))]
pub(crate) const KEY_FILE: &str = "ks_hs_id.ed25519_expanded_private";

#[cfg(all(test, unix, feature = "onion"))]
fn key_path(dir: &Path) -> PathBuf {
    dir.join("state")
        .join("keystore")
        .join("hss")
        .join(NICKNAME)
        .join(KEY_FILE)
}

/// Sicherungsordner neben dem Onion-Ordner: `<onion_dir>.identity-backup`.
pub(crate) fn backup_dir(onion_dir: &Path) -> PathBuf {
    let mut name = onion_dir
        .file_name()
        .map_or_else(|| "onion".into(), std::ffi::OsString::from);
    name.push(".identity-backup");
    onion_dir.with_file_name(name)
}

#[cfg(all(test, unix, feature = "onion"))]
pub(crate) fn private_dirs(path: &Path) -> Result<(), String> {
    use std::{fs, os::unix::fs::PermissionsExt as _};
    fs::create_dir_all(path).map_err(|error| error.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| error.to_string())
}

#[cfg(all(test, unix, feature = "onion"))]
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    harw_fsutil::write_atomic(path, bytes, harw_fsutil::AtomicWriteOptions::private())
        .map_err(|error| error.to_string())
}
