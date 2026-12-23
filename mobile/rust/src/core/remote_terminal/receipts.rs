//! Private recovery metadata. No terminal input or output is written here.

use std::{
    fs::{self, File},
    io::{Read, Write},
    os::fd::AsFd,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, open_beneath, open_dir_nofollow, read_dir_names, same_file_at,
};
use serde::{Deserialize, Serialize};

use super::{MobileTerminalError as Error, MobileTerminalReceipt, Result};

const MAX_RECORD_BYTES: u64 = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) server: String,
    pub(super) server_pin: String,
    pub(super) caller: String,
    pub(super) caller_pin: String,
    /// Absent only for static peers. A legacy record never becomes valid
    /// under a managed enrollment just because both key pins still match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) enrollment: Option<harw_types::ContentDigest>,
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
    pub(super) recovery_scope: harw_types::ContentDigest,
}

impl Receipts {
    pub(super) fn new(parent: PathBuf, scope: Scope) -> Result<Self> {
        if !parent.is_absolute() || !parent.is_dir() {
            return Err(Error::Storage);
        }
        let binding = serde_json::to_vec(&scope).map_err(|_| Error::Storage)?;
        Ok(Self {
            directory: parent.join("terminal-open-receipts"),
            scope,
            recovery_scope: harw_types::ContentDigest::of(&binding),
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
        if !valid_id(&receipt.request_id) || receipt.node_id != self.scope.server {
            return Err(Error::Storage);
        }
        match fs::DirBuilder::new().mode(0o700).create(&self.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::Storage),
        }
        let directory = self.open_directory().map_err(|_| Error::Storage)?;
        let parent = self.directory.parent().ok_or(Error::Storage)?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| Error::Storage)?;
        let bytes = serde_json::to_vec(&Record {
            scope: self.scope.clone(),
            receipt: receipt.clone(),
        })
        .map_err(|_| Error::Storage)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(Error::Storage);
        }
        let mut file =
            tempfile::NamedTempFile::new_in(&self.directory).map_err(|_| Error::Storage)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| Error::Storage)?;
        file.write_all(&bytes).map_err(|_| Error::Storage)?;
        file.as_file().sync_all().map_err(|_| Error::Storage)?;
        let name = format!("{}.json", receipt.request_id);
        let written = file
            .persist_noclobber(self.directory.join(&name))
            .map_err(|_| Error::Storage)?;
        if !same_file_at(directory.as_fd(), Path::new(&name), &written)
            .map_err(|_| Error::Storage)?
        {
            return Err(Error::Storage);
        }
        directory.sync_all().map_err(|_| Error::Storage)
    }

    pub(super) fn list(&self) -> Result<Vec<MobileTerminalReceipt>> {
        let directory = match self.open_directory() {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(Error::Storage),
        };
        let owner = directory.metadata().map_err(|_| Error::Storage)?.uid();
        let mut receipts = Vec::new();
        let mut unreadable = false;
        for name in read_dir_names(directory.as_fd()).map_err(|_| Error::Storage)? {
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| valid_id(id))
            else {
                continue;
            };
            match Self::read(&directory, Path::new(&name), id, owner) {
                Ok((record, modified)) if record.scope == self.scope => {
                    receipts.push((modified, record.receipt));
                }
                Ok(_) => {}
                Err(_) => unreadable = true,
            }
        }
        if unreadable && receipts.is_empty() {
            return Err(Error::Storage);
        }
        receipts.sort_by(|(time_a, a), (time_b, b)| {
            time_b
                .cmp(time_a)
                .then_with(|| a.request_id.cmp(&b.request_id))
        });
        Ok(receipts.into_iter().map(|(_, receipt)| receipt).collect())
    }

    fn open_directory(&self) -> std::io::Result<File> {
        let directory = File::from(open_dir_nofollow(&self.directory)?);
        ensure_owned_directory(&directory)?;
        if directory.metadata()?.permissions().mode() & 0o777 != 0o700 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(directory)
    }

    fn read(
        directory: &File,
        name: &Path,
        id: &str,
        owner: u32,
    ) -> Result<(Record, Option<SystemTime>)> {
        let file = open_beneath(directory.as_fd(), name, OpenMode::read_only())
            .map_err(|_| Error::Storage)?;
        let metadata = file.metadata().map_err(|_| Error::Storage)?;
        if !metadata.is_file()
            || metadata.uid() != owner
            || metadata.permissions().mode() & 0o777 != 0o600
            || metadata.len() > MAX_RECORD_BYTES
        {
            return Err(Error::Storage);
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Storage)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(Error::Storage);
        }
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
        if record.receipt.request_id != id || record.receipt.node_id != record.scope.server {
            return Err(Error::Storage);
        }
        Ok((record, metadata.modified().ok()))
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
            enrollment: None,
        };
        let store = Receipts::new(dir.path().into(), scope.clone()).unwrap();
        let receipt = MobileTerminalReceipt {
            request_id: "01".repeat(16),
            node_id: "server".into(),
            profile: "ops".into(),
            account: "nonroot".into(),
            rows: 24,
            cols: 80,
            start_directory: None,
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
                enrollment: Some(harw_types::ContentDigest::of(b"new-enrollment")),
                ..scope.clone()
            },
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

    #[test]
    fn terminal_open_recovery_requires_the_original_enrollment_even_with_unchanged_pins() {
        let dir = tempfile::tempdir().unwrap();
        let original = Scope {
            server: "server".into(),
            server_pin: "original".into(),
            caller: "phone".into(),
            caller_pin: "phone-pin".into(),
            enrollment: Some(harw_types::ContentDigest::of(b"original")),
        };
        let receipt = MobileTerminalReceipt {
            request_id: "03".repeat(16),
            node_id: "server".into(),
            profile: "ops".into(),
            account: "nonroot".into(),
            rows: 24,
            cols: 80,
            start_directory: None,
        };
        let open = |scope| Receipts::new(dir.path().into(), scope).unwrap();
        open(original.clone()).save(&receipt).unwrap();
        assert_eq!(open(original.clone()).list().unwrap(), vec![receipt]);
        let binding = open(original.clone()).recovery_scope;
        assert_eq!(binding, open(original.clone()).recovery_scope);
        for enrollment in [None, Some(harw_types::ContentDigest::of(b"replacement"))] {
            let other = open(Scope {
                enrollment,
                ..original.clone()
            });
            assert_ne!(other.recovery_scope, binding);
            assert!(other.list().unwrap().is_empty());
        }
    }

    #[test]
    fn a_saved_start_folder_survives_and_older_records_stay_readable() {
        let dir = tempfile::tempdir().unwrap();
        let scope = Scope {
            server: "server".into(),
            server_pin: "original".into(),
            caller: "phone".into(),
            caller_pin: "phone-pin".into(),
            enrollment: None,
        };
        let chosen = MobileTerminalReceipt {
            request_id: "04".repeat(16),
            node_id: "server".into(),
            profile: "ops".into(),
            account: "nonroot".into(),
            rows: 24,
            cols: 80,
            start_directory: Some("/srv/project".into()),
        };
        let store = Receipts::new(dir.path().into(), scope.clone()).unwrap();
        store.save(&chosen).unwrap();
        let reopened = Receipts::new(dir.path().into(), scope).unwrap();
        assert_eq!(reopened.list().unwrap(), vec![chosen]);

        let id = "05".repeat(16);
        let old = format!(
            r#"{{"scope":{{"server":"server","server_pin":"original","caller":"phone","caller_pin":"phone-pin"}},"receipt":{{"request_id":"{id}","node_id":"server","profile":"ops","account":"nonroot","rows":24,"cols":80}}}}"#
        );
        let path = store.directory.join(format!("{id}.json"));
        fs::write(&path, &old).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = reopened.list().unwrap();
        let loaded = loaded.iter().find(|row| row.request_id == id).unwrap();
        assert_eq!(loaded.start_directory, None);

        // A receipt without a folder is still written exactly as before.
        fs::remove_file(&path).unwrap();
        store.save(loaded).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), old);
    }

    #[test]
    fn remote_terminal_receipt_listing_keeps_valid_rows_beside_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let store = Receipts::new(
            dir.path().into(),
            Scope {
                server: "server".into(),
                server_pin: "original".into(),
                caller: "phone".into(),
                caller_pin: "phone-pin".into(),
                enrollment: None,
            },
        )
        .unwrap();
        let receipt = MobileTerminalReceipt {
            request_id: "01".repeat(16),
            node_id: "server".into(),
            profile: "ops".into(),
            account: "nonroot".into(),
            rows: 24,
            cols: 80,
            start_directory: None,
        };
        store.save(&receipt).unwrap();
        let valid = store.directory.join(format!("{}.json", receipt.request_id));
        let broken = store.directory.join(format!("{}.json", "02".repeat(16)));
        fs::write(&broken, b"{").unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(store.list().unwrap(), vec![receipt]);
        fs::remove_file(valid).unwrap();
        assert_eq!(store.list(), Err(Error::Storage));
    }
}
