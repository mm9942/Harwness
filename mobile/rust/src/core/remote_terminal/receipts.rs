//! Private recovery metadata. No terminal input or output is written here.

use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use super::{MobileTerminalError as Error, MobileTerminalReceipt, Result};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) server: String,
    pub(super) server_pin: String,
    pub(super) caller: String,
    pub(super) caller_pin: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    scope: Scope,
    receipt: MobileTerminalReceipt,
}

pub(super) struct Receipts {
    directory: PathBuf,
    scope: Scope,
}

impl Receipts {
    pub(super) fn new(parent: PathBuf, scope: Scope) -> Result<Self> {
        if !parent.is_absolute() || !parent.is_dir() {
            return Err(Error::Storage);
        }
        Ok(Self {
            directory: parent.join("terminal-open-receipts"),
            scope,
        })
    }

    pub(super) fn save_before<T>(
        &self,
        receipt: &MobileTerminalReceipt,
        dispatch: impl FnOnce() -> T,
    ) -> Result<T> {
        self.save(receipt)?;
        Ok(dispatch())
    }

    fn save(&self, receipt: &MobileTerminalReceipt) -> Result<()> {
        if !valid_id(&receipt.request_id) {
            return Err(Error::Storage);
        }
        match fs::DirBuilder::new().mode(0o700).create(&self.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::Storage),
        }
        self.check_dir()?;
        let parent = self.directory.parent().ok_or(Error::Storage)?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| Error::Storage)?;
        let bytes = serde_json::to_vec(&Record {
            scope: self.scope.clone(),
            receipt: receipt.clone(),
        })
        .map_err(|_| Error::Storage)?;
        let mut file =
            tempfile::NamedTempFile::new_in(&self.directory).map_err(|_| Error::Storage)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| Error::Storage)?;
        file.write_all(&bytes).map_err(|_| Error::Storage)?;
        file.as_file().sync_all().map_err(|_| Error::Storage)?;
        file.persist_noclobber(self.directory.join(format!("{}.json", receipt.request_id)))
            .map_err(|_| Error::Storage)?;
        File::open(&self.directory)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| Error::Storage)
    }

    pub(super) fn list(&self) -> Result<Vec<MobileTerminalReceipt>> {
        let paths = match fs::read_dir(&self.directory) {
            Ok(paths) => paths,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(Error::Storage),
        };
        self.check_dir()?;
        let mut receipts = Vec::new();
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
            let metadata = fs::symlink_metadata(path.path()).map_err(|_| Error::Storage)?;
            if !metadata.is_file()
                || metadata.permissions().mode() & 0o777 != 0o600
                || metadata.len() > 4096
            {
                return Err(Error::Storage);
            }
            let mut bytes = Vec::new();
            File::open(path.path())
                .map_err(|_| Error::Storage)?
                .take(4097)
                .read_to_end(&mut bytes)
                .map_err(|_| Error::Storage)?;
            if bytes.len() > 4096 {
                return Err(Error::Storage);
            }
            let record: Record = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
            if record.receipt.request_id != id {
                return Err(Error::Storage);
            }
            if record.scope == self.scope {
                receipts.push((metadata.modified().ok(), record.receipt));
            }
        }
        receipts.sort_by(|(a, _), (b, _)| b.cmp(a));
        Ok(receipts.into_iter().map(|(_, receipt)| receipt).collect())
    }

    fn check_dir(&self) -> Result<()> {
        let metadata = fs::symlink_metadata(&self.directory).map_err(|_| Error::Storage)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o777 != 0o700 {
            return Err(Error::Storage);
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_terminal_receipt_is_durable_before_dispatch_and_scoped_to_both_pins() {
        let dir = tempfile::tempdir().unwrap();
        let scope = Scope {
            server: "server".into(),
            server_pin: "original".into(),
            caller: "phone".into(),
            caller_pin: "phone-pin".into(),
        };
        let store = Receipts::new(dir.path().into(), scope.clone()).unwrap();
        let receipt = MobileTerminalReceipt {
            request_id: "01".repeat(16),
            node_id: "server".into(),
            profile: "ops".into(),
            account: "nonroot".into(),
            rows: 24,
            cols: 80,
        };
        let invoked = std::cell::Cell::new(0);
        assert_eq!(
            store.save_before(&receipt, || {
                assert_eq!(store.list().unwrap(), vec![receipt.clone()]);
                invoked.set(invoked.get() + 1);
            }),
            Ok(())
        );
        assert_eq!(
            store.save_before(&receipt, || invoked.set(invoked.get() + 1)),
            Err(Error::Storage)
        );
        assert_eq!(invoked.get(), 1);
        for scope in [
            Scope {
                server_pin: "changed".into(),
                ..scope.clone()
            },
            Scope {
                caller_pin: "rotated".into(),
                ..scope
            },
        ] {
            assert!(
                Receipts::new(dir.path().into(), scope)
                    .unwrap()
                    .list()
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
