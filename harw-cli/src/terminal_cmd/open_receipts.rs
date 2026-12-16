//! Metadata journal for desktop terminal Open requests.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, read_dir_names,
    same_file_at, unlink_at, write_atomic_at_with_outcome,
};
use harw_session_remote::terminal::{TerminalProfileInfo, TerminalSize, TerminalSnapshot};
use harw_tui::app::remote_terminal::{SavedTerminalOpen, TerminalOpenRequest};
use rustix::fs::{AtFlags, linkat};
use serde::{Deserialize, Serialize};

const DIR: &str = "terminal-open-receipts";
const MAX_RECEIPTS: usize = 32;
const MAX_BYTES: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Caller {
    pub(super) profile: String,
    pub(super) node: String,
    pub(super) pin: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub(super) alias: String,
    pub(super) endpoint: String,
    pub(super) node: String,
    pub(super) pin: String,
    pub(super) caller: Caller,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) binding: Binding,
    pub(super) request_id: String,
    pub(super) profile: String,
    pub(super) account: String,
    size: TerminalSize,
    created: u64,
    confirmed: bool,
}

impl Record {
    pub(super) fn new(binding: Binding, request: &TerminalOpenRequest) -> Self {
        Self {
            binding,
            request_id: request.request_id.clone(),
            profile: request.profile.clone(),
            account: request.account.clone(),
            size: request.size,
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            confirmed: false,
        }
    }

    pub(super) fn projection(&self) -> SavedTerminalOpen {
        SavedTerminalOpen {
            alias: self.binding.alias.clone(),
            node: self.binding.node.clone(),
            request: TerminalOpenRequest {
                request_id: self.request_id.clone(),
                profile: self.profile.clone(),
                account: self.account.clone(),
                size: self.size,
            },
            confirmed: self.confirmed,
        }
    }

    pub(super) fn permits_profile(&self, profiles: &[TerminalProfileInfo]) -> bool {
        profiles
            .iter()
            .any(|entry| entry.id == self.profile && entry.account == self.account)
    }

    pub(super) fn matches_snapshot(&self, snapshot: &TerminalSnapshot) -> bool {
        // List reports the current dimensions. The broker binds the original
        // dimensions when it reserves this request ID, before starting the PTY.
        self.request_id == snapshot.open_request_id && self.profile == snapshot.profile
    }

    pub(super) fn require_binding(&self, binding: &Binding) -> Result<(), String> {
        (self.binding == *binding).then_some(()).ok_or_else(|| {
            "The saved Open belongs to a different alias, route, peer pin or enrolled caller."
                .into()
        })
    }
}

pub(super) struct Store {
    dir: File,
    _lock: File,
}

impl Store {
    pub(super) fn open(home: &Path, profile: &str, create: bool) -> io::Result<Option<Self>> {
        let home = File::from(open_dir_nofollow(home)?);
        ensure_owned_directory(&home)?;
        let profiles = open_dir_at(home.as_fd(), Path::new("profiles"))?;
        ensure_owned_directory(&profiles)?;
        let parent = open_dir_at(profiles.as_fd(), Path::new(profile))?;
        ensure_owned_directory(&parent)?;
        if create {
            mkdir_at(parent.as_fd(), Path::new(DIR), 0o700)?;
        }
        let dir = match open_dir_at(parent.as_fd(), Path::new(DIR)) {
            Ok(dir) => dir,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        ensure_owned_directory(&dir)?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "terminal receipt directory must be private",
            ));
        }
        let lock = open_beneath(
            dir.as_fd(),
            Path::new("lock"),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "terminal receipt journal is busy",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(dir.as_fd(), Path::new("lock"), &lock)? {
            return Err(io::Error::other("terminal receipt lock changed"));
        }
        if create {
            parent.sync_all()?;
        }
        Ok(Some(Self { dir, _lock: lock }))
    }

    pub(super) fn get(&self, id: &str) -> io::Result<Record> {
        let name = record_name(id)?;
        let file = open_beneath(self.dir.as_fd(), Path::new(&name), OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("terminal receipt exceeds its size limit"));
        }
        let receipt: Record = serde_json::from_slice(&bytes)?;
        if receipt.request_id != id {
            return Err(io::Error::other(
                "terminal receipt does not match its saved ID",
            ));
        }
        Ok(receipt)
    }

    pub(super) fn records(&self) -> io::Result<Vec<Record>> {
        let mut records = Vec::new();
        for name in read_dir_names(self.dir.as_fd())? {
            let Some(name) = name.to_str() else {
                return Err(io::Error::other("invalid terminal receipt name"));
            };
            if name == "lock" || name.starts_with('.') {
                continue;
            }
            let id = name
                .strip_suffix(".json")
                .ok_or_else(|| io::Error::other("invalid terminal receipt name"))?;
            if records.len() >= MAX_RECEIPTS {
                return Err(io::Error::other("terminal receipt count exceeds its limit"));
            }
            records.push(self.get(id)?);
        }
        records.sort_by_key(|record| (record.confirmed, std::cmp::Reverse(record.created)));
        Ok(records)
    }

    pub(super) fn reserve(&self, receipt: &Record) -> io::Result<()> {
        let name = record_name(&receipt.request_id)?;
        let records = self.records()?;
        if records
            .iter()
            .any(|old| old.request_id == receipt.request_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "terminal Open request is already saved",
            ));
        }
        let bytes = encode(receipt)?;
        if records.len() >= MAX_RECEIPTS {
            let evict = records
                .iter()
                .filter(|old| old.confirmed)
                .min_by_key(|old| old.created)
                .ok_or_else(|| {
                    io::Error::other("terminal Open journal is full of unconfirmed requests")
                })?;
            let old = record_name(&evict.request_id)?;
            unlink_at(self.dir.as_fd(), Path::new(&old))?;
            self.dir.sync_all()?;
        }
        // A crash before publication can leave staging metadata but no Open
        // was permitted. The exclusive lock excludes a concurrent writer.
        for entry in read_dir_names(self.dir.as_fd())? {
            if entry
                .to_str()
                .and_then(|entry| entry.strip_prefix(".stage-"))
                .is_some_and(|id| record_name(id).is_ok())
            {
                unlink_at(self.dir.as_fd(), Path::new(&entry))?;
            }
        }
        let staging = format!(".stage-{}", receipt.request_id);
        let mut file = open_beneath(
            self.dir.as_fd(),
            Path::new(&staging),
            OpenMode::write_create_new(0o600),
        )?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            // Hard-link publication is descriptor-relative and refuses an
            // existing canonical receipt instead of replacing its evidence.
            linkat(
                self.dir.as_fd(),
                staging.as_str(),
                self.dir.as_fd(),
                name.as_str(),
                AtFlags::empty(),
            )?;
            Ok::<(), io::Error>(())
        })();
        let cleanup = unlink_at(self.dir.as_fd(), Path::new(&staging));
        result?;
        cleanup?;
        self.dir.sync_all()
    }

    pub(super) fn confirm(&self, id: &str, binding: &Binding) -> Result<(), String> {
        let mut receipt = self.get(id).map_err(store_error)?;
        receipt.require_binding(binding)?;
        if receipt.confirmed {
            return Ok(());
        }
        receipt.confirmed = true;
        let name = record_name(&receipt.request_id).map_err(store_error)?;
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(&name),
            &encode(&receipt).map_err(store_error)?,
            AtomicWriteOptions::private(),
        )
        .map_err(store_error)?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(store_error(error)),
        }
    }
}

fn encode(receipt: &Record) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(receipt)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("terminal receipt exceeds its size limit"));
    }
    Ok(bytes)
}

fn record_name(id: &str) -> io::Result<String> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid terminal Open request ID",
        ));
    }
    Ok(format!("{id}.json"))
}

pub(super) fn store_error(error: io::Error) -> String {
    format!("Terminal Open receipt storage: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_session_remote::terminal::{TerminalHandle, TerminalState};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn home() -> io::Result<tempfile::TempDir> {
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join("profiles/enrolled"))?;
        Ok(home)
    }

    fn binding() -> Binding {
        Binding {
            alias: "original-worker".into(),
            endpoint: "original-route-digest".into(),
            node: "original-node".into(),
            pin: "original-server-pin".into(),
            caller: Caller {
                profile: "enrolled".into(),
                node: "caller-node".into(),
                pin: "caller-pin".into(),
            },
        }
    }

    fn record(n: usize) -> Record {
        Record::new(
            binding(),
            &TerminalOpenRequest {
                request_id: format!("{n:032x}"),
                account: "terminal-account".into(),
                profile: "terminal-profile".into(),
                size: TerminalSize { rows: 24, cols: 80 },
            },
        )
    }

    fn snapshot(row: &Record) -> TerminalSnapshot {
        TerminalSnapshot {
            handle: TerminalHandle {
                id: "11111111111111111111111111111111".into(),
                epoch: 2,
            },
            profile: row.profile.clone(),
            open_request_id: row.request_id.clone(),
            state: TerminalState::Detached,
            size: TerminalSize {
                rows: 35,
                cols: 100,
            },
            input_offset: 300,
            output_start: 100,
            output_end: 200,
            exit_code: None,
            signal: None,
        }
    }

    #[test]
    fn lost_open_reply_survives_reopen_and_only_positive_original_metadata_confirms() -> TestResult
    {
        let home = home()?;
        let before = record(1);
        assert!(Store::open(home.path(), "enrolled", false)?.is_none());
        Store::open(home.path(), "enrolled", true)?
            .ok_or("missing store")?
            .reserve(&before)?;
        let reopened = Store::open(home.path(), "enrolled", false)?.ok_or("missing store")?;
        let saved = reopened.get(&before.request_id)?;
        assert_eq!(saved.projection().request, before.projection().request);
        saved.require_binding(&binding())?;
        let no_receipts: [TerminalSnapshot; 0] = [];
        assert!(!no_receipts.iter().any(|row| saved.matches_snapshot(row)));
        assert!(!reopened.get(&before.request_id)?.confirmed);
        let mut other_profile = snapshot(&saved);
        other_profile.profile = "different-profile".into();
        assert!(!saved.matches_snapshot(&other_profile));

        let accepted = snapshot(&saved);
        assert!(saved.matches_snapshot(&accepted));
        assert_ne!(saved.projection().request.size, accepted.size);
        reopened.confirm(&saved.request_id, &binding())?;
        drop(reopened);
        let confirmed = Store::open(home.path(), "enrolled", false)?
            .ok_or("missing store")?
            .get(&saved.request_id)?;
        assert!(confirmed.confirmed);
        assert_eq!(confirmed.projection().request, before.projection().request);
        Ok(())
    }

    #[test]
    fn receipt_cannot_move_to_another_alias_route_pin_caller_or_account() -> TestResult {
        let row = record(2);
        let cases: [fn(&mut Binding); 6] = [
            |source| source.alias = "other-alias".into(),
            |source| source.endpoint = "other-locator".into(),
            |source| source.pin = "rotated-peer-key".into(),
            |source| source.caller.node = "other-caller".into(),
            |source| source.caller.pin = "rotated-caller-key".into(),
            |source| source.caller.profile = "other-enrollment".into(),
        ];
        for mutate in cases {
            let mut selected = binding();
            mutate(&mut selected);
            assert!(row.require_binding(&selected).is_err());
        }
        let mut granted = TerminalProfileInfo {
            id: row.profile.clone(),
            account: row.account.clone(),
        };
        assert!(row.permits_profile(std::slice::from_ref(&granted)));
        granted.account = "other-account".into();
        assert!(!row.permits_profile(&[granted]));
        Ok(())
    }

    #[test]
    fn duplicate_open_reservation_never_replaces_the_original_request() -> TestResult {
        let home = home()?;
        let store = Store::open(home.path(), "enrolled", true)?.ok_or("missing store")?;
        let original = record(3);
        store.reserve(&original)?;
        let mut changed = record(3);
        changed.account = "other-account".into();
        assert_eq!(
            store
                .reserve(&changed)
                .err()
                .ok_or("duplicate accepted")?
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(store.get(&original.request_id)?.account, original.account);
        Ok(())
    }

    #[test]
    fn terminal_open_journal_refuses_symlinks_and_preserves_every_unconfirmed_receipt() -> TestResult
    {
        let home = home()?;
        let other = tempfile::tempdir()?;
        let destination = home.path().join("profiles/enrolled").join(DIR);
        std::os::unix::fs::symlink(other.path(), &destination)?;
        assert!(Store::open(home.path(), "enrolled", true).is_err());
        assert_eq!(std::fs::read_dir(other.path())?.count(), 0);
        std::fs::remove_file(destination)?;
        let store = Store::open(home.path(), "enrolled", true)?.ok_or("missing store")?;
        for idx in 0..MAX_RECEIPTS {
            store.reserve(&record(idx))?;
        }
        assert!(store.reserve(&record(MAX_RECEIPTS)).is_err());
        assert_eq!(store.records()?.len(), MAX_RECEIPTS);
        let first = record(0);
        store.confirm(&first.request_id, &binding())?;
        store.reserve(&record(MAX_RECEIPTS))?;
        assert!(store.get(&first.request_id).is_err());
        assert!(store.records()?.iter().all(|row| !row.confirmed));
        Ok(())
    }
}
