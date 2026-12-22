//! One sealed file per assistant with the days of [`super::model`]. It is
//! derived data. Losing it changes no reply and no schedule.

use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::HostError;
use zeroize::Zeroizing;

use super::model::{Day, Stored, merge_days};
use crate::personal_uia_memory::custody;

const PURPOSE: &str = "turn-metrics";
pub(super) const FILE: &str = "turn-metrics-v1.sealed";
const LOCK: &str = ".turn-metrics.lock";
const MAX_CIPHERTEXT: u64 = 2 * 1024 * 1024;
const MAX_PLAINTEXT: usize = 512 * 1024;
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

fn unavailable() -> HostError {
    HostError::Storage("Personal UIA measurements are unavailable".into())
}

/// Add these days to the stored ones. Blocks. After an error nothing was
/// added.
pub(super) fn add(
    instance: &File,
    key: &AssistantInstanceKey,
    days: &[Day],
) -> Result<(), HostError> {
    let lock = lock(instance)?;
    // A damaged older file is replaced instead of blocking every later save.
    let mut stored = match sealed(instance)? {
        Some(bytes) => decode(instance, key, &bytes).unwrap_or_default(),
        None => Stored::default(),
    };
    merge_days(&mut stored.days, days);
    if !stored.valid() {
        return Err(unavailable());
    }
    let clear = Zeroizing::new(serde_json::to_vec(&stored).map_err(|_| unavailable())?);
    if clear.len() > MAX_PLAINTEXT {
        return Err(unavailable());
    }
    let bytes = custody::seal(instance, PURPOSE, &scope(key)?, &clear)?;
    if bytes.len() as u64 > MAX_CIPHERTEXT {
        return Err(unavailable());
    }
    match write_atomic_at_checked(
        instance.as_fd(),
        OsStr::new(FILE),
        &bytes,
        AtomicWriteOptions::private(),
        || {
            if holds(instance, &lock)? {
                Ok(())
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        },
    )? {
        // The new file is in place in both cases. An error here would add the
        // same values a second time.
        AtomicWriteOutcome::Committed | AtomicWriteOutcome::DurabilityUncertain(_) => Ok(()),
    }
}

/// None means that nothing was recorded yet. A damaged file is an error.
pub(super) fn read(
    instance: &File,
    key: &AssistantInstanceKey,
) -> Result<Option<Stored>, HostError> {
    require_private(instance)?;
    sealed(instance)?
        .map(|bytes| decode(instance, key, &bytes))
        .transpose()
}

/// Waits only for a few short polls and then reports `Busy`.
fn lock(instance: &File) -> Result<File, HostError> {
    require_private(instance)?;
    let path = Path::new(LOCK);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(unavailable());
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
    for attempt in 1.. {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if attempt < LOCK_TRIES => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(HostError::Busy("Personal UIA measurements are busy".into()));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    if !holds(instance, &lock)? {
        return Err(unavailable());
    }
    Ok(lock)
}

fn holds(instance: &File, lock: &File) -> io::Result<bool> {
    Ok(lock.metadata()?.nlink() == 1 && same_file_at(instance.as_fd(), Path::new(LOCK), lock)?)
}

fn scope(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.turn-metrics/v1", FILE, key)).map_err(|_| unavailable())
}

/// The stored bytes, at most one more than allowed.
fn sealed(instance: &File) -> Result<Option<Vec<u8>>, HostError> {
    let path = Path::new(FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(None),
        Some(EntryType::File) => {}
        Some(_) => return Err(unavailable()),
    }
    let open = || open_beneath(instance.as_fd(), path, OpenMode::read_only());
    let mut file = open()?;
    // A reader holds no lock. A file that was just replaced has no link left,
    // and one more try finds its successor.
    if file.metadata()?.nlink() == 0 {
        file = open()?;
    }
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(unavailable());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    Ok(Some(sealed))
}

fn decode(instance: &File, key: &AssistantInstanceKey, sealed: &[u8]) -> Result<Stored, HostError> {
    if sealed.len() as u64 > MAX_CIPHERTEXT {
        return Err(unavailable());
    }
    let clear = custody::open(instance, PURPOSE, &scope(key)?, sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(unavailable());
    }
    let stored: Stored = serde_json::from_slice(&clear).map_err(|_| unavailable())?;
    stored.valid().then_some(stored).ok_or_else(unavailable)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{super::model::MAX_DAYS, *};
    use crate::{
        personal_uia_policy::tests::{TestResult, instance},
        personal_uia_provision::{STORE, open_private},
    };

    fn day(number: i8, messages: u64) -> Day {
        let mut day = Day::new(jiff::civil::date(2026, 3, number));
        day.messages = messages;
        day
    }

    #[test]
    fn days_add_up_and_only_the_newest_stay() -> TestResult {
        let (_root, remote, assistant) = instance()?;
        let directory = open_private(&remote.join(STORE))?;
        let key = &assistant.instance;
        assert_eq!(read(&directory, key)?, None);
        // The read creates no file.
        assert!(!remote.join(STORE).join(FILE).exists());

        add(&directory, key, &[day(1, 2)])?;
        add(&directory, key, &[day(1, 3), day(2, 1)])?;
        let stored = read(&directory, key)?.ok_or("measurements missing")?;
        assert_eq!(stored.days, [day(1, 5), day(2, 1)]);

        let more: Vec<Day> = (3..=20).map(|number| day(number, 1)).collect();
        add(&directory, key, &more)?;
        let stored = read(&directory, key)?.ok_or("measurements missing")?;
        assert_eq!(stored.days.len(), MAX_DAYS);
        assert_eq!(stored.days.first(), Some(&day(7, 1)));

        let sealed = std::fs::read(remote.join(STORE).join(FILE))?;
        let sealed = String::from_utf8_lossy(&sealed);
        assert!(!sealed.contains(key.instance_id.as_str()) && !sealed.contains("messages"));
        Ok(())
    }

    #[test]
    fn a_damaged_file_is_unreadable_until_the_next_save_replaces_it() -> TestResult {
        let (_root, remote, assistant) = instance()?;
        let directory = open_private(&remote.join(STORE))?;
        let key = &assistant.instance;
        add(&directory, key, &[day(1, 2)])?;
        // Overwritten in place, so the file stays private.
        std::fs::write(remote.join(STORE).join(FILE), b"{}")?;
        assert!(read(&directory, key).is_err());
        add(&directory, key, &[day(2, 1)])?;
        let stored = read(&directory, key)?.ok_or("measurements missing")?;
        assert_eq!(stored.days, [day(2, 1)]);
        Ok(())
    }
}
