//! Two independently sealed, instance-local journals. A reminder must still
//! work when conversational initiative is off or its policy is unavailable.

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use super::policy::{Outbox, State};
use crate::{
    personal_uia_grant::Target, personal_uia_lifecycle::retirement::Holding,
    personal_uia_memory::custody, personal_uia_provision::open_private,
};

const MAX_CIPHERTEXT: u64 = 8 * 1024 * 1024;
pub(super) const MAX_PLAINTEXT: usize = 2 * 1024 * 1024;

pub(super) trait Journal: Default + Serialize + DeserializeOwned {
    const PURPOSE: &'static str;
    const FILE: &'static str;
    const LOCK: &'static str;
    fn valid(&self) -> bool;
    fn valid_for(&self, _instance: &AssistantInstanceKey) -> bool {
        self.valid()
    }
}

pub(super) struct Transaction<'a, T: Journal> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
    pub data: T,
}

impl<'a, T: Journal> Transaction<'a, T> {
    pub fn begin(instance: &'a File, key: &'a AssistantInstanceKey) -> Result<Self, HostError> {
        let lock = exclusive(instance, T::LOCK)?;
        let data = read(instance, key)?;
        Ok(Self {
            instance,
            key,
            lock,
            data,
        })
    }

    /// The caller can record a publication intent and then its exact receipt
    /// under the same lock, excluding a competing pause/withdrawal in between.
    pub fn save(&self) -> Result<(), HostError> {
        self.save_between(jiff::Timestamp::MIN, jiff::Timestamp::MAX)
    }

    /// Check the clock again at rename, after key access, encryption and
    /// writing the temporary file. The caller still holds authority locks.
    pub fn save_between(
        &self,
        earliest: jiff::Timestamp,
        deadline: jiff::Timestamp,
    ) -> Result<(), HostError> {
        self.save_guarded(earliest, deadline, || true)
    }

    pub fn save_guarded(
        &self,
        earliest: jiff::Timestamp,
        deadline: jiff::Timestamp,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !self.data.valid_for(self.key) {
            return Err(invalid());
        }
        let clear = Zeroizing::new(serde_json::to_vec(&self.data).map_err(|_| invalid())?);
        if clear.len() > MAX_PLAINTEXT {
            return Err(invalid());
        }
        let bytes = custody::seal(self.instance, T::PURPOSE, &scope::<T>(self.key)?, &clear)?;
        if bytes.len() as u64 > MAX_CIPHERTEXT
            || self.lock.metadata()?.nlink() != 1
            || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
        {
            return Err(invalid());
        }
        match write_atomic_at_checked(
            self.instance.as_fd(), OsStr::new(T::FILE), &bytes, AtomicWriteOptions::private(),
            || {
                let now = jiff::Timestamp::now();
                if now < earliest || now >= deadline
                    || self.lock.metadata()?.nlink() != 1
                    || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
                    || !authorized()
                    || jiff::Timestamp::now() >= deadline
                {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Speicherstatus der Personal-UIA-Zustellung unklar. Dieselbe Ereignis-ID erneut prüfen.".into(),
            )),
        }
    }
}

fn scope<T: Journal>(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.inbox/v1", T::PURPOSE, T::FILE, key))
        .map_err(|_| invalid())
}

pub(super) fn read<T: Journal>(
    instance: &File,
    key: &AssistantInstanceKey,
) -> Result<T, HostError> {
    require_private(instance)?;
    let path = Path::new(T::FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(T::default()),
        Some(EntryType::File) => {}
        Some(_) => return Err(invalid()),
    }
    let file = open_beneath(instance.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_CIPHERTEXT {
        return Err(invalid());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 != meta.len() || !same_file_at(instance.as_fd(), path, &file)? {
        return Err(invalid());
    }
    let clear = custody::open(instance, T::PURPOSE, &scope::<T>(key)?, &sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(invalid());
    }
    let data: T = serde_json::from_slice(&clear).map_err(|_| invalid())?;
    data.valid_for(key).then_some(data).ok_or_else(invalid)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn exclusive(instance: &File, name: &str) -> Result<File, HostError> {
    require_private(instance)?;
    let path = Path::new(name);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(invalid());
    }
    let lock = open_beneath(
        instance.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("Personal-UIA-Zustellung belegt.".into()))?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(instance.as_fd(), path, &lock)? {
        return Err(invalid());
    }
    Ok(lock)
}

pub(super) fn invalid() -> HostError {
    HostError::Storage("Die Personal-UIA-Zustellung ist nicht verfügbar.".into())
}

impl Target {
    /// What a retirement ends or keeps of the outreach. This takes no lock.
    pub(crate) fn outreach_holdings(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<Holding>, HostError> {
        holdings(&open_private(&self.instance_dir())?, &record.instance)
    }

    /// Stop the outreach and withdraw its sharing for a retirement.
    pub(crate) fn stop_outreach(&self, record: &PersonalUiaRecord) -> Result<(), HostError> {
        stop(&open_private(&self.instance_dir())?, &record.instance)
    }
}

fn holdings(instance: &File, key: &AssistantInstanceKey) -> Result<Vec<Holding>, HostError> {
    let outbox: Outbox = read(instance, key)?;
    let mut rows = Vec::new();
    if outbox.enabled {
        rows.push(Holding {
            revision: Some(outbox.revision),
            ..Holding::ends("outreach_policy", "outreach")
        });
    }
    for event in &outbox.events {
        let id = event.occurrence.to_string();
        match &event.state {
            State::Queued => rows.push(Holding {
                state: Some("queued"),
                ..Holding::ends("outreach_event", id)
            }),
            State::Composing { .. } => rows.push(Holding {
                state: Some("composing"),
                ..Holding::ends("outreach_event", id)
            }),
            // The message may already be in the transcript. It is neither
            // repeated nor reported as cancelled.
            State::Publishing { .. } => rows.push(Holding {
                state: Some("uncertain"),
                ..Holding::kept("outreach_event", id)
            }),
            State::Published { .. } | State::Suppressed { .. } => {}
        }
    }
    for index in 1..=outbox.sharing.len() {
        rows.push(Holding {
            revision: Some(outbox.revision),
            ..Holding::ends("outreach_sharing", index.to_string())
        });
    }
    Ok(rows)
}

fn stop(instance: &File, key: &AssistantInstanceKey) -> Result<(), HostError> {
    if entry_type_at(instance.as_fd(), Path::new(Outbox::FILE))?.is_none() {
        return Ok(());
    }
    let mut journal = Transaction::<Outbox>::begin(instance, key)?;
    let data = &mut journal.data;
    if !data.enabled
        && data.sharing.is_empty()
        && !data.events.iter().any(|event| event.state.cancellable())
    {
        return Ok(());
    }
    data.stop();
    data.sharing.clear();
    data.advance()?;
    journal.save()
}

#[cfg(test)]
mod tests {
    use std::{fs::Permissions, num::NonZeroU64, os::unix::fs::PermissionsExt as _};

    use harw_types::ContentDigest;
    use jiff::Timestamp;

    use super::super::tests::{approved, fixture, timing};
    use super::*;
    use crate::personal_uia_lifecycle::retirement::After;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn retirement_stops_waiting_events_and_keeps_an_uncertain_publication() -> TestResult {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let instance = open_private(root.path())?;
        let key = fixture()?.0.instance;
        assert!(holdings(&instance, &key)?.is_empty());
        stop(&instance, &key)?;
        assert_eq!(std::fs::read_dir(root.path())?.count(), 0);

        let now = Timestamp::now();
        let mut journal = Transaction::<Outbox>::begin(&instance, &key)?;
        let started = journal
            .data
            .issue(approved("sketch", now)?, timing(now)?, now)?;
        journal
            .data
            .issue(approved("garden", now)?, timing(now)?, now)?;
        let index = journal.data.index(started)?;
        let event = &mut journal.data.events[index];
        event.attempted_at = Some(event.created_at);
        event.state = State::Publishing {
            epoch: NonZeroU64::MIN,
            text_digest: ContentDigest::of(b"text"),
        };
        journal.save()?;
        drop(journal);

        let rows = holdings(&instance, &key)?;
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows.iter().filter(|row| row.after == After::Ends).count(),
            2
        );
        for _ in 0..2 {
            stop(&instance, &key)?;
            let rows = holdings(&instance, &key)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, started.to_string());
            assert_eq!(rows[0].state, Some("uncertain"));
            assert!(rows[0].after == After::Kept);
        }
        Ok(())
    }
}
