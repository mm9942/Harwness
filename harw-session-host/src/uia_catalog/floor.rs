//! The highest state of one instance that this installation has published.
//! It lives next to the record and only rises, so a record, grant or fact
//! which someone copies back from an older state is not accepted again. A
//! missing floor means no knowledge and is never created by a reader. A
//! damaged floor is an error, not a floor of zero.

use std::{collections::BTreeMap, fs::File, num::NonZeroU64, os::fd::AsFd as _, path::Path};

use harw_fsutil::{entry_type_at, unlink_at};
use harw_protocol::uia::{AssistantInstanceKey, MAX_INBOX_AVATAR_BYTES};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{
    CatalogEntry, MAX_RECORD_BYTES, PersonalUiaCatalog, PersonalUiaRecord, PersonalUiaState,
    SessionOwner, VERSION, avatar::scope,
};
use crate::HostError;

const MAX_FORGOTTEN_ROWS: usize = 16_384;
const MAX_FORGOTTEN_BYTES: usize = 2 * 1024 * 1024;

/// Owner choices beside a record that a backup may carry, with their bound.
/// The scope in the file name does not change with a revision.
const SIDECARS: [(&str, usize); 4] = [
    ("avatar", MAX_INBOX_AVATAR_BYTES + 8),
    ("policy", 64 * 1024),
    ("work", MAX_RECORD_BYTES),
    ("read", MAX_RECORD_BYTES),
];

/// What this installation knows about the past of one instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersonalUiaFloor {
    /// Zero while no write has recorded an epoch yet.
    pub coordinator_epoch: u64,
    pub config_revision: u64,
    pub retired: bool,
    pub restoring: bool,
    /// Zero without a restore. New device grants start above it.
    pub grant_revision: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Floor {
    version: u8,
    instance: ContentDigest,
    /// Zero = unknown.
    coordinator_epoch: u64,
    config_revision: u64,
    /// Digest of the encoded record at this floor.
    record: ContentDigest,
    /// The record that a pending write replaces.
    #[serde(default)]
    previous: Option<ContentDigest>,
    pending: bool,
    retired: bool,
    /// Set while a restore exchanges the data of this instance.
    #[serde(default)]
    restoring: Option<ContentDigest>,
}

impl Floor {
    fn of(record: &PersonalUiaRecord) -> Result<Self, HostError> {
        Ok(Self {
            version: VERSION,
            instance: instance_digest(&record.instance)?,
            coordinator_epoch: 0,
            config_revision: record.config_revision.get(),
            record: record_digest(record)?,
            previous: None,
            pending: false,
            retired: retired(record),
            restoring: None,
        })
    }

    fn admits(&self, record: &PersonalUiaRecord) -> Result<bool, HostError> {
        let digest = record_digest(record)?;
        if self.pending && self.previous == Some(digest) {
            return Ok(true);
        }
        let revision = record.config_revision.get();
        // An older build publishes without a floor, so a higher revision is
        // its successor and not a copy of the past.
        Ok((!self.retired || retired(record))
            && (revision > self.config_revision
                || (revision == self.config_revision && self.record == digest)))
    }

    /// Announce `next`. Until the floor is settled it admits both records.
    fn announce(
        &mut self,
        current: Option<&PersonalUiaRecord>,
        next: &PersonalUiaRecord,
        epoch: Option<NonZeroU64>,
    ) -> Result<(), HostError> {
        self.retired |= retired(next);
        if self.retired && !retired(next) {
            return Err(HostError::Revoked);
        }
        self.previous = current.map(record_digest).transpose()?;
        self.record = record_digest(next)?;
        self.config_revision = self.config_revision.max(next.config_revision.get());
        self.coordinator_epoch = self
            .coordinator_epoch
            .max(epoch.map_or(0, NonZeroU64::get))
            .max(next.lifecycle.minimum_epoch.map_or(0, NonZeroU64::get));
        self.pending = true;
        Ok(())
    }

    fn settle(&mut self) {
        self.pending = false;
        self.previous = None;
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Forgotten {
    version: u8,
    instance: ContentDigest,
    rows: BTreeMap<ContentDigest, NonZeroU64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantFloor {
    version: u8,
    revision: NonZeroU64,
}

fn retired(record: &PersonalUiaRecord) -> bool {
    record.lifecycle.state == PersonalUiaState::Retired
}

fn instance_digest(key: &AssistantInstanceKey) -> Result<ContentDigest, HostError> {
    key.scope
        .validate()
        .map_err(|_| HostError::Protocol("invalid personal UIA scope".into()))?;
    let bytes = serde_json::to_vec(key)
        .map_err(|_| HostError::Protocol("could not encode personal UIA identity".into()))?;
    Ok(ContentDigest::of(&bytes))
}

fn encoded(record: &PersonalUiaRecord) -> Result<Vec<u8>, HostError> {
    PersonalUiaCatalog::encode(&CatalogEntry {
        version: VERSION,
        record: record.clone(),
    })
}

fn record_digest(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    Ok(ContentDigest::of(&encoded(record)?))
}

fn floor_name(instance: ContentDigest) -> String {
    format!(".floor-{instance}")
}

fn forgotten_name(instance: ContentDigest) -> String {
    format!(".forgotten-{instance}")
}

fn grant_floor_name(slot: ContentDigest) -> String {
    format!(".grant-floor-{slot}")
}

fn damaged() -> HostError {
    HostError::Storage("invalid personal UIA floor".into())
}

fn unfinished() -> HostError {
    HostError::Busy("another personal UIA restore is not finished".into())
}

impl PersonalUiaCatalog {
    fn load_floor(&self, key: &AssistantInstanceKey) -> Result<Option<Floor>, HostError> {
        let instance = instance_digest(key)?;
        let Some(floor) = self.read_private::<Floor>(Path::new(&floor_name(instance)))? else {
            return Ok(None);
        };
        if floor.version != VERSION
            || floor.instance != instance
            || floor.config_revision == 0
            || (floor.previous.is_some() && !floor.pending)
        {
            return Err(damaged());
        }
        Ok(Some(floor))
    }

    fn write_floor(&self, floor: &Floor) -> Result<(), HostError> {
        self.write_entry(&floor_name(floor.instance), &Self::encode(floor)?)
    }

    /// Whether a live reader may use this record. Administration reads the
    /// record directly, because it must reach a fenced or retired instance.
    pub(super) fn above_floor(&self, record: &PersonalUiaRecord) -> Result<bool, HostError> {
        match self.load_floor(&record.instance)? {
            Some(floor) => Ok(floor.restoring.is_none() && floor.admits(record)?),
            None => Ok(true),
        }
    }

    /// Publish `next` over exactly `current`. The caller holds the exclusive
    /// catalog lock, has compared `current` and passes the encoded `next`.
    pub(super) fn publish(
        &self,
        name: &str,
        bytes: &[u8],
        current: Option<&PersonalUiaRecord>,
        next: &PersonalUiaRecord,
        epoch: Option<NonZeroU64>,
    ) -> Result<(), HostError> {
        let mut floor = match (self.load_floor(&next.instance)?, current) {
            (Some(floor), _) if floor.restoring.is_some() => return Err(HostError::Revoked),
            (Some(floor), Some(record)) if floor.admits(record)? => floor,
            // A crash before the first record. The retry has another creation
            // time and therefore another digest.
            (Some(floor), None) if floor.pending && floor.previous.is_none() => floor,
            (Some(_), _) => return Err(HostError::Revoked),
            (None, record) => Floor::of(record.unwrap_or(next))?,
        };
        floor.announce(current, next, epoch)?;
        self.write_floor(&floor)?;
        self.write_entry(name, bytes)?;
        floor.settle();
        // The record is published. If this write fails, the pending floor
        // still admits exactly the old and the new record, and the next
        // write settles it.
        let _ = self.write_floor(&floor);
        Ok(())
    }

    /// Read what is known about the past of one instance. `None` means that
    /// nothing is known, which is not the same as a floor of zero.
    ///
    /// # Errors
    /// Reports a damaged or untrusted floor.
    pub fn floor(&self, key: &AssistantInstanceKey) -> Result<Option<PersonalUiaFloor>, HostError> {
        let Some(floor) = self.load_floor(key)? else {
            return Ok(None);
        };
        Ok(Some(PersonalUiaFloor {
            coordinator_epoch: floor.coordinator_epoch,
            config_revision: floor.config_revision,
            retired: floor.retired,
            restoring: floor.restoring.is_some(),
            grant_revision: self.grant_floor(floor.instance)?,
        }))
    }

    /// Record the exact current record as the floor before a backup of it.
    /// The epoch only changes together with the record or while it is
    /// unknown, so a gateway restart does not outdate an earlier backup.
    ///
    /// # Errors
    /// Refuses another record, a record below its floor and an unfinished
    /// restore.
    pub fn establish_floor(
        &self,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
    ) -> Result<(), HostError> {
        let _lock = self.lock(true)?;
        if self.read(&record.instance)?.as_ref() != Some(record) {
            return Err(HostError::Revoked);
        }
        let stored = self.load_floor(&record.instance)?;
        let mut floor = match &stored {
            Some(floor) if floor.restoring.is_some() => return Err(unfinished()),
            Some(floor) if !floor.admits(record)? => return Err(HostError::Revoked),
            Some(floor) => floor.clone(),
            None => Floor::of(record)?,
        };
        let digest = record_digest(record)?;
        let newer = record.config_revision.get() > floor.config_revision;
        if newer {
            floor.config_revision = record.config_revision.get();
            floor.record = digest;
            floor.retired |= retired(record);
        }
        if floor.record == digest {
            floor.settle();
        }
        if newer || floor.coordinator_epoch == 0 {
            floor.coordinator_epoch = floor
                .coordinator_epoch
                .max(epoch.get())
                .max(record.lifecycle.minimum_epoch.map_or(0, NonZeroU64::get));
        }
        if stored.as_ref() == Some(&floor) {
            return Ok(());
        }
        self.write_floor(&floor)
    }

    /// Opaque commitments of facts whose content was forgotten, with the
    /// highest revision that was forgotten.
    ///
    /// # Errors
    /// Reports a damaged or untrusted file.
    pub fn forgotten(
        &self,
        key: &AssistantInstanceKey,
    ) -> Result<BTreeMap<ContentDigest, NonZeroU64>, HostError> {
        let instance = instance_digest(key)?;
        let name = forgotten_name(instance);
        let Some(stored) =
            self.read_private_within::<Forgotten>(Path::new(&name), MAX_FORGOTTEN_BYTES)?
        else {
            return Ok(BTreeMap::new());
        };
        if stored.version != VERSION
            || stored.instance != instance
            || stored.rows.len() > MAX_FORGOTTEN_ROWS
        {
            return Err(damaged());
        }
        Ok(stored.rows)
    }

    /// Add rows and raise known ones. No row is ever dropped or lowered.
    ///
    /// # Errors
    /// Refuses a full list instead of forgetting an older row.
    pub fn record_forgotten(
        &self,
        key: &AssistantInstanceKey,
        rows: &BTreeMap<ContentDigest, NonZeroU64>,
    ) -> Result<(), HostError> {
        let _lock = self.lock(true)?;
        let instance = instance_digest(key)?;
        let mut merged = self.forgotten(key)?;
        let mut changed = false;
        for (fact, revision) in rows {
            let known = merged.entry(*fact).or_insert_with(|| {
                changed = true;
                *revision
            });
            if *known < *revision {
                *known = *revision;
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let full = || HostError::Busy("personal UIA list of forgotten facts is full".into());
        if merged.len() > MAX_FORGOTTEN_ROWS {
            return Err(full());
        }
        let bytes = Self::encode_within(
            &Forgotten {
                version: VERSION,
                instance,
                rows: merged,
            },
            MAX_FORGOTTEN_BYTES,
        )
        .map_err(|_| full())?;
        self.write_entry(&forgotten_name(instance), &bytes)
    }

    /// # Errors
    /// Reports a damaged or untrusted floor.
    pub fn restore_pending(&self, key: &AssistantInstanceKey) -> Result<bool, HostError> {
        Ok(self
            .load_floor(key)?
            .is_some_and(|floor| floor.restoring.is_some()))
    }

    /// Fence one instance for a restore. With `expected` its record stays
    /// until [`Self::complete_restore`]. Without it, the paused record `next`
    /// is created behind the fence. Repeating the same restore is allowed.
    ///
    /// # Errors
    /// Refuses a changed record, a retired instance, a record that is not
    /// above everything published here, and another unfinished restore.
    pub fn begin_restore(
        &self,
        expected: Option<&PersonalUiaRecord>,
        next: &PersonalUiaRecord,
        id: ContentDigest,
    ) -> Result<(), HostError> {
        Self::validate_record(next).map_err(|()| HostError::Revoked)?;
        // Like the first publication, an import can meet a catalog that has
        // no lock file yet.
        let _lock = self.lock(expected.is_some())?;
        let current = self.read(&next.instance)?;
        let stored = self.load_floor(&next.instance)?;
        let fence = stored.as_ref().and_then(|floor| floor.restoring);
        if fence.is_some_and(|other| other != id) {
            return Err(unfinished());
        }
        if let Some(expected) = expected {
            if current.as_ref() != Some(expected) {
                return Err(HostError::Revoked);
            }
            if fence.is_some() {
                return Ok(());
            }
            let mut floor = match stored {
                Some(floor) if floor.admits(expected)? => floor,
                Some(_) => return Err(HostError::Revoked),
                None => Floor::of(expected)?,
            };
            restorable(&floor, Some(expected), next)?;
            floor.restoring = Some(id);
            return self.write_floor(&floor);
        }
        let digest = record_digest(next)?;
        let resumed = fence.is_some();
        if current
            .as_ref()
            .is_some_and(|record| !resumed || record != next)
        {
            return Err(HostError::Revoked);
        }
        let owner = SessionOwner::for_record(next);
        let reserved = self.session_reserved(&owner)?;
        match stored {
            Some(floor) if resumed => {
                if floor.record != digest {
                    return Err(unfinished());
                }
            }
            stored => {
                let mut floor = match stored {
                    Some(floor) => {
                        restorable(&floor, None, next)?;
                        floor
                    }
                    None => {
                        let floor = Floor::of(next)?;
                        paused_on_this_host(next)?;
                        floor
                    }
                };
                floor.announce(None, next, None)?;
                floor.restoring = Some(id);
                self.write_floor(&floor)?;
            }
        }
        if !reserved {
            self.reserve_session(next)?;
        }
        if current.is_none() {
            self.write_entry(&Self::record_name(&next.instance)?, &encoded(next)?)?;
        }
        Ok(())
    }

    /// Lift the fence of a restore that was rolled back completely.
    ///
    /// # Errors
    /// Refuses another restore and an instance that already moved on.
    pub fn abandon_restore(
        &self,
        expected: &PersonalUiaRecord,
        id: ContentDigest,
    ) -> Result<(), HostError> {
        let _lock = self.lock(true)?;
        if self.read(&expected.instance)?.as_ref() != Some(expected) {
            return Err(HostError::Revoked);
        }
        let Some(mut floor) = self.load_floor(&expected.instance)? else {
            return Ok(());
        };
        match floor.restoring {
            None => return Ok(()),
            Some(other) if other != id => return Err(unfinished()),
            Some(_) => {}
        }
        if !floor.admits(expected)? {
            return Err(HostError::Revoked);
        }
        floor.restoring = None;
        self.write_floor(&floor)
    }

    /// Publish the restored paused record and lift the fence. Repeating it
    /// after a lost result is allowed.
    ///
    /// # Errors
    /// Refuses another or an unknown restore. After an error, read the exact
    /// record before deciding between a repeat and a rollback.
    pub fn complete_restore(
        &self,
        next: &PersonalUiaRecord,
        id: ContentDigest,
    ) -> Result<(), HostError> {
        Self::validate_record(next).map_err(|()| HostError::Revoked)?;
        let _lock = self.lock(true)?;
        let current = self.read(&next.instance)?.ok_or(HostError::Revoked)?;
        let mut floor = self.load_floor(&next.instance)?.ok_or(HostError::Revoked)?;
        match floor.restoring {
            None if current == *next && floor.admits(next)? => return Ok(()),
            None => return Err(HostError::Revoked),
            Some(other) if other != id => return Err(unfinished()),
            Some(_) => {}
        }
        let written = current == *next;
        if !written {
            restorable(&floor, Some(&current), next)?;
            if !floor.admits(&current)? {
                return Err(HostError::Revoked);
            }
        } else if floor.record != record_digest(next)? {
            // An interrupted attempt wrote the record, but not its floor.
            restorable(&floor, None, next)?;
        }
        floor.announce(None, next, None)?;
        floor.settle();
        floor.restoring = None;
        // The fence admits no reader, so the record needs no announcement. If
        // this write fails, the floor still says only what was published here
        // before, and a rollback leaves nothing behind.
        if !written {
            self.write_entry(&Self::record_name(&next.instance)?, &encoded(next)?)?;
        }
        // Unlike an ordinary write this one must succeed. The fence would
        // otherwise hide the restored instance without a reason.
        self.write_floor(&floor)
    }

    /// New device grants of a restored instance start above `revision`.
    ///
    /// # Errors
    /// Reports a busy catalog and storage errors.
    pub fn raise_grant_floor(
        &self,
        key: &AssistantInstanceKey,
        revision: NonZeroU64,
    ) -> Result<(), HostError> {
        let _lock = self.lock(true)?;
        self.raise_grant_slot(instance_digest(key)?, revision)
    }

    /// The base slot of all device grants of this instance.
    pub(crate) fn grant_base(&self, key: &AssistantInstanceKey) -> Result<u64, HostError> {
        self.grant_floor(instance_digest(key)?)
    }

    /// Zero without a floor for this slot.
    pub(crate) fn grant_floor(&self, slot: ContentDigest) -> Result<u64, HostError> {
        match self.read_private::<GrantFloor>(Path::new(&grant_floor_name(slot)))? {
            Some(floor) if floor.version != VERSION => Err(damaged()),
            Some(floor) => Ok(floor.revision.get()),
            None => Ok(0),
        }
    }

    /// The caller orders the writers of one slot. The grant store does so with
    /// its own locks and must not take the catalog lock.
    pub(crate) fn raise_grant_slot(
        &self,
        slot: ContentDigest,
        revision: NonZeroU64,
    ) -> Result<(), HostError> {
        if self.grant_floor(slot)? >= revision.get() {
            return Ok(());
        }
        self.write_entry(
            &grant_floor_name(slot),
            &Self::encode(&GrantFloor {
                version: VERSION,
                revision,
            })?,
        )
    }

    /// Check a sidecar with the reader that uses it later.
    fn check_sidecar(&self, record: &PersonalUiaRecord, kind: &str) -> Result<(), HostError> {
        match kind {
            "avatar" => self.avatar_bytes(record).map(|_| ()),
            "policy" => self.policy(record).map(|_| ()),
            "work" => self.work_intake(record).map(|_| ()),
            "read" => self.read_position(record).map(|_| ()),
            _ => Err(HostError::Protocol("unknown personal UIA sidecar".into())),
        }
    }

    /// Read the owner choices beside this exact record for a backup.
    ///
    /// # Errors
    /// Refuses another record, an invalid file and a change while reading.
    pub fn export_sidecars(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<(String, Vec<u8>)>, HostError> {
        let _lock = self.try_read_lock()?;
        if self.read(&record.instance)?.as_ref() != Some(record) {
            return Err(HostError::Revoked);
        }
        let scope = scope(record)?;
        let mut rows = Vec::new();
        for (kind, max) in SIDECARS {
            let name = format!(".{kind}-{scope}");
            let Some(bytes) = self.read_bytes_within(Path::new(&name), max)? else {
                continue;
            };
            self.check_sidecar(record, kind)?;
            if self.read_bytes_within(Path::new(&name), max)?.as_ref() != Some(&bytes) {
                return Err(HostError::Busy("personal UIA choices changed".into()));
            }
            rows.push((kind.to_owned(), bytes));
        }
        Ok(rows)
    }

    /// Add the choices of a backup that this installation does not have. An
    /// existing file can be stricter and always stays. Returns the kinds that
    /// stayed with another content.
    ///
    /// # Errors
    /// Refuses another conversation, an unknown kind and an invalid file.
    pub fn import_sidecars(
        &self,
        record: &PersonalUiaRecord,
        rows: &[(String, Vec<u8>)],
    ) -> Result<Vec<String>, HostError> {
        let _lock = self.lock(true)?;
        let scope = scope(record)?;
        let current = self.read(&record.instance)?.ok_or(HostError::Revoked)?;
        if super::avatar::scope(&current)? != scope {
            return Err(HostError::Revoked);
        }
        let mut kept = Vec::new();
        for (kind, bytes) in rows {
            let invalid = || HostError::Protocol("invalid personal UIA sidecar".into());
            let max = SIDECARS
                .iter()
                .find_map(|(known, max)| (*known == kind.as_str()).then_some(*max))
                .filter(|max| bytes.len() <= *max)
                .ok_or_else(invalid)?;
            let name = format!(".{kind}-{scope}");
            let path = Path::new(&name);
            if entry_type_at(self.directory.as_fd(), path)?.is_some() {
                // An unreadable file is not replaced either.
                if !matches!(self.read_bytes_within(path, max), Ok(Some(own)) if own == *bytes) {
                    kept.push(kind.clone());
                }
                continue;
            }
            self.write_entry(&name, bytes)?;
            if let Err(error) = self.check_sidecar(&current, kind) {
                unlink_at(self.directory.as_fd(), path)?;
                return Err(error);
            }
        }
        sync(&self.directory)?;
        Ok(kept)
    }
}

fn sync(directory: &File) -> Result<(), HostError> {
    directory.sync_all().map_err(HostError::from)
}

/// The only record that a restore publishes starts paused on this host and
/// requires a coordinator epoch that no earlier reader has.
fn paused_on_this_host(next: &PersonalUiaRecord) -> Result<(), HostError> {
    (next.lifecycle.state == PersonalUiaState::Paused
        && next.lifecycle.host.is_some()
        && next.lifecycle.minimum_epoch.is_some())
    .then_some(())
    .ok_or(HostError::Revoked)
}

fn restorable(
    floor: &Floor,
    current: Option<&PersonalUiaRecord>,
    next: &PersonalUiaRecord,
) -> Result<(), HostError> {
    paused_on_this_host(next)?;
    let fits = current.is_none_or(|old| {
        old.config_revision < next.config_revision
            && old.instance == next.instance
            && old.created_at == next.created_at
            && old.coordinator_node == next.coordinator_node
            && old.coordinator_key == next.coordinator_key
            && old.canonical_session == next.canonical_session
            && matches!(
                old.lifecycle.state,
                PersonalUiaState::Active | PersonalUiaState::Paused
            )
    });
    if floor.retired || floor.config_revision >= next.config_revision.get() || !fits {
        return Err(HostError::Revoked);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt as _,
        path::PathBuf,
    };

    use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};

    use super::super::{LifecycleChange, PersonalUiaLifecycle, tests::test_record};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    struct Fixture {
        directory: tempfile::TempDir,
        catalog: PersonalUiaCatalog,
        record: PersonalUiaRecord,
    }

    fn fixture() -> TestResult<Fixture> {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let catalog = PersonalUiaCatalog::open(directory.path())?;
        catalog.install_custody_guard(|_| true)?;
        Ok(Fixture {
            directory,
            catalog,
            record: test_record()?,
        })
    }

    impl Fixture {
        fn created() -> TestResult<Self> {
            let fixture = fixture()?;
            fixture.catalog.compare_and_set(None, &fixture.record)?;
            Ok(fixture)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.directory.path().join(name)
        }

        fn floor_path(&self) -> TestResult<PathBuf> {
            Ok(self.path(&floor_name(instance_digest(&self.record.instance)?)))
        }

        fn record_path(&self) -> TestResult<PathBuf> {
            Ok(self.path(&PersonalUiaCatalog::record_name(&self.record.instance)?))
        }

        fn visible(&self) -> Result<Option<PersonalUiaRecord>, HostError> {
            self.catalog.read_for_coordinator(&AssistantInstanceRef {
                key: self.record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: self.record.coordinator_node.clone(),
                    key_fingerprint: self.record.coordinator_key,
                    epoch: NonZeroU64::MAX,
                },
            })
        }

        fn store_floor(&self, floor: &Floor) -> TestResult {
            self.catalog.write_floor(floor)?;
            Ok(())
        }
    }

    fn successor(record: &PersonalUiaRecord) -> TestResult<PersonalUiaRecord> {
        Ok(PersonalUiaRecord {
            config_revision: record.config_revision.checked_add(1).ok_or("revision")?,
            ..record.clone()
        })
    }

    fn restored(record: &PersonalUiaRecord) -> TestResult<PersonalUiaRecord> {
        Ok(PersonalUiaRecord {
            config_revision: record.config_revision.checked_add(4).ok_or("revision")?,
            lifecycle: PersonalUiaLifecycle {
                state: PersonalUiaState::Paused,
                host: Some(ContentDigest::of(b"receiver")),
                minimum_epoch: NonZeroU64::new(9),
            },
            ..record.clone()
        })
    }

    #[test]
    fn an_installation_without_a_floor_works_and_the_next_write_creates_it() -> TestResult {
        let f = Fixture::created()?;
        fs::remove_file(f.floor_path()?)?;
        assert!(f.visible()?.as_ref() == Some(&f.record));
        assert!(f.catalog.floor(&f.record.instance)?.is_none());
        assert!(!f.catalog.restore_pending(&f.record.instance)?);
        // Reading never creates a floor.
        assert!(!f.floor_path()?.exists());

        let next = successor(&f.record)?;
        f.catalog
            .compare_and_set(Some(f.record.config_revision), &next)?;
        let floor = f.catalog.floor(&f.record.instance)?.ok_or("no floor")?;
        assert_eq!(floor.config_revision, 2);
        assert_eq!((floor.coordinator_epoch, floor.grant_revision), (0, 0));
        assert!(!floor.retired && !floor.restoring);
        Ok(())
    }

    #[test]
    fn a_record_copied_back_is_hidden_and_cannot_be_continued() -> TestResult {
        let f = Fixture::created()?;
        let old = fs::read(f.record_path()?)?;
        let next = successor(&f.record)?;
        f.catalog
            .compare_and_set(Some(f.record.config_revision), &next)?;
        fs::write(f.record_path()?, &old)?;
        assert!(f.visible()?.is_none());
        assert!(
            f.catalog
                .compare_and_set(Some(f.record.config_revision), &next)
                .is_err()
        );
        // Administration still sees what is on disk.
        assert!(f.catalog.read(&f.record.instance)?.as_ref() == Some(&f.record));

        let mut other = next.clone();
        other.definition.digest = ContentDigest::of(b"other content");
        fs::write(f.record_path()?, encoded(&other)?)?;
        assert!(f.visible()?.is_none());
        fs::write(f.record_path()?, encoded(&next)?)?;
        assert!(f.visible()?.as_ref() == Some(&next));
        // A deleted record cannot be created again at revision one.
        fs::remove_file(f.record_path()?)?;
        assert!(f.catalog.compare_and_set(None, &f.record).is_err());
        Ok(())
    }

    #[test]
    fn an_interrupted_write_admits_the_old_and_the_new_record() -> TestResult {
        let f = Fixture::created()?;
        let next = successor(&f.record)?;
        let mut floor = f
            .catalog
            .load_floor(&f.record.instance)?
            .ok_or("no floor")?;
        floor.announce(Some(&f.record), &next, None)?;
        f.store_floor(&floor)?;
        assert!(f.visible()?.as_ref() == Some(&f.record));
        fs::write(f.record_path()?, encoded(&next)?)?;
        assert!(f.visible()?.as_ref() == Some(&next));

        let last = successor(&next)?;
        f.catalog
            .compare_and_set(Some(next.config_revision), &last)?;
        let settled = f
            .catalog
            .load_floor(&f.record.instance)?
            .ok_or("no floor")?;
        assert!(!settled.pending && settled.previous.is_none());
        assert_eq!(settled.config_revision, 3);
        Ok(())
    }

    #[test]
    fn an_interrupted_first_creation_can_be_retried() -> TestResult {
        let f = fixture()?;
        let mut floor = Floor::of(&f.record)?;
        floor.announce(None, &f.record, None)?;
        f.store_floor(&floor)?;
        let retry = PersonalUiaRecord {
            created_at: Some(jiff::Timestamp::UNIX_EPOCH),
            ..f.record.clone()
        };
        f.catalog.compare_and_set(None, &retry)?;
        assert!(f.visible()?.as_ref() == Some(&retry));
        Ok(())
    }

    #[test]
    fn retirement_is_final() -> TestResult {
        let f = Fixture::created()?;
        let epoch = NonZeroU64::MIN;
        let paused =
            f.catalog
                .change_lifecycle(&f.record, LifecycleChange::Pause, epoch, None)?;
        let retired =
            f.catalog
                .change_lifecycle(&paused, LifecycleChange::Retire, epoch, None)?;
        f.catalog.establish_floor(&retired, epoch)?;
        assert!(
            f.catalog
                .floor(&f.record.instance)?
                .is_some_and(|floor| floor.retired)
        );
        fs::write(f.record_path()?, encoded(&paused)?)?;
        assert!(f.visible()?.is_none());
        let next = restored(&retired)?;
        let id = ContentDigest::of(b"restore");
        assert!(f.catalog.begin_restore(Some(&paused), &next, id).is_err());
        fs::remove_file(f.record_path()?)?;
        assert!(f.catalog.begin_restore(None, &next, id).is_err());
        // Even a higher revision cannot bring it back.
        fs::write(f.record_path()?, encoded(&next)?)?;
        fs::set_permissions(f.record_path()?, Permissions::from_mode(0o600))?;
        assert!(f.visible()?.is_none());
        Ok(())
    }

    #[test]
    fn a_fence_hides_the_instance_from_readers_but_not_from_cleanup() -> TestResult {
        let f = Fixture::created()?;
        let next = restored(&f.record)?;
        let id = ContentDigest::of(b"restore");
        let foreign = ContentDigest::of(b"another");
        f.catalog.begin_restore(Some(&f.record), &next, id)?;
        f.catalog.begin_restore(Some(&f.record), &next, id)?;
        assert!(
            f.catalog
                .begin_restore(Some(&f.record), &next, foreign)
                .is_err()
        );
        assert!(f.catalog.restore_pending(&f.record.instance)?);
        assert!(f.visible()?.is_none());
        f.catalog.with_exact_records(&[&f.record], || Ok(()))?;
        assert!(
            f.catalog
                .compare_and_set(Some(f.record.config_revision), &successor(&f.record)?)
                .is_err()
        );

        assert!(f.catalog.abandon_restore(&f.record, foreign).is_err());
        f.catalog.abandon_restore(&f.record, id)?;
        f.catalog.abandon_restore(&f.record, id)?;
        assert!(f.visible()?.as_ref() == Some(&f.record));
        assert!(f.catalog.complete_restore(&next, id).is_err());

        f.catalog.begin_restore(Some(&f.record), &next, id)?;
        assert!(f.catalog.complete_restore(&next, foreign).is_err());
        f.catalog.complete_restore(&next, id)?;
        f.catalog.complete_restore(&next, id)?;
        assert!(f.visible()?.as_ref() == Some(&next));
        assert!(f.catalog.abandon_restore(&f.record, id).is_err());
        let floor = f.catalog.floor(&f.record.instance)?.ok_or("no floor")?;
        assert_eq!(floor.coordinator_epoch, 9);
        assert!(!floor.restoring);
        Ok(())
    }

    #[test]
    fn an_interrupted_completion_leaves_no_trace_or_goes_forward() -> TestResult {
        let f = Fixture::created()?;
        let next = restored(&f.record)?;
        let id = ContentDigest::of(b"restore");
        let before = f.catalog.load_floor(&f.record.instance)?;
        f.catalog.begin_restore(Some(&f.record), &next, id)?;
        // Until the record is written, the floor knows only the fence.
        f.catalog.abandon_restore(&f.record, id)?;
        assert!(f.catalog.load_floor(&f.record.instance)? == before);
        assert!(f.visible()?.as_ref() == Some(&f.record));

        // The same backup can be tried again. This time only the last write is
        // missing, so the restore can no longer go back.
        let again = ContentDigest::of(b"again");
        f.catalog.begin_restore(Some(&f.record), &next, again)?;
        fs::write(f.record_path()?, encoded(&next)?)?;
        assert!(f.visible()?.is_none());
        assert!(f.catalog.abandon_restore(&f.record, again).is_err());
        f.catalog.complete_restore(&next, again)?;
        assert!(f.visible()?.as_ref() == Some(&next));
        let floor = f.catalog.floor(&f.record.instance)?.ok_or("no floor")?;
        assert_eq!(floor.config_revision, next.config_revision.get());
        assert_eq!(floor.coordinator_epoch, 9);
        assert!(!floor.restoring);
        Ok(())
    }

    #[test]
    fn an_import_creates_only_a_paused_record_behind_the_fence() -> TestResult {
        let f = fixture()?;
        let next = restored(&f.record)?;
        let id = ContentDigest::of(b"restore");
        assert!(f.catalog.begin_restore(None, &f.record, id).is_err());
        f.catalog.begin_restore(None, &next, id)?;
        f.catalog.begin_restore(None, &next, id)?;
        assert!(f.visible()?.is_none());
        assert!(f.catalog.compare_and_set(None, &f.record).is_err());
        f.catalog
            .raise_grant_floor(&f.record.instance, NonZeroU64::new(7).ok_or("zero")?)?;
        f.catalog
            .raise_grant_floor(&f.record.instance, NonZeroU64::MIN)?;
        f.catalog.complete_restore(&next, id)?;
        assert!(f.visible()?.as_ref() == Some(&next));
        assert_eq!(
            f.catalog
                .floor(&f.record.instance)?
                .map(|floor| floor.grant_revision),
            Some(7)
        );
        Ok(())
    }

    #[test]
    fn a_damaged_floor_is_an_error_and_not_a_missing_one() -> TestResult {
        let f = Fixture::created()?;
        fs::write(f.floor_path()?, b"{}")?;
        assert!(f.visible().is_err());
        assert!(f.catalog.floor(&f.record.instance).is_err());
        assert!(f.catalog.restore_pending(&f.record.instance).is_err());
        assert!(
            f.catalog
                .compare_and_set(Some(f.record.config_revision), &successor(&f.record)?)
                .is_err()
        );
        f.catalog.with_exact_records(&[&f.record], || Ok(()))?;
        Ok(())
    }

    #[test]
    fn a_restart_alone_does_not_raise_the_recorded_epoch() -> TestResult {
        let f = Fixture::created()?;
        let epoch = |value| NonZeroU64::new(value).ok_or("zero");
        let known = |f: &Fixture| -> TestResult<u64> {
            Ok(f.catalog
                .floor(&f.record.instance)?
                .ok_or("no floor")?
                .coordinator_epoch)
        };
        f.catalog.establish_floor(&f.record, epoch(3)?)?;
        assert_eq!(known(&f)?, 3);
        f.catalog.establish_floor(&f.record, epoch(5)?)?;
        assert_eq!(known(&f)?, 3);
        let next = successor(&f.record)?;
        // An older build wrote the record without its floor.
        fs::write(f.record_path()?, encoded(&next)?)?;
        f.catalog.establish_floor(&next, epoch(5)?)?;
        assert_eq!(known(&f)?, 5);
        assert!(f.catalog.establish_floor(&f.record, epoch(6)?).is_err());
        Ok(())
    }

    #[test]
    fn forgotten_rows_never_go_down() -> TestResult {
        let f = Fixture::created()?;
        let key = &f.record.instance;
        let row = |value: u64| -> TestResult<BTreeMap<ContentDigest, NonZeroU64>> {
            Ok(BTreeMap::from([(
                ContentDigest::of(b"fact"),
                NonZeroU64::new(value).ok_or("zero")?,
            )]))
        };
        assert!(f.catalog.forgotten(key)?.is_empty());
        f.catalog.record_forgotten(key, &row(4)?)?;
        f.catalog.record_forgotten(key, &row(2)?)?;
        f.catalog.record_forgotten(key, &BTreeMap::new())?;
        assert_eq!(f.catalog.forgotten(key)?, row(4)?);
        let many = (0..=MAX_FORGOTTEN_ROWS)
            .map(|index| (ContentDigest::of(&index.to_be_bytes()), NonZeroU64::MIN))
            .collect();
        assert!(matches!(
            f.catalog.record_forgotten(key, &many),
            Err(HostError::Busy(_))
        ));
        assert_eq!(f.catalog.forgotten(key)?, row(4)?);
        Ok(())
    }

    #[test]
    fn imported_choices_never_replace_existing_ones() -> TestResult {
        let f = Fixture::created()?;
        f.catalog
            .change_work_intake(&f.record, Default::default(), true, NonZeroU64::MIN, None)?;
        let rows = f.catalog.export_sidecars(&f.record)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows.first().map(|row| row.0.as_str()), Some("work"));

        let other = Fixture::created()?;
        assert!(other.catalog.import_sidecars(&other.record, &rows)?.is_empty());
        assert!(other.catalog.require_new_work(&other.record).is_err());

        let paused = f.catalog.work_intake(&f.record)?;
        f.catalog
            .change_work_intake(&f.record, paused, false, NonZeroU64::MIN, None)?;
        assert_eq!(f.catalog.import_sidecars(&f.record, &rows)?, ["work"]);
        f.catalog.require_new_work(&f.record)?;

        let bad = vec![("read".to_owned(), b"{}".to_vec())];
        assert!(f.catalog.import_sidecars(&f.record, &bad).is_err());
        assert!(f.catalog.read_position(&f.record)?.is_none());
        let unknown = vec![("lock".to_owned(), Vec::new())];
        assert!(f.catalog.import_sidecars(&f.record, &unknown).is_err());
        Ok(())
    }
}
