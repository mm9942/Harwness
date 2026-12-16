//! Private durable receipts contain metadata only, never terminal output.

use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

use harw_protocol::operator_command::{valid_profile_cwd, valid_selector};
use harwness_sdk::{OperatorCommandClient, OperatorCommandReceipt, OperatorCommandStatus};
use serde::{Deserialize, Serialize};

use super::{MobileCommandError as Error, MobileCommandReceipt, MobileCommandStatus, Result};

const MAX_RECORD_BYTES: u64 = 8192;

pub(super) struct ReceiptStore {
    pub(super) dir: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredReceipt {
    pub(super) token: String,
    profile: String,
    cwd: String,
}

impl StoredReceipt {
    pub(super) fn new(receipt: &OperatorCommandReceipt, profile: &str, cwd: &str) -> Self {
        Self {
            token: receipt.token(),
            profile: profile.to_owned(),
            cwd: cwd.to_owned(),
        }
    }

    pub(super) fn id(&self) -> String {
        blake3::hash(self.token.as_bytes()).to_hex().to_string()
    }

    pub(super) fn summary(&self) -> MobileCommandReceipt {
        MobileCommandReceipt {
            id: self.id(),
            profile: self.profile.clone(),
            cwd: self.cwd.clone(),
        }
    }

    pub(super) fn receipt(&self) -> Result<OperatorCommandReceipt> {
        OperatorCommandReceipt::parse(&self.token).map_err(|_| Error::Storage)
    }

    pub(super) fn status(&self, status: OperatorCommandStatus) -> Result<MobileCommandStatus> {
        if status.receipt.token() != self.token
            || status.profile != self.profile
            || status.cwd != self.cwd
        {
            return Err(Error::OutcomeUnknown);
        }
        Ok(MobileCommandStatus {
            receipt: self.summary(),
            state: status.state.into(),
            exit_code: status.exit_code,
            signal: status.signal,
            stdout_bytes: status.stdout_bytes,
            stderr_bytes: status.stderr_bytes,
            stdout_truncated: status.stdout_truncated,
            stderr_truncated: status.stderr_truncated,
        })
    }
}

impl ReceiptStore {
    pub(super) fn new(parent: PathBuf) -> Result<Self> {
        if !parent.is_absolute() || !parent.is_dir() {
            return Err(Error::Storage);
        }
        Ok(Self {
            dir: parent.join("operator-command-receipts"),
        })
    }

    pub(super) fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn ensure_dir(&self) -> Result<()> {
        let parent = self.dir.parent().ok_or(Error::Storage)?;
        match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::Storage),
        }
        self.check_dir()?;
        // Flush the parent even if another run created the directory concurrently.
        sync_dir(parent)
    }

    fn check_dir(&self) -> Result<()> {
        let metadata = fs::symlink_metadata(&self.dir).map_err(|_| Error::Storage)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o777 != 0o700 {
            return Err(Error::Storage);
        }
        Ok(())
    }

    pub(super) fn save(&self, receipt: &StoredReceipt) -> Result<()> {
        let contents = serde_json::to_vec(receipt).map_err(|_| Error::Storage)?;
        if contents.len() as u64 > MAX_RECORD_BYTES {
            return Err(Error::Storage);
        }
        self.ensure_dir()?;
        let mut file = tempfile::NamedTempFile::new_in(&self.dir).map_err(|_| Error::Storage)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| Error::Storage)?;
        file.write_all(&contents).map_err(|_| Error::Storage)?;
        file.as_file().sync_all().map_err(|_| Error::Storage)?;
        file.persist_noclobber(self.path(&receipt.id()))
            .map_err(|_| Error::Storage)?;
        sync_dir(&self.dir)
    }

    pub(super) fn save_before<T>(
        &self,
        receipt: &StoredReceipt,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.save(receipt)?;
        operation()
    }

    pub(super) fn load(&self, client: &OperatorCommandClient, id: &str) -> Result<StoredReceipt> {
        if !valid_id(id) {
            return Err(Error::Invalid);
        }
        self.check_dir()?;
        self.read(client, id)
    }

    fn read(&self, client: &OperatorCommandClient, id: &str) -> Result<StoredReceipt> {
        let path = self.path(id);
        let metadata = fs::symlink_metadata(&path).map_err(|_| Error::Storage)?;
        if !metadata.is_file()
            || metadata.permissions().mode() & 0o777 != 0o600
            || metadata.len() > MAX_RECORD_BYTES
        {
            return Err(Error::Storage);
        }
        let mut bytes = Vec::new();
        File::open(path)
            .map_err(|_| Error::Storage)?
            .take(MAX_RECORD_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Storage)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(Error::Storage);
        }
        let entry: StoredReceipt = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
        if entry.id() != id
            || !valid_selector(&entry.profile)
            || !valid_profile_cwd(&entry.profile, &entry.cwd)
        {
            return Err(Error::Storage);
        }
        client.validate_receipt(&entry.receipt()?)?;
        Ok(entry)
    }

    pub(super) fn entries(
        &self,
        client: &OperatorCommandClient,
    ) -> Result<Vec<MobileCommandReceipt>> {
        let paths = match fs::read_dir(&self.dir) {
            Ok(paths) => paths,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(Error::Storage),
        };
        self.check_dir()?;
        let mut entries = Vec::new();
        for path in paths {
            let path = path.map_err(|_| Error::Storage)?;
            let name = path.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| valid_id(id))
            else {
                continue;
            };
            match self.read(client, id) {
                Ok(entry) => entries.push((
                    path.metadata().ok().and_then(|m| m.modified().ok()),
                    entry.summary(),
                )),
                Err(Error::ForeignSource) => {}
                Err(error) => return Err(error),
            }
        }
        entries
            .sort_by(|(time_a, a), (time_b, b)| time_b.cmp(time_a).then_with(|| a.id.cmp(&b.id)));
        Ok(entries.into_iter().map(|(_, entry)| entry).collect())
    }
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| Error::Storage)
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
