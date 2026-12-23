//! Durable personal UIA metadata. Conversation content and writer leases
//! continue to belong to the existing session stores.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantInstanceRef, CoordinatorRef, DefinitionRef,
};
use harw_types::{ContentDigest, ModelId, NodeId, ProviderId, SessionId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::HostError;

mod inbox;
pub(crate) use inbox::ReadPosition;
mod avatar;
pub use avatar::{MAX_AVATAR_INPUT_BYTES, PersonalAvatar};
mod floor;
pub use floor::PersonalUiaFloor;
mod lifecycle;
pub use lifecycle::{LifecycleChange, PersonalUiaLifecycle, PersonalUiaState};

mod policy;
pub use policy::{PersonalUiaPolicy, PolicyScope};

mod settings;
pub use settings::PersonalUiaDeviceChoices;

mod threads;
pub use threads::ThreadKey;

mod work_intake;
pub use work_intake::PersonalUiaWorkIntake;

const VERSION: u8 = 1;
const MAX_RECORD_BYTES: usize = 16 * 1024;
const LOCK_NAME: &str = ".catalog.lock";

/// Mapping supplied by trusted composition after owner and session admission.
/// The live coordinator epoch comes from the mounted host at request time.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalUiaRecord {
    pub instance: AssistantInstanceKey,
    pub coordinator_node: NodeId,
    pub coordinator_key: [u8; 32],
    pub canonical_session: SessionId,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_route: Option<PersonalUiaModelRoute>,
    /// Optional, explicitly reviewed Owner policy. The concrete route above
    /// stays authoritative until the coordinator commits a new revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_policy: Option<PersonalUiaProfilePolicy>,
    /// Host clock at initial publication. Legacy records without that
    /// observation keep an unknown creation time across all revisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<jiff::Timestamp>,
    /// Old active records keep their exact bytes in all receipt commitments.
    #[serde(default, skip_serializing_if = "PersonalUiaLifecycle::is_legacy")]
    pub lifecycle: PersonalUiaLifecycle,
}

/// The profile may select models at these confirmed processing destinations.
/// This is configuration, never a grant to read, write or change a role.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalUiaProfilePolicy {
    /// When present, only exact locally reviewed choices may replace the
    /// active index. The gateway profile no longer selects arbitrary models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_choices: Option<PersonalUiaDeviceChoices>,
    pub owner_device: harw_types::DeviceId,
    pub membership_revision: u64,
    pub destinations: std::collections::BTreeMap<String, ContentDigest>,
}

impl PersonalUiaProfilePolicy {
    fn validates(&self, route: &PersonalUiaModelRoute) -> bool {
        self.device_choices
            .as_ref()
            .is_none_or(|menu| menu.validates(self, route))
            && self.membership_revision != 0
            && (1..=8).contains(&self.destinations.len())
            && self.destinations.contains_key(route.provider.as_str())
            && self.destinations.keys().all(|provider| {
                ProviderId::try_from_str(provider.as_str()).is_ok_and(|id| {
                    let candidate = PersonalUiaModelRoute {
                        provider: id,
                        model: route.model.clone(),
                    };
                    candidate.is_valid()
                })
            })
    }
}

/// Exact owner-approved model route. The executing provider keeps credentials.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalUiaModelRoute {
    pub provider: ProviderId,
    pub model: ModelId,
}

impl PersonalUiaModelRoute {
    /// Validate stored route identifiers without querying providers.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        [self.provider.as_str(), self.model.as_str()]
            .into_iter()
            .all(|id| {
                !id.is_empty()
                    && id.len() <= 256
                    && id.trim() == id
                    && !id.chars().any(|ch| {
                        ch.is_control()
                            || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                    })
            })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogEntry {
    version: u8,
    record: PersonalUiaRecord,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionOwner {
    version: u8,
    session: SessionId,
    instance: AssistantInstanceKey,
}

impl SessionOwner {
    fn for_record(record: &PersonalUiaRecord) -> Self {
        Self::of(record.canonical_session.clone(), &record.instance)
    }

    fn of(session: SessionId, instance: &AssistantInstanceKey) -> Self {
        Self {
            version: VERSION,
            session,
            instance: instance.clone(),
        }
    }

    fn name(&self) -> String {
        format!(
            "session-{}.json",
            ContentDigest::of(self.session.as_str().as_bytes())
        )
    }
}

/// Catalog in a directory controlled by the explicitly configured coordinator.
/// A catalog record is identity metadata and never authenticates a caller.
pub struct PersonalUiaCatalog {
    directory: File,
    profile_route_guard: std::sync::OnceLock<Box<ProfileRouteGuard>>,
    custody_guard: std::sync::OnceLock<Box<ProfileRouteGuard>>,
}

impl PersonalUiaRecord {
    /// The same instance on the next revision of its own definition. The
    /// lifecycle, session, coordinator, route and policy stay as they are.
    ///
    /// # Errors
    /// Refuses another definition ID, unchanged content, an exhausted revision
    /// and an instance that is neither active nor paused.
    pub fn definition_successor(&self, definition: &DefinitionRef) -> Result<Self, HostError> {
        if !matches!(
            self.lifecycle.state,
            PersonalUiaState::Active | PersonalUiaState::Paused
        ) || definition.id != self.definition.id
            || definition.digest == self.definition.digest
            || self.definition.revision.checked_add(1) != Some(definition.revision)
        {
            return Err(HostError::Revoked);
        }
        Ok(Self {
            definition: definition.clone(),
            config_revision: self
                .config_revision
                .checked_add(1)
                .ok_or(HostError::Revoked)?,
            ..self.clone()
        })
    }
}

type ProfileRouteGuard = dyn Fn(&PersonalUiaRecord) -> bool + Send + Sync;

impl PersonalUiaCatalog {
    /// Open an existing private coordinator-owned directory without symlinks.
    ///
    /// # Errors
    /// Returns storage errors for a missing directory or invalid ownership.
    pub fn open(path: &Path) -> Result<Self, HostError> {
        Self::from_directory(File::from(open_dir_nofollow(path)?))
    }

    /// Validate an already pinned catalog directory supplied by composition.
    ///
    /// # Errors
    /// Refuses a directory that is not private and owned by this process user.
    pub fn from_directory(directory: File) -> Result<Self, HostError> {
        ensure_owned_directory(&directory)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            return Err(HostError::Storage(
                "personal UIA directory is not private".into(),
            ));
        }
        Ok(Self {
            directory,
            profile_route_guard: std::sync::OnceLock::new(),
            custody_guard: std::sync::OnceLock::new(),
        })
    }

    /// Compare a freshly opened private directory with this mounted catalog.
    ///
    /// # Errors
    /// Invalid permissions, ownership or unreadable directory identity.
    pub fn same_directory(&self, current: &File) -> Result<bool, HostError> {
        ensure_owned_directory(current)?;
        let pinned = self.directory.metadata()?;
        let info = current.metadata()?;
        Ok(info.mode() & 0o077 == 0 && (pinned.dev(), pinned.ino()) == (info.dev(), info.ino()))
    }

    /// Install the gateway's local profile check for writes following a role.
    /// The callback runs under a catalog read lock and must not re-enter the
    /// catalog or perform network I/O. Fixed routes do not need this check.
    ///
    /// # Errors
    /// An installed policy cannot be replaced during the same owner epoch.
    pub fn install_profile_route_guard(
        &self,
        guard: impl Fn(&PersonalUiaRecord) -> bool + Send + Sync + 'static,
    ) -> Result<(), HostError> {
        self.profile_route_guard
            .set(Box::new(guard))
            .map_err(|_| HostError::Revoked)
    }

    /// Require possession of the host-local receiver secret on each read
    /// of an imported binding, including history, delivery and submission.
    /// Never authorize custody from caller-provided presentation data.
    ///
    /// # Errors
    /// The guard is immutable over a mounted catalog's lifetime.
    pub fn install_custody_guard(
        &self,
        guard: impl Fn(&PersonalUiaRecord) -> bool + Send + Sync + 'static,
    ) -> Result<(), HostError> {
        self.custody_guard
            .set(Box::new(guard))
            .map_err(|_| HostError::Revoked)
    }

    /// Read one exact instance in its authenticated owner scope.
    ///
    /// # Errors
    /// Invalid keys, corrupt metadata and storage failures are reported.
    pub fn read(&self, key: &AssistantInstanceKey) -> Result<Option<PersonalUiaRecord>, HostError> {
        let name = Self::record_name(key)?;
        self.read_entry(key, Path::new(&name))
    }

    /// Resolve a catalog record for the coordinator in a trusted live reference.
    /// Epoch validation remains the responsibility of the mounted authority.
    /// A record below its floor and an unfinished restore stay hidden here.
    ///
    /// # Errors
    /// Returns storage errors or rejects malformed references. A damaged floor
    /// is an error and never reported as a missing instance.
    pub fn read_for_coordinator(
        &self,
        instance: &AssistantInstanceRef,
    ) -> Result<Option<PersonalUiaRecord>, HostError> {
        instance
            .validate()
            .map_err(|_| HostError::Protocol("invalid personal UIA reference".into()))?;
        // Some callers hold no lock. A record replaced between both reads is
        // below the new floor, and one more try finds its successor.
        for _ in 0..2 {
            let Some(record) = self.read(&instance.key)?.filter(|record| {
                record.coordinator_node == instance.coordinator.node
                    && record.coordinator_key == instance.coordinator.key_fingerprint
                    && record.lifecycle.visible_at(instance.coordinator.epoch)
                    && (record.lifecycle.host.is_none()
                        || self.custody_guard.get().is_some_and(|guard| guard(record)))
            }) else {
                return Ok(None);
            };
            if self.above_floor(&record)? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// Admit one outbound poll under the exact immutable catalog revision.
    /// A concurrent replacement or unrecognized lock refuses delivery.
    pub fn with_current_delivery<T>(
        &self,
        instance: &AssistantInstanceRef,
        expected: &PersonalUiaRecord,
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let _lock = self.try_read_lock()?;
        if self.read_for_coordinator(instance)?.as_ref() != Some(expected) {
            return Err(HostError::Revoked);
        }
        action()
    }

    /// Keep a bounded set of exact records stable for a short coordinator
    /// operation. The callback must not mutate this catalog or do remote IO.
    pub fn with_exact_records<T>(
        &self,
        expected: &[&PersonalUiaRecord],
        action: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if expected.is_empty() || expected.len() > harw_protocol::uia::MAX_PROFILE_ASSISTANTS {
            return Err(HostError::Revoked);
        }
        let _lock = self.try_read_lock()?;
        for &record in expected {
            if self.read(&record.instance)?.as_ref() != Some(record)
                || !self.mounted_custody_current(record)
            {
                return Err(HostError::Revoked);
            }
        }
        action()
    }

    // Maintenance readers may have their own narrower cleanup authority.
    // If a mounted guard is present, losing custody must also stop effects
    // which do not need a separate conversation read.
    fn mounted_custody_current(&self, record: &PersonalUiaRecord) -> bool {
        record.lifecycle.host.is_none()
            || self.custody_guard.get().is_none_or(|guard| guard(record))
    }

    fn try_read_lock(&self) -> Result<File, HostError> {
        let fd = self.directory.as_fd();
        let name = Path::new(LOCK_NAME);
        let lock = open_beneath(fd, name, OpenMode::read_only())?;
        ensure_private_regular(&lock)?;
        lock.try_lock_shared().map_err(|_| HostError::Revoked)?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(fd, name, &lock)? {
            return Err(HostError::Revoked);
        }
        Ok(lock)
    }

    /// The caller holds this catalog's read lock over the exact record.
    pub(crate) fn current_turn_route(&self, current: &PersonalUiaRecord) -> bool {
        current.is_active()
            && self.mounted_custody_current(current)
            && current.model_route.is_some()
            && (current.profile_policy.is_none()
                || self
                    .profile_route_guard
                    .get()
                    .is_some_and(|check| check(current)))
    }

    /// Keep the exact coordinator and configuration binding stable for one
    /// short operation on the canonical transcript or on that of a reserved
    /// thread of this instance. The operation must not mutate this catalog or
    /// invoke another call holding its lock.
    pub(crate) fn with_current_turn<T>(
        &self,
        instance: &AssistantInstanceRef,
        expected: NonZeroU64,
        session: &SessionId,
        definition: &DefinitionRef,
        model_route: &PersonalUiaModelRoute,
        operation: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let _lock = self.try_read_lock()?;
        let current = self
            .read_for_coordinator(instance)?
            .ok_or(HostError::NotFound)?;
        if current.config_revision != expected
            || !self.holds_session(&current, session)?
            || &current.definition != definition
            || current.model_route.as_ref() != Some(model_route)
            || !self.current_turn_route(&current)
        {
            return Err(HostError::Revoked);
        }
        operation()
    }

    /// Create at revision one or replace exactly the supplied current revision.
    /// The coordinator and canonical transcript mapping are fixed in this catalog.
    ///
    /// # Errors
    /// Rejects conflicts and invalid bindings. If synchronization fails after
    /// replacement, read the exact key and reconcile before retrying.
    pub fn compare_and_set(
        &self,
        expected: Option<NonZeroU64>,
        record: &PersonalUiaRecord,
    ) -> Result<(), HostError> {
        self.commit(expected, record, None)
    }

    /// Reconcile one pre-approved profile route without waiting for catalog
    /// readers under an owner epoch. The caller must independently verify the
    /// live owner, exact provider destination and current profile selection.
    ///
    /// # Errors
    /// Refuses a busy catalog, a different snapshot, a policy change or
    /// anything other than a model route change at the next revision.
    pub fn try_replace_profile_route(
        &self,
        current: &PersonalUiaRecord,
        next: &PersonalUiaRecord,
    ) -> Result<(), HostError> {
        let candidate = PersonalUiaRecord {
            config_revision: next.config_revision,
            model_route: next.model_route.clone(),
            ..current.clone()
        };
        if current.profile_policy.is_none()
            || current.model_route == next.model_route
            || &candidate != next
        {
            return Err(HostError::Revoked);
        }
        self.commit(Some(current.config_revision), next, Some(current))
    }

    fn commit(
        &self,
        expected: Option<NonZeroU64>,
        record: &PersonalUiaRecord,
        exact: Option<&PersonalUiaRecord>,
    ) -> Result<(), HostError> {
        let name = Self::record_name(&record.instance)?;
        Self::validate_record(record)
            .map_err(|()| HostError::Protocol("invalid personal UIA metadata".into()))?;
        let entry = CatalogEntry {
            version: VERSION,
            record: record.clone(),
        };
        let bytes = Self::encode(&entry)?;

        let _lock = self.lock(exact.is_some())?;
        let current = self.read_entry(&record.instance, Path::new(&name))?;
        // A definition edit or an approved profile change can never resume
        // a paused assistant or change the custody of a released instance.
        if !record.is_active()
            || !self.mounted_custody_current(record)
            || current.as_ref().map(|old| &old.lifecycle).map_or_else(
                || !record.lifecycle.is_legacy(),
                |old| old != &record.lifecycle,
            )
        {
            return Err(HostError::Revoked);
        }
        if exact.is_some_and(|snapshot| current.as_ref() != Some(snapshot)) {
            return Err(HostError::Revoked);
        }
        if current.as_ref().map(|old| old.config_revision) != expected {
            return Err(HostError::Busy(
                "personal UIA configuration revision changed".into(),
            ));
        }
        let next = match expected {
            Some(revision) => revision.get().checked_add(1),
            None => Some(1),
        };
        if next != Some(record.config_revision.get()) {
            return Err(HostError::Protocol(
                "invalid next personal UIA revision".into(),
            ));
        }
        if current.as_ref().is_some_and(|old| {
            old.created_at != record.created_at
                || old.coordinator_node != record.coordinator_node
                || old.coordinator_key != record.coordinator_key
                || old.canonical_session != record.canonical_session
        }) {
            return Err(HostError::Denied(
                "personal UIA creation time, coordinator and session are fixed".into(),
            ));
        }
        if current.as_ref().is_some_and(|old| {
            old.definition.id == record.definition.id
                && (old.definition.revision > record.definition.revision
                    || (old.definition.revision == record.definition.revision
                        && old.definition.digest != record.definition.digest))
        }) {
            return Err(HostError::Denied(
                "personal UIA definition revision changed".into(),
            ));
        }

        self.reserve_session(record)?;
        self.publish(&name, &bytes, current.as_ref(), record, None)
    }

    /// Reserve and sync the reverse mapping before publishing the instance.
    /// A crash between writes can leave a reservation. Only the same exact
    /// instance can reconcile it, so it cannot expose a second transcript.
    fn reserve_session(&self, record: &PersonalUiaRecord) -> Result<(), HostError> {
        let owner = SessionOwner::for_record(record);
        if self.session_reserved(&owner)? {
            return Ok(());
        }
        self.write_entry(&owner.name(), &Self::encode(&owner)?)
    }

    fn session_reserved(&self, owner: &SessionOwner) -> Result<bool, HostError> {
        match self.read_private::<SessionOwner>(Path::new(&owner.name()))? {
            Some(existing) if existing == *owner => Ok(true),
            Some(_) => Err(HostError::Denied(
                "personal UIA session has an owner".into(),
            )),
            None => Ok(false),
        }
    }

    /// Move exactly `expected` to the next revision of its own definition. A
    /// paused instance stays paused.
    ///
    /// `prepare` runs under the exclusive catalog lock, before publication. It
    /// receives the record that is published next and must not re-enter this
    /// catalog. If it fails, the current record stays.
    ///
    /// # Errors
    /// Refuses a busy catalog, a different snapshot, missing custody and any
    /// change that [`PersonalUiaRecord::definition_successor`] refuses. If
    /// synchronization fails after replacement, read the exact key and
    /// reconcile before retrying.
    pub fn replace_definition(
        &self,
        expected: &PersonalUiaRecord,
        definition: &DefinitionRef,
        prepare: impl FnOnce(&PersonalUiaRecord) -> Result<(), HostError>,
    ) -> Result<PersonalUiaRecord, HostError> {
        let next = expected.definition_successor(definition)?;
        Self::validate_record(&next).map_err(|()| HostError::Revoked)?;
        let name = Self::record_name(&expected.instance)?;
        let bytes = Self::encode(&CatalogEntry {
            version: VERSION,
            record: next.clone(),
        })?;
        let _lock = self.lock(true)?;
        if self
            .read_entry(&expected.instance, Path::new(&name))?
            .as_ref()
            != Some(expected)
            || !self.mounted_custody_current(expected)
            || !self.above_floor(expected)?
        {
            return Err(HostError::Revoked);
        }
        prepare(&next)?;
        self.publish(&name, &bytes, Some(expected), &next, None)?;
        Ok(next)
    }

    fn encode(entry: &impl Serialize) -> Result<Vec<u8>, HostError> {
        Self::encode_within(entry, MAX_RECORD_BYTES)
    }

    fn encode_within(entry: &impl Serialize, max: usize) -> Result<Vec<u8>, HostError> {
        let bytes = serde_json::to_vec(entry)
            .map_err(|_| HostError::Protocol("could not encode personal UIA metadata".into()))?;
        if bytes.len() > max {
            return Err(HostError::Protocol(
                "personal UIA metadata exceeds limit".into(),
            ));
        }
        Ok(bytes)
    }

    fn write_entry(&self, name: &str, bytes: &[u8]) -> Result<(), HostError> {
        match write_atomic_at_with_outcome(
            self.directory.as_fd(),
            OsStr::new(name),
            bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "personal UIA metadata was replaced but its durability is uncertain".into(),
            )),
        }
    }

    fn record_name(key: &AssistantInstanceKey) -> Result<String, HostError> {
        key.scope
            .validate()
            .map_err(|_| HostError::Protocol("invalid personal UIA scope".into()))?;
        let bytes = serde_json::to_vec(key)
            .map_err(|_| HostError::Protocol("could not encode personal UIA identity".into()))?;
        Ok(format!("{}.json", ContentDigest::of(&bytes)))
    }

    fn validate_record(record: &PersonalUiaRecord) -> Result<(), ()> {
        let coordinator = CoordinatorRef {
            node: record.coordinator_node.clone(),
            key_fingerprint: record.coordinator_key,
            epoch: NonZeroU64::MIN,
        };
        coordinator.validate().map_err(|_| ())?;
        record.definition.validate().map_err(|_| ())?;
        record.lifecycle.validate()?;
        if record
            .profile_policy
            .as_ref()
            .and_then(|p| p.device_choices.as_ref())
            .is_some_and(|menu| menu.approved_revision > record.config_revision)
        {
            return Err(());
        }
        if record
            .model_route
            .as_ref()
            .is_some_and(|route| !route.is_valid())
        {
            return Err(());
        }
        if let Some(policy) = &record.profile_policy
            && !record
                .model_route
                .as_ref()
                .is_some_and(|route| policy.validates(route))
        {
            return Err(());
        }
        Ok(())
    }

    fn read_entry(
        &self,
        key: &AssistantInstanceKey,
        name: &Path,
    ) -> Result<Option<PersonalUiaRecord>, HostError> {
        let Some(entry) = self.read_private::<CatalogEntry>(name)? else {
            return Ok(None);
        };
        if entry.version != VERSION || entry.record.instance != *key {
            return Err(HostError::Storage(
                "personal UIA catalog identity or version mismatch".into(),
            ));
        }
        Self::validate_record(&entry.record)
            .map_err(|()| HostError::Storage("invalid stored personal UIA binding".into()))?;
        let expected = SessionOwner::for_record(&entry.record);
        if self
            .read_private::<SessionOwner>(Path::new(&expected.name()))?
            .as_ref()
            != Some(&expected)
        {
            return Err(HostError::Storage(
                "personal UIA session owner mismatch".into(),
            ));
        }
        Ok(Some(entry.record))
    }

    fn read_private<T: DeserializeOwned>(&self, name: &Path) -> Result<Option<T>, HostError> {
        self.read_private_within(name, MAX_RECORD_BYTES)
    }

    fn read_private_within<T: DeserializeOwned>(
        &self,
        name: &Path,
        max: usize,
    ) -> Result<Option<T>, HostError> {
        self.read_bytes_within(name, max)?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|_| HostError::Storage("invalid personal UIA catalog record".into()))
            })
            .transpose()
    }

    fn read_bytes_within(&self, name: &Path, max: usize) -> Result<Option<Vec<u8>>, HostError> {
        let open = || match open_beneath(self.directory.as_fd(), name, OpenMode::read_only()) {
            Ok(file) => file.metadata().map(|meta| Some((file, meta.nlink()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        let mut opened = open()?;
        // Some readers hold no lock. A file replaced right after it was opened
        // has no link left, and one more try finds its successor.
        if matches!(opened, Some((_, 0))) {
            opened = open()?;
        }
        let Some((file, links)) = opened else {
            return Ok(None);
        };
        ensure_private_regular(&file)?;
        if links != 1 {
            return Err(HostError::Storage(
                "personal UIA record has multiple links".into(),
            ));
        }
        let mut bytes = Vec::new();
        file.take(max as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(HostError::Storage(
                "personal UIA catalog record exceeds limit".into(),
            ));
        }
        Ok(Some(bytes))
    }

    fn lock(&self, nonblocking: bool) -> Result<File, HostError> {
        let fd = self.directory.as_fd();
        let name = Path::new(LOCK_NAME);
        let lock = open_beneath(
            fd,
            name,
            OpenMode {
                create: !nonblocking,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        if nonblocking {
            lock.try_lock().map_err(|error| match error {
                std::fs::TryLockError::WouldBlock => {
                    HostError::Busy("personal UIA catalog in use".into())
                }
                std::fs::TryLockError::Error(error) => HostError::from(error),
            })?;
        } else {
            lock.lock()?;
        }
        if lock.metadata()?.nlink() != 1 || !same_file_at(fd, name, &lock)? {
            return Err(HostError::Storage(
                "personal UIA catalog lock changed".into(),
            ));
        }
        Ok(lock)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;

    use harw_protocol::uia::{AssistantInstanceId, AssistantScope};
    use harw_types::TenantId;

    use super::*;

    pub(super) fn test_record() -> Result<PersonalUiaRecord, Box<dyn std::error::Error>> {
        let first = NonZeroU64::MIN;
        Ok(PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("owner")?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "maria".into(),
                },
                instance_id: AssistantInstanceId::parse("assistant-a")?,
            },
            coordinator_node: NodeId::try_from_str("home")?,
            coordinator_key: [2; 32],
            canonical_session: SessionId::try_from_str("canonical-chat")?,
            definition: DefinitionRef {
                id: "alice".into(),
                revision: first,
                digest: ContentDigest::of(b"alice"),
            },
            config_revision: first,
            model_route: None,
        })
    }

    #[test]
    fn a_definition_change_keeps_everything_else_and_prepares_first()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let catalog = PersonalUiaCatalog::open(directory.path())?;
        let active = test_record()?;
        catalog.compare_and_set(None, &active)?;
        let following = |record: &PersonalUiaRecord, content: &[u8]| {
            Some(DefinitionRef {
                id: record.definition.id.clone(),
                revision: record.definition.revision.checked_add(1)?,
                digest: ContentDigest::of(content),
            })
        };
        let second = following(&active, b"alice 2").ok_or("revision overflow")?;

        // A failed preparation leaves the old record.
        assert!(
            catalog
                .replace_definition(&active, &second, |_| Err(HostError::Revoked))
                .is_err()
        );
        assert!(catalog.read(&active.instance)?.as_ref() == Some(&active));

        let mut visible = None;
        let moved = catalog.replace_definition(&active, &second, |next| {
            visible = catalog.read(&next.instance)?;
            Ok(())
        })?;
        assert!(visible.as_ref() == Some(&active));
        assert!(
            moved
                == PersonalUiaRecord {
                    definition: second.clone(),
                    config_revision: active
                        .config_revision
                        .checked_add(1)
                        .ok_or("revision overflow")?,
                    ..active.clone()
                }
        );
        assert!(catalog.read(&active.instance)?.as_ref() == Some(&moved));

        // A paused assistant moves too and stays paused.
        let paused =
            catalog.change_lifecycle(&moved, LifecycleChange::Pause, NonZeroU64::MIN, None)?;
        let third = following(&paused, b"alice 3").ok_or("revision overflow")?;
        // Nobody can publish from a snapshot that is no longer current.
        assert!(
            catalog
                .replace_definition(&moved, &third, |_| Ok(()))
                .is_err()
        );
        let next = catalog.replace_definition(&paused, &third, |_| Ok(()))?;
        assert!(next.lifecycle == paused.lifecycle && !next.is_active());

        let fourth = following(&next, b"alice 4").ok_or("revision overflow")?;
        for refused in [
            DefinitionRef {
                id: "bob".into(),
                ..fourth.clone()
            },
            DefinitionRef {
                digest: next.definition.digest,
                ..fourth.clone()
            },
            DefinitionRef {
                revision: next.definition.revision,
                ..fourth.clone()
            },
        ] {
            assert!(
                catalog
                    .replace_definition(&next, &refused, |_| Ok(()))
                    .is_err()
            );
        }
        let retired =
            catalog.change_lifecycle(&next, LifecycleChange::Retire, NonZeroU64::MIN, None)?;
        assert!(
            catalog
                .replace_definition(&retired, &fourth, |_| Ok(()))
                .is_err()
        );
        assert!(catalog.read(&active.instance)?.as_ref() == Some(&retired));
        Ok(())
    }

    #[test]
    fn catalog_fences_revision_scope_and_canonical_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let writer = PersonalUiaCatalog::open(directory.path())?;
        let other_writer = PersonalUiaCatalog::open(directory.path())?;
        let first = NonZeroU64::MIN;
        let second = first.checked_add(1).ok_or("revision overflow")?;
        let mut record = test_record()?;

        // Old records must retain their exact serialization for existing
        // receipts and launch-authority digests.
        assert!(
            serde_json::to_value(&record)?
                .get("profile_policy")
                .is_none()
        );
        assert!(serde_json::to_value(&record)?.get("created_at").is_none());
        let mut opted_in = record.clone();
        let policy = PersonalUiaProfilePolicy {
            device_choices: None,
            owner_device: harw_types::DeviceId::try_from_str("device")?,
            membership_revision: 1,
            destinations: [("approved".to_owned(), ContentDigest::of(b"target"))].into(),
        };
        opted_in.profile_policy = Some(policy.clone());
        assert!(writer.compare_and_set(None, &opted_in).is_err());
        opted_in.model_route = Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("wrong")?,
            model: ModelId::try_from_str("model")?,
        });
        assert!(writer.compare_and_set(None, &opted_in).is_err());
        opted_in
            .model_route
            .as_mut()
            .ok_or("missing route")?
            .provider = ProviderId::try_from_str("approved")?;
        assert!(PersonalUiaCatalog::validate_record(&opted_in).is_ok());
        let routes = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let catalog = PersonalUiaCatalog::open(routes.path())?;
        catalog.compare_and_set(None, &opted_in)?;
        let mut next = opted_in.clone();
        next.config_revision = second;
        next.created_at = Some(jiff::Timestamp::now());
        assert!(catalog.compare_and_set(Some(first), &next).is_err());
        next.created_at = None;
        next.model_route.as_mut().ok_or("missing route")?.model = ModelId::try_from_str("next")?;
        let reader = catalog.try_read_lock()?;
        assert!(matches!(
            catalog.try_replace_profile_route(&opted_in, &next),
            Err(HostError::Busy(_))
        ));
        drop(reader);
        let mut altered = next.clone();
        altered.profile_policy = None;
        assert!(
            catalog
                .try_replace_profile_route(&opted_in, &altered)
                .is_err()
        );
        let mut stale = opted_in.clone();
        stale.model_route.as_mut().ok_or("missing route")?.model = ModelId::try_from_str("stale")?;
        assert!(catalog.try_replace_profile_route(&stale, &next).is_err());
        assert!(catalog.read(&opted_in.instance)?.as_ref() == Some(&opted_in));
        catalog.try_replace_profile_route(&opted_in, &next)?;
        assert!(catalog.read(&opted_in.instance)?.as_ref() == Some(&next));
        assert!(catalog.try_replace_profile_route(&opted_in, &next).is_err());

        opted_in
            .profile_policy
            .as_mut()
            .ok_or("missing policy")?
            .membership_revision = 0;
        assert!(writer.compare_and_set(None, &opted_in).is_err());
        writer.compare_and_set(None, &record)?;
        assert!(other_writer.read(&record.instance)? == Some(record.clone()));
        let mut foreign_scope = record.instance.clone();
        foreign_scope.scope.user_id = "other".into();
        assert!(writer.read(&foreign_scope)?.is_none());
        let foreign = PersonalUiaRecord {
            instance: foreign_scope,
            ..record.clone()
        };
        assert!(matches!(
            other_writer.compare_and_set(None, &foreign),
            Err(HostError::Denied(_))
        ));

        record.config_revision = second;
        record.model_route = Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("approved-provider")?,
            model: ModelId::try_from_str("approved-model")?,
        });
        let mut moved = record.clone();
        moved.canonical_session = SessionId::try_from_str("other-chat")?;
        assert!(matches!(
            writer.compare_and_set(Some(first), &moved),
            Err(HostError::Denied(_))
        ));
        let mut changed_digest = record.clone();
        changed_digest.definition.digest = ContentDigest::of(b"different-artifact");
        assert!(matches!(
            writer.compare_and_set(Some(first), &changed_digest),
            Err(HostError::Denied(_))
        ));
        other_writer.compare_and_set(Some(first), &record)?;
        assert!(matches!(
            writer.compare_and_set(Some(first), &record),
            Err(HostError::Busy(_))
        ));
        assert!(writer.read(&record.instance)? == Some(record));
        Ok(())
    }
}
