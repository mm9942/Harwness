use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::{fd::AsFd as _, unix::fs::PermissionsExt as _};
use std::path::{Path, PathBuf};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, ensure_owned_directory, mkdir_at, open_dir_at,
    open_dir_nofollow,
};
use harwness_sdk::OperatorCommandReceipt;

const RECEIPT_DIR: &str = "operator-command-receipts";

/// Keep each prepared intent's handle independently of the view and process.
pub(super) fn save(
    state_dir: &Path,
    alias: &str,
    receipt: &OperatorCommandReceipt,
) -> Result<PathBuf, String> {
    harw_session_remote::alias::validate_alias(alias).map_err(|error| error.to_string())?;
    let token = receipt.token();
    store(state_dir, alias, &token)
        .map_err(|error| format!("Could not durably save the operator command receipt. {error}"))
}

fn store(state_dir: &Path, alias: &str, token: &str) -> io::Result<PathBuf> {
    let parent = File::from(open_dir_nofollow(state_dir)?);
    require_private(&parent)?;
    mkdir_at(parent.as_fd(), Path::new(RECEIPT_DIR), 0o700)?;
    let dir = open_dir_at(parent.as_fd(), Path::new(RECEIPT_DIR))?;
    require_private(&dir)?;
    // Also cover a concurrent creator that has not synced the new directory's
    // entry. The atomic writer syncs both the receipt and its own directory.
    parent.sync_all()?;

    let id = blake3::hash(token.as_bytes()).to_hex();
    let name = format!("{alias}-{id}.receipt");
    let text = format!("{token}\n");
    match harw_fsutil::write_atomic_at_with_outcome(
        dir.as_fd(),
        OsStr::new(&name),
        text.as_bytes(),
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(state_dir.join(RECEIPT_DIR).join(name)),
        AtomicWriteOutcome::DurabilityUncertain(error) => Err(error),
    }
}

fn require_private(file: &File) -> io::Result<()> {
    ensure_owned_directory(file)?;
    if file.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "receipt directory must be private",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn operator_command_receipts_remain_private_and_independently_recoverable() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700))?;
        let first = store(home.path(), "lab", "first-token")?;
        let second = store(home.path(), "lab", "second-token")?;
        assert_ne!(first, second);

        assert_eq!(fs::read_to_string(&first)?, "first-token\n");
        assert_eq!(fs::read_to_string(&second)?, "second-token\n");
        assert_eq!(fs::metadata(first)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(home.path().join(RECEIPT_DIR))?
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        Ok(())
    }

    #[test]
    fn operator_command_receipt_refuses_a_symlink_or_shared_directory() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(other.path(), fs::Permissions::from_mode(0o700))?;
        let receipt_dir = home.path().join(RECEIPT_DIR);
        std::os::unix::fs::symlink(other.path(), &receipt_dir)?;
        assert!(store(home.path(), "lab", "token").is_err());
        assert_eq!(fs::read_dir(other.path())?.count(), 0);

        fs::remove_file(&receipt_dir)?;
        fs::create_dir(&receipt_dir)?;
        fs::set_permissions(&receipt_dir, fs::Permissions::from_mode(0o755))?;
        assert!(store(home.path(), "lab", "token").is_err());
        assert_eq!(fs::read_dir(receipt_dir)?.count(), 0);
        Ok(())
    }
}
