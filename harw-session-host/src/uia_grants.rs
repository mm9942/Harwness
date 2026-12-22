//! Private, exact-device grant storage for one explicitly provisioned UIA.
//! The operator adapter owns approval of changes. The membership authority
//! owns their recipient's identity, including concurrent registry revocation.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use harw_protocol::uia::{
    AssistantCapability, AssistantInstanceKey, AssistantInstanceRef, AssistantSessionRight,
    AssistantSessionScope,
};
use harw_types::{ContentDigest, DeviceId, NodeId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    AssistantDeviceGrant, AssistantGrantAuthority, HostError, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaCatalog,
};

/// The v1 row stores a grant without an end as this upper bound. The operator
/// adapter issues it to a reviewed Owner device, or to another device after a
/// separate permanent approval for its exact role.
pub const UNTIL_REVOKED: Timestamp = Timestamp::MAX;

/// The longest end an owner can choose for a timed grant. The operator adapter
/// checks it before a new grant. The store does not, so longer rows from an
/// older version stay valid until their end.
pub const MAX_TIMED_GRANT: jiff::SignedDuration = jiff::SignedDuration::from_secs(366 * 86_400);

const VERSION: u8 = 1;
const MAX_RECORD_BYTES: u64 = 8 * 1024;
const LOCK: &str = ".uia-grants.lock";
/// Project directories in which one device may start work.
pub const MAX_WORK_STARTS: usize = 4;

/// The trusted roster's ordered read boundary. Hold the authoritative
/// membership and enrolled device/pin policies through `operation`, with
/// the same locks used to revoke or rotate the binding. Callbacks that
/// only check a cache or a previously returned row cannot implement this.
pub trait AssistantMembershipGate: Send + Sync {
    fn with_current_member(
        &self,
        member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError>;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantRow {
    version: u8,
    instance: AssistantInstanceKey,
    coordinator: NodeId,
    coordinator_key: [u8; 32],
    device: DeviceId,
    node: NodeId,
    key_fingerprint: [u8; 32],
    membership_revision: u64,
    revision: NonZeroU64,
    expires_at: Timestamp,
    capabilities: Vec<AssistantCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings_scope: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lifecycle_scope: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    devices_scope: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_scope: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_start: Option<Vec<WorkStart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval_scope: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_scope: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_access: Option<SessionAccess>,
    revoked: bool,
}

/// One project directory in which a device may start work. Clients see only
/// the name.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkStart {
    pub name: String,
    /// Canonical when the grant was written. The admission checks it again.
    pub path: PathBuf,
}

/// The separately granted access to hosted sessions. Steering and stopping
/// exist only for chats that were selected one by one.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionAccess {
    pub rights: Vec<AssistantSessionRight>,
    /// One selection for all of these rights.
    pub scope: AssistantSessionScope,
}

impl SessionAccess {
    /// The two rights to act never cover all sessions, because that would
    /// include future ones. Neither follows from another right.
    #[must_use]
    pub fn valid(&self) -> bool {
        use AssistantSessionRight::{
            ApprovalNotices, Cancel, Follow, ObserveMetadata, ReadHistory, Steer,
        };
        !self.rights.is_empty()
            && self.rights.iter().enumerate().all(|(index, right)| {
                let grantable = match right {
                    ObserveMetadata | ReadHistory | Follow | ApprovalNotices => true,
                    Steer | Cancel => {
                        matches!(self.scope, AssistantSessionScope::Selected { .. })
                    }
                };
                grantable && !self.rights[..index].contains(right)
            })
            && self.scope.valid()
    }
}

/// The rights which no capability names. The v1 permission reply does not
/// report them, and no capability implies one of them.
#[derive(Clone, Copy, Default)]
pub struct HostRights<'a> {
    /// The directories in which the device may start work.
    pub start: &'a [WorkStart],
    /// Answers the questions and approvals that work waits for.
    pub answer: bool,
    /// The sight of hosted sessions. No right over work.
    pub sessions: Option<&'a SessionAccess>,
}

/// The separate rights of one device over the work of an assistant.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct WorkControlGrant {
    pub cancel: bool,
    /// Also pauses and resumes.
    pub steer: bool,
    /// Empty without the right to start work.
    pub start: Vec<WorkStart>,
}

/// Exactly one right over work. None of them implies another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkRight {
    Start,
    Cancel,
    Steer,
}

impl WorkControlGrant {
    #[must_use]
    pub fn permits(&self, right: WorkRight) -> bool {
        match right {
            WorkRight::Start => !self.start.is_empty(),
            WorkRight::Cancel => self.cancel,
            WorkRight::Steer => self.steer,
        }
    }
}

/// Local maintenance view of the exact durable device slot, including expired
/// records and revoked tombstones used for revision compare-and-set.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PersonalUiaGrantState {
    pub node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub membership_revision: u64,
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
    pub capabilities: Vec<AssistantCapability>,
    pub revoked: bool,
}

impl GrantRow {
    fn matches_member(&self, member: &VerifiedUserMembership) -> bool {
        self.device == member.device
            && self.node == member.node
            && self.key_fingerprint == member.key_fingerprint
            && self.membership_revision == member.issued_revision
    }

    fn permits_delivery(
        &self,
        revision: NonZeroU64,
        expires_at: Timestamp,
        capability: AssistantCapability,
    ) -> bool {
        self.revision == revision
            && self.expires_at == expires_at
            && match capability {
                AssistantCapability::SendMessage => {
                    self.capabilities
                        .contains(&AssistantCapability::ReadConversation)
                        && self
                            .capabilities
                            .contains(&AssistantCapability::SendMessage)
                }
                AssistantCapability::DelegateTasks => permits_personal_cycle(&self.capabilities),
                AssistantCapability::ManageLifecycle => {
                    self.lifecycle_scope.is_some() && permits_lifecycle(&self.capabilities)
                }
                AssistantCapability::Configure => {
                    self.settings_scope.is_some() && permits_settings(&self.capabilities)
                }
                AssistantCapability::ManageDevices => {
                    self.devices_scope.is_some() && permits_devices(&self.capabilities)
                }
                AssistantCapability::CancelTasks | AssistantCapability::SteerTasks => {
                    self.control_scope.is_some()
                        && self.capabilities.contains(&capability)
                        && valid_capabilities(&self.capabilities)
                }
                AssistantCapability::ReadPersonaRevision => {
                    permits_persona_revision(&self.capabilities)
                }
                AssistantCapability::Discover
                | AssistantCapability::ReadConversation
                | AssistantCapability::ObserveActivity => self.capabilities.contains(&capability),
                _ => false,
            }
    }
}

#[derive(Default)]
struct OwnerScopes {
    settings: Option<ContentDigest>,
    lifecycle: Option<ContentDigest>,
    devices: Option<ContentDigest>,
    control: Option<ContentDigest>,
    start: Option<Vec<WorkStart>>,
    approvals: Option<ContentDigest>,
    sessions: Option<(ContentDigest, SessionAccess)>,
}

enum GrantRead {
    Lookup,
    Delivery,
}

/// A grant provider mounted against one local coordinator and named UIA.
/// Records retain the stable owner and coordinator pin across restarts.
/// The live coordinator epoch comes from the independently composed host.
pub struct PersonalUiaGrantStore {
    directory: File,
    key: AssistantInstanceKey,
    coordinator_node: NodeId,
    coordinator_key: [u8; 32],
    live_epoch: Option<NonZeroU64>,
    membership: Arc<dyn AssistantMembershipGate>,
    /// Highest revision of each slot, outside of the grant directory.
    floors: Option<PersonalUiaCatalog>,
}

impl PersonalUiaGrantStore {
    /// Open an existing private directory for this assistant's grants.
    pub fn open(
        path: &Path,
        instance: AssistantInstanceRef,
        membership: Arc<dyn AssistantMembershipGate>,
    ) -> Result<Self, HostError> {
        Self::from_directory(File::from(open_dir_nofollow(path)?), instance, membership)
    }

    /// Use a directory already pinned by the trusted coordinator.
    pub fn from_directory(
        directory: File,
        instance: AssistantInstanceRef,
        membership: Arc<dyn AssistantMembershipGate>,
    ) -> Result<Self, HostError> {
        instance.validate().map_err(|_| denied())?;
        Self::from_bound_directory(
            directory,
            instance.key,
            instance.coordinator.node,
            instance.coordinator.key_fingerprint,
            Some(instance.coordinator.epoch),
            membership,
        )
    }

    /// Open offline operator maintenance for a stable coordinator binding.
    /// The caller orders mutations against the authoritative local roster and
    /// its independent device and peer-pin policies. This handle writes only
    /// presentation grants and cannot authorize live requests.
    pub fn from_maintenance_directory(
        directory: File,
        key: AssistantInstanceKey,
        coordinator_node: NodeId,
        coordinator_key: [u8; 32],
        membership: Arc<dyn AssistantMembershipGate>,
    ) -> Result<Self, HostError> {
        key.scope.validate().map_err(|_| denied())?;
        if !valid_identifier(coordinator_node.as_str()) || coordinator_key == [0; 32] {
            return Err(denied());
        }
        Self::from_bound_directory(
            directory,
            key,
            coordinator_node,
            coordinator_key,
            None,
            membership,
        )
    }

    fn from_bound_directory(
        directory: File,
        key: AssistantInstanceKey,
        coordinator_node: NodeId,
        coordinator_key: [u8; 32],
        live_epoch: Option<NonZeroU64>,
        membership: Arc<dyn AssistantMembershipGate>,
    ) -> Result<Self, HostError> {
        ensure_owned_directory(&directory)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            return Err(HostError::Storage(
                "personal UIA grant directory is not private".into(),
            ));
        }
        Ok(Self {
            directory,
            key,
            coordinator_node,
            coordinator_key,
            live_epoch,
            membership,
            floors: None,
        })
    }

    /// Keep the highest revision of each device in the private catalog
    /// directory. A grant which someone copies back is then not current, and
    /// after a restore every new grant starts above the old ones. Without
    /// this, revisions count from the stored row alone.
    ///
    /// # Errors
    /// Refuses a directory that is not private and owned by this process user.
    pub fn with_floor(mut self, catalog: File) -> Result<Self, HostError> {
        self.floors = Some(PersonalUiaCatalog::from_directory(catalog)?);
        Ok(self)
    }

    /// Read one exact local maintenance slot without creating a lock or file.
    /// The mutation methods still check the expected revision under the lock.
    pub fn administrative_state(
        &self,
        device: &DeviceId,
    ) -> Result<Option<PersonalUiaGrantState>, HostError> {
        if self.live_epoch.is_some() {
            return Err(denied());
        }
        let name = self.record_name(device)?;
        let Some(row) = self.read_row(device, Path::new(&name))? else {
            return Ok(None);
        };
        let revoked = row.revoked || self.below_row_floor(&row)?;
        Ok(Some(PersonalUiaGrantState {
            node: row.node,
            key_fingerprint: row.key_fingerprint,
            membership_revision: row.membership_revision,
            revision: row.revision,
            expires_at: row.expires_at,
            capabilities: row.capabilities,
            revoked,
        }))
    }

    /// Hold a previously reviewed local SendMessage grant while publishing one
    /// recall disclosure. The owner command already holds the exact enrolled
    /// membership and catalog guards. This maintenance path grants no live
    /// request authority.
    ///
    /// # Errors
    /// Rejects live grant readers, stale or revoked grants, and lock contention.
    pub fn with_current_maintenance_recall_grant<T>(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        publish: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if self.live_epoch.is_some() || !self.valid_member(member) {
            return Err(HostError::Revoked);
        }
        let _lock = self.read_lock(GrantRead::Delivery)?;
        let row = self.current_row(member)?.ok_or(HostError::Revoked)?;
        if !row.permits_delivery(revision, expires_at, AssistantCapability::SendMessage) {
            return Err(HostError::Revoked);
        }
        publish()
    }

    /// Save a grant or replacement after explicit trusted owner authorization.
    /// The caller supplies authoritative recipient membership and the expected
    /// previous grant revision. Existing revocations survive key rotation and
    /// are replaced only by an explicitly approved higher grant revision.
    pub fn grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
    ) -> Result<NonZeroU64, HostError> {
        self.publish_grant(
            member,
            expected,
            expires_at,
            capabilities,
            OwnerScopes::default(),
            true,
        )
    }

    /// Like [`Self::grant`], but a busy grant slot is refused instead of awaited.
    ///
    /// # Errors
    /// As [`Self::grant`], and `Busy` while another handle holds the slot.
    pub fn try_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
    ) -> Result<NonZeroU64, HostError> {
        self.publish_grant(
            member,
            expected,
            expires_at,
            capabilities,
            OwnerScopes::default(),
            false,
        )
    }

    /// Publish under already-held exact coordinator and catalog authorization.
    /// Refuse a busy grant slot without waiting in the opposite lock order.
    pub fn try_publish_coordinator_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
    ) -> Result<NonZeroU64, HostError> {
        if self.live_epoch.is_none() {
            return Err(denied());
        }
        self.publish_grant(
            member,
            expected,
            expires_at,
            capabilities,
            OwnerScopes::default(),
            false,
        )
    }

    /// Publish only under the existing locked owner review of this catalog,
    /// epoch, enrolled owner device and grant lifetime. Generic grant helpers
    /// cannot grant Configure or copy it to a new policy.
    pub fn try_publish_settings_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<NonZeroU64, HostError> {
        if self.live_epoch.is_none()
            || record.instance != self.key
            || record.coordinator_node != self.coordinator_node
            || record.coordinator_key != self.coordinator_key
            || !record.is_active()
            || !permits_settings(capabilities)
        {
            return Err(denied());
        }
        let scopes = OwnerScopes {
            settings: Some(record.settings_scope()?),
            ..OwnerScopes::default()
        };
        self.publish_grant(member, expected, expires_at, capabilities, scopes, false)
    }

    /// Issue only under an exact local Owner review with the catalog,
    /// membership, approval opt-in, epoch and device policy held. A paused
    /// instance can receive only a discovery and lifecycle recovery grant.
    /// The owner chooses when a timed grant ends. Only [`UNTIL_REVOKED`] has
    /// no end.
    pub fn try_publish_lifecycle_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<NonZeroU64, HostError> {
        use AssistantCapability::{Discover, ManageLifecycle};
        let epoch = self.live_epoch.ok_or_else(denied)?;
        if record.instance != self.key
            || record.coordinator_node != self.coordinator_node
            || record.coordinator_key != self.coordinator_key
            || !record.lifecycle.visible_at(epoch)
            || (!record.is_active() && capabilities != [Discover, ManageLifecycle])
            || !permits_lifecycle(capabilities)
        {
            return Err(denied());
        }
        let scopes = OwnerScopes {
            lifecycle: Some(record.lifecycle_scope()?),
            settings: permits_settings(capabilities)
                .then(|| record.settings_scope())
                .transpose()?,
            ..OwnerScopes::default()
        };
        self.publish_grant(member, expected, expires_at, capabilities, scopes, false)
    }

    /// Issue only under an exact local Owner review of an active instance. The
    /// right to list and revoke device grants has no timed form, and no other
    /// publisher can grant it. It never permits giving a right.
    pub fn try_publish_devices_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<NonZeroU64, HostError> {
        let epoch = self.live_epoch.ok_or_else(denied)?;
        if !self.owns_record(record)
            || !record.lifecycle.visible_at(epoch)
            || !record.is_active()
            || !permits_devices(capabilities)
            || expires_at != UNTIL_REVOKED
        {
            return Err(denied());
        }
        let scopes = OwnerScopes {
            settings: permits_settings(capabilities)
                .then(|| record.settings_scope())
                .transpose()?,
            lifecycle: permits_lifecycle(capabilities)
                .then(|| record.lifecycle_scope())
                .transpose()?,
            devices: Some(devices_scope(record)?),
            ..OwnerScopes::default()
        };
        self.publish_grant(member, expected, expires_at, capabilities, scopes, false)
    }

    /// Issue only under an exact local Owner review of an active instance. The
    /// rights to stop, to steer and to start work, to answer its approvals and
    /// to see hosted sessions have no timed form, and no other publisher can
    /// grant them. Each is reviewed on its own, and the delegation right
    /// implies none of them. `rights` names those that are no capability: the
    /// exact directories for new work, the answer right and the session access.
    ///
    /// # Errors
    /// Refuses a timed grant, a grant without one of these rights, an invalid
    /// directory list or session access and everything the other publishers
    /// refuse.
    pub fn try_publish_control_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
        rights: HostRights<'_>,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<NonZeroU64, HostError> {
        let controls = controls_work(capabilities) || !rights.start.is_empty();
        let epoch = self.live_epoch.ok_or_else(denied)?;
        if !self.owns_record(record)
            || !record.lifecycle.visible_at(epoch)
            || !record.is_active()
            || !valid_capabilities(capabilities)
            || !(controls || rights.answer || rights.sessions.is_some())
            || expires_at != UNTIL_REVOKED
        {
            return Err(denied());
        }
        let scopes = OwnerScopes {
            settings: permits_settings(capabilities)
                .then(|| record.settings_scope())
                .transpose()?,
            lifecycle: permits_lifecycle(capabilities)
                .then(|| record.lifecycle_scope())
                .transpose()?,
            devices: permits_devices(capabilities)
                .then(|| devices_scope(record))
                .transpose()?,
            // The answer right or the session access alone is no control of work.
            control: controls.then(|| control_scope(record)).transpose()?,
            start: (!rights.start.is_empty()).then(|| rights.start.to_vec()),
            approvals: rights.answer.then(|| approval_scope(record)).transpose()?,
            sessions: rights
                .sessions
                .map(|access| Ok::<_, HostError>((session_scope(record)?, access.clone())))
                .transpose()?,
        };
        self.publish_grant(member, expected, expires_at, capabilities, scopes, false)
    }

    /// The rights over work in this exact current grant. It creates nothing,
    /// waits for nobody and is safe inside a delivery of the same store.
    ///
    /// # Errors
    /// Refuses maintenance stores, foreign records, changed memberships or
    /// grants and a contended or unreadable store.
    pub fn work_control(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<WorkControlGrant, HostError> {
        if self.live_epoch.is_none() || !self.owns_record(record) || !self.valid_member(member) {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            self.current_control(member, revision, expires_at, record)
        })
    }

    /// Run one short effect while exactly `right` is current. The store stays
    /// locked against every change of a grant until the effect returned.
    ///
    /// # Errors
    /// As [`Self::work_control`], and `Revoked` without this right.
    pub fn with_current_work_right(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
        right: WorkRight,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if self.live_epoch.is_none() || !self.owns_record(record) || !self.valid_member(member) {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            if !self
                .current_control(member, revision, expires_at, record)?
                .permits(right)
            {
                return Err(HostError::Revoked);
            }
            effect()
        })
    }

    /// The caller holds the membership and a lock of this store. Another host
    /// has no right over work, even if the row survived.
    fn current_control(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<WorkControlGrant, HostError> {
        let scope = control_scope(record)?;
        let row = self
            .current_row(member)?
            .filter(|row| row.revision == revision && row.expires_at == expires_at)
            .ok_or(HostError::Revoked)?;
        if row.control_scope != Some(scope) {
            return Ok(WorkControlGrant::default());
        }
        let permits = |capability| row.permits_delivery(revision, expires_at, capability);
        Ok(WorkControlGrant {
            cancel: permits(AssistantCapability::CancelTasks),
            steer: permits(AssistantCapability::SteerTasks),
            start: row.work_start.unwrap_or_default(),
        })
    }

    /// Whether this exact current grant includes the right to answer the
    /// questions and approvals of the work. It creates nothing, waits for
    /// nobody and is safe inside a delivery of the same store.
    ///
    /// # Errors
    /// Refuses maintenance stores, foreign records, changed memberships or
    /// grants and a contended or unreadable store.
    pub fn answers_approvals(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<bool, HostError> {
        if self.live_epoch.is_none() || !self.owns_record(record) || !self.valid_member(member) {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            self.current_approver(member, revision, expires_at, record)
        })
    }

    /// Run one short effect while the answer right is current. The store stays
    /// locked against every change of a grant until the effect returned.
    ///
    /// # Errors
    /// As [`Self::answers_approvals`], and `Revoked` without this right.
    pub fn with_current_approval_right(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if self.live_epoch.is_none() || !self.owns_record(record) || !self.valid_member(member) {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            if !self.current_approver(member, revision, expires_at, record)? {
                return Err(HostError::Revoked);
            }
            effect()
        })
    }

    /// The caller holds the membership and a lock of this store. Another host
    /// has no answer right, even if the row survived.
    fn current_approver(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<bool, HostError> {
        let scope = approval_scope(record)?;
        let row = self
            .current_row(member)?
            .filter(|row| row.revision == revision && row.expires_at == expires_at)
            .ok_or(HostError::Revoked)?;
        Ok(row.approval_scope == Some(scope))
    }

    /// The session access in this exact current grant, or `None` without it.
    /// It creates nothing, waits for nobody and is safe inside a delivery of
    /// the same store. Another host has none, even if the row survived.
    ///
    /// # Errors
    /// Refuses maintenance stores, foreign records, changed memberships or
    /// grants and a contended or unreadable store.
    pub fn session_access(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<Option<SessionAccess>, HostError> {
        if self.live_epoch.is_none() || !self.owns_record(record) || !self.valid_member(member) {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            let scope = session_scope(record)?;
            let row = self
                .current_row(member)?
                .filter(|row| row.revision == revision && row.expires_at == expires_at)
                .ok_or(HostError::Revoked)?;
            Ok(row
                .session_access
                .filter(|_| row.session_scope == Some(scope)))
        })
    }

    /// Whether this exact current grant includes the management of devices for
    /// this record. It creates nothing, waits for nobody and is safe inside a
    /// delivery of the same store.
    ///
    /// # Errors
    /// Refuses maintenance stores, foreign records, changed memberships and a
    /// contended or unreadable store.
    pub fn manages_devices(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<bool, HostError> {
        if self.live_epoch.is_none() || !self.owns_record(record) || !self.valid_member(member) {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            self.current_manager(member, revision, expires_at, record)
        })
    }

    /// Revoke the grant of another device from inside a delivery to `member`.
    /// `None` means that the grant is missing, changed or already revoked and
    /// that nothing was written. An error after the write leaves the outcome
    /// unknown and must not be retried.
    ///
    /// Lock order: the delivery already holds the store lock shared, so
    /// [`Self::revoke`] would wait for itself. A nested shared lock excludes
    /// every other writer, and an exclusive lock on the target row orders
    /// concurrent managers. A delivery of the target that is already running
    /// can finish. Its next one reads the tombstone.
    ///
    /// # Errors
    /// Refuses the manager's own device, a manager without the current right
    /// and an unreadable or uncertain store.
    pub fn revoke_for_manager(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
        device: &DeviceId,
        expected: NonZeroU64,
    ) -> Result<Option<NonZeroU64>, HostError> {
        if self.live_epoch.is_none()
            || !self.owns_record(record)
            || !self.valid_member(member)
            || device == &member.device
        {
            return Err(denied());
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            if !self.current_manager(member, revision, expires_at, record)? {
                return Err(HostError::Revoked);
            }
            let name = self.record_name(device)?;
            let path = Path::new(&name);
            let directory = self.directory.as_fd();
            let target = match open_beneath(directory, path, OpenMode::read_only()) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            ensure_private_regular(&target)?;
            // A replacement has another inode, so the loser notices the
            // change of the winner even when it opened the row before.
            if target.try_lock().is_err() || !same_file_at(directory, path, &target)? {
                return Ok(None);
            }
            let Some(mut row) = self
                .read_row(device, path)?
                .filter(|row| !row.revoked && row.revision == expected)
            else {
                return Ok(None);
            };
            row.revision = self.next_revision(device, Some(expected))?;
            row.revoked = true;
            self.raise_row_floor(&row)?;
            self.write_row(&name, &row)?;
            Ok(Some(row.revision))
        })
    }

    /// The caller holds the membership and a lock of this store.
    fn current_manager(
        &self,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> Result<bool, HostError> {
        let scope = devices_scope(record)?;
        Ok(self.current_row(member)?.is_some_and(|row| {
            row.permits_delivery(revision, expires_at, AssistantCapability::ManageDevices)
                && row.devices_scope == Some(scope)
        }))
    }

    fn owns_record(&self, record: &crate::uia_catalog::PersonalUiaRecord) -> bool {
        record.instance == self.key
            && record.coordinator_node == self.coordinator_node
            && record.coordinator_key == self.coordinator_key
    }

    fn publish_grant(
        &self,
        member: &VerifiedUserMembership,
        expected: Option<NonZeroU64>,
        expires_at: Timestamp,
        capabilities: &[AssistantCapability],
        scopes: OwnerScopes,
        wait: bool,
    ) -> Result<NonZeroU64, HostError> {
        if !self.valid_member(member)
            || !valid_capabilities(capabilities)
            || scopes.settings.is_some() != capabilities.contains(&AssistantCapability::Configure)
            || scopes.lifecycle.is_some()
                != capabilities.contains(&AssistantCapability::ManageLifecycle)
            || scopes.devices.is_some()
                != capabilities.contains(&AssistantCapability::ManageDevices)
            || !valid_control(
                capabilities,
                scopes.control.is_some(),
                scopes.start.as_deref(),
            )
            || (scopes.approvals.is_some() && !observes_work(capabilities))
            || !valid_sessions(
                capabilities,
                scopes.sessions.is_some(),
                scopes.sessions.as_ref().map(|(_, access)| access),
            )
            || (self.live_epoch.is_none()
                && !matches!(capabilities, [AssistantCapability::Discover]))
        {
            return Err(denied());
        }
        let (session_scope, session_access) = scopes.sessions.unzip();
        self.with_member(member, || {
            let _lock = self.mutation_lock(wait)?;
            if Timestamp::now() >= expires_at {
                return Err(denied());
            }
            let name = self.record_name(&member.device)?;
            let previous = self.read_row(&member.device, Path::new(&name))?;
            if previous.as_ref().map(|row| row.revision) != expected {
                return Err(changed());
            }
            let revision = self.next_revision(&member.device, expected)?;
            let row = GrantRow {
                version: VERSION,
                instance: self.key.clone(),
                coordinator: self.coordinator_node.clone(),
                coordinator_key: self.coordinator_key,
                device: member.device.clone(),
                node: member.node.clone(),
                key_fingerprint: member.key_fingerprint,
                membership_revision: member.issued_revision,
                revision,
                expires_at,
                capabilities: capabilities.to_vec(),
                settings_scope: scopes.settings,
                lifecycle_scope: scopes.lifecycle,
                devices_scope: scopes.devices,
                control_scope: scopes.control,
                work_start: scopes.start,
                approval_scope: scopes.approvals,
                session_scope,
                session_access,
                revoked: false,
            };
            self.raise_row_floor(&row)?;
            self.write_row(&name, &row)?;
            Ok(revision)
        })
    }

    /// Revoke one exact device grant after trusted owner authorization. An
    /// already retired device can still be revoked. The tombstone preserves
    /// the revision fence for any later explicitly approved replacement.
    pub fn revoke(&self, device: &DeviceId, expected: NonZeroU64) -> Result<NonZeroU64, HostError> {
        let _lock = self.lock()?;
        let name = self.record_name(device)?;
        let mut row = self
            .read_row(device, Path::new(&name))?
            .ok_or(HostError::NotFound)?;
        if row.revision != expected {
            return Err(changed());
        }
        if row.revoked {
            return Ok(row.revision);
        }
        row.revision = self.next_revision(device, Some(expected))?;
        row.revoked = true;
        self.raise_row_floor(&row)?;
        self.write_row(&name, &row)?;
        Ok(row.revision)
    }

    fn valid_member(&self, member: &VerifiedUserMembership) -> bool {
        member.tenant == self.key.scope.tenant
            && member.user_id == self.key.scope.user_id
            && member.issued_revision != 0
            && member.key_fingerprint != [0; 32]
            && valid_identifier(member.device.as_str())
            && valid_identifier(member.node.as_str())
    }

    fn matches_live_instance(&self, instance: &AssistantInstanceRef) -> bool {
        self.live_epoch == Some(instance.coordinator.epoch)
            && self.key == instance.key
            && self.coordinator_node == instance.coordinator.node
            && self.coordinator_key == instance.coordinator.key_fingerprint
    }

    fn with_member<T>(
        &self,
        member: &VerifiedUserMembership,
        operation: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let mut operation = Some(operation);
        let mut result = None;
        self.membership.with_current_member(member, &mut || {
            let operation = operation.take().ok_or(HostError::Revoked)?;
            result = Some(operation());
            Ok(())
        })?;
        result.ok_or(HostError::Revoked)?
    }

    fn current_row(&self, member: &VerifiedUserMembership) -> Result<Option<GrantRow>, HostError> {
        let name = self.record_name(&member.device)?;
        let row = self
            .read_row(&member.device, Path::new(&name))?
            .filter(|row| {
                !row.revoked && row.matches_member(member) && Timestamp::now() < row.expires_at
            });
        match row {
            Some(row) if self.below_row_floor(&row)? => Ok(None),
            row => Ok(row),
        }
    }

    fn record_name(&self, device: &DeviceId) -> Result<String, HostError> {
        Ok(format!("grant-{}.json", self.slot(device)?))
    }

    fn slot(&self, device: &DeviceId) -> Result<ContentDigest, HostError> {
        if !valid_identifier(device.as_str()) {
            return Err(denied());
        }
        let bytes = serde_json::to_vec(&("harw.uia.device-grant/v1", &self.key, device))
            .map_err(|_| HostError::Storage("could not encode personal UIA grant key".into()))?;
        Ok(ContentDigest::of(&bytes))
    }

    /// Only the floor of this slot decides. The base of a restore applies to
    /// new grants and must not end one that was made after the restore.
    fn below_row_floor(&self, row: &GrantRow) -> Result<bool, HostError> {
        let Some(floors) = &self.floors else {
            return Ok(false);
        };
        let floor = floors
            .grant_floor(self.slot(&row.device)?)
            .map_err(|_| corrupt())?;
        Ok(row.revision.get() < floor)
    }

    /// The caller holds the lock that orders the writers of this slot.
    fn next_revision(
        &self,
        device: &DeviceId,
        previous: Option<NonZeroU64>,
    ) -> Result<NonZeroU64, HostError> {
        let mut highest = previous.map_or(0, NonZeroU64::get);
        if let Some(floors) = &self.floors {
            for floor in [
                floors.grant_floor(self.slot(device)?),
                floors.grant_base(&self.key),
            ] {
                highest = highest.max(floor.map_err(|_| corrupt())?);
            }
        }
        highest
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(changed)
    }

    /// Runs directly before the row is written. A crash in between leaves a
    /// row that is no longer current, and the same change can be repeated.
    fn raise_row_floor(&self, row: &GrantRow) -> Result<(), HostError> {
        match &self.floors {
            Some(floors) => floors.raise_grant_slot(self.slot(&row.device)?, row.revision),
            None => Ok(()),
        }
    }

    fn read_row(&self, device: &DeviceId, name: &Path) -> Result<Option<GrantRow>, HostError> {
        let directory = self.directory.as_fd();
        let file = match open_beneath(directory, name, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure_private_regular(&file)?;
        let before = file.metadata()?;
        if before.nlink() != 1 || before.len() > MAX_RECORD_BYTES {
            return Err(corrupt());
        }
        let mut bytes = Vec::new();
        (&file).take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        if bytes.len() as u64 != before.len()
            || after.nlink() != 1
            || after.len() != before.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !same_file_at(directory, name, &file)?
        {
            return Err(corrupt());
        }
        let row: GrantRow = serde_json::from_slice(&bytes).map_err(|_| corrupt())?;
        if row.version != VERSION
            || row.instance != self.key
            || row.coordinator != self.coordinator_node
            || row.coordinator_key != self.coordinator_key
            || row.device != *device
            || !valid_identifier(row.node.as_str())
            || row.key_fingerprint == [0; 32]
            || row.membership_revision == 0
            || !valid_capabilities(&row.capabilities)
            || row.settings_scope.is_some()
                != row.capabilities.contains(&AssistantCapability::Configure)
            || row.lifecycle_scope.is_some()
                != row
                    .capabilities
                    .contains(&AssistantCapability::ManageLifecycle)
            || row.devices_scope.is_some()
                != row
                    .capabilities
                    .contains(&AssistantCapability::ManageDevices)
            || !valid_control(
                &row.capabilities,
                row.control_scope.is_some(),
                row.work_start.as_deref(),
            )
            || (row.approval_scope.is_some() && !observes_work(&row.capabilities))
            || !valid_sessions(
                &row.capabilities,
                row.session_scope.is_some(),
                row.session_access.as_ref(),
            )
        {
            return Err(corrupt());
        }
        Ok(Some(row))
    }

    fn write_row(&self, name: &str, row: &GrantRow) -> Result<(), HostError> {
        let bytes = serde_json::to_vec(row).map_err(|_| corrupt())?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(corrupt());
        }
        match write_atomic_at_with_outcome(
            self.directory.as_fd(),
            OsStr::new(name),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "personal UIA grant was replaced but its durability is uncertain".into(),
            )),
        }
    }

    fn read_lock(&self, purpose: GrantRead) -> Result<File, HostError> {
        let directory = self.directory.as_fd();
        let name = Path::new(LOCK);
        // Initial lookup runs on a blocking worker and can establish the lock
        // file. A protected delivery must never create it or wait for a writer.
        let mode = match purpose {
            GrantRead::Lookup => OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
            GrantRead::Delivery => OpenMode::read_only(),
        };
        let lock = open_beneath(directory, name, mode)?;
        ensure_private_regular(&lock)?;
        match purpose {
            GrantRead::Lookup => lock.lock_shared()?,
            GrantRead::Delivery => lock.try_lock_shared().map_err(|_| HostError::Revoked)?,
        }
        if lock.metadata()?.nlink() != 1 || !same_file_at(directory, name, &lock)? {
            return Err(corrupt());
        }
        Ok(lock)
    }

    fn lock(&self) -> Result<File, HostError> {
        self.mutation_lock(true)
    }

    fn mutation_lock(&self, wait: bool) -> Result<File, HostError> {
        let directory = self.directory.as_fd();
        let name = Path::new(LOCK);
        let lock = open_beneath(
            directory,
            name,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        if wait {
            lock.lock()?;
        } else {
            lock.try_lock()
                .map_err(|_| HostError::Busy("personal UIA grant is busy".into()))?;
        }
        if lock.metadata()?.nlink() != 1 || !same_file_at(directory, name, &lock)? {
            return Err(corrupt());
        }
        Ok(lock)
    }
}

impl AssistantGrantAuthority for PersonalUiaGrantStore {
    fn current_grant(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        if !self.matches_live_instance(instance) || !self.valid_member(member) {
            return Ok(None);
        }
        match self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Lookup)?;
            Ok(self.current_row(member)?.map(|row| AssistantDeviceGrant {
                instance: instance.clone(),
                member: member.clone(),
                revision: row.revision,
                expires_at: row.expires_at,
                capabilities: row.capabilities,
                settings_scope: row.settings_scope,
                lifecycle_scope: row.lifecycle_scope,
            }))
        }) {
            Err(HostError::Revoked) => Ok(None),
            result => result,
        }
    }

    fn with_current_send(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        commit: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !self.matches_live_instance(instance) || !self.valid_member(member) {
            return Err(HostError::Revoked);
        }
        self.with_member(member, || {
            let _lock = self.lock()?;
            let row = self.current_row(member)?.ok_or(HostError::Revoked)?;
            if !row.permits_delivery(revision, expires_at, AssistantCapability::SendMessage) {
                return Err(HostError::Revoked);
            }
            commit()
        })
    }

    fn with_current_delivery(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        capability: AssistantCapability,
        deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !self.matches_live_instance(instance) || !self.valid_member(member) {
            return Err(HostError::Revoked);
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            let row = self.current_row(member)?.ok_or(HostError::Revoked)?;
            if !row.permits_delivery(revision, expires_at, capability) {
                return Err(HostError::Revoked);
            }
            deliver()
        })
    }

    fn with_current_notebook_delivery(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        deliver: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !self.matches_live_instance(instance) || !self.valid_member(member) {
            return Err(HostError::Revoked);
        }
        self.with_member(member, || {
            let _lock = self.read_lock(GrantRead::Delivery)?;
            let row = self.current_row(member)?.ok_or(HostError::Revoked)?;
            if !row.permits_delivery(revision, expires_at, AssistantCapability::SendMessage)
                || !row.capabilities.contains(&AssistantCapability::Discover)
            {
                return Err(HostError::Revoked);
            }
            deliver()
        })
    }
}

/// The settings and lifecycle scopes that a grant with `capabilities` on this
/// exact record is bound to. For comparing two reviews, never evidence of a
/// right.
///
/// # Errors
/// Reports a record that cannot be encoded.
pub fn review_scopes(
    record: &crate::uia_catalog::PersonalUiaRecord,
    capabilities: &[AssistantCapability],
) -> Result<(Option<ContentDigest>, Option<ContentDigest>), HostError> {
    let settings = capabilities
        .contains(&AssistantCapability::Configure)
        .then(|| record.settings_scope())
        .transpose()?;
    let lifecycle = capabilities
        .contains(&AssistantCapability::ManageLifecycle)
        .then(|| record.lifecycle_scope())
        .transpose()?;
    Ok((settings, lifecycle))
}

/// Check the exact delegation bundle shared by the host and local operator.
/// An independent persona revision read cannot replace any required right.
#[must_use]
pub fn permits_personal_cycle(capabilities: &[AssistantCapability]) -> bool {
    use AssistantCapability::{
        DelegateTasks, Discover, ObserveActivity, ReadConversation, ReadPersonaRevision,
        SendMessage,
    };

    let required = [
        Discover,
        ReadConversation,
        SendMessage,
        ObserveActivity,
        DelegateTasks,
    ];
    let optional = usize::from(capabilities.contains(&ReadPersonaRevision))
        + usize::from(capabilities.contains(&AssistantCapability::Configure))
        + usize::from(capabilities.contains(&AssistantCapability::ManageLifecycle))
        + usize::from(capabilities.contains(&AssistantCapability::ManageDevices))
        + usize::from(capabilities.contains(&AssistantCapability::CancelTasks))
        + usize::from(capabilities.contains(&AssistantCapability::SteerTasks));
    capabilities.len() == required.len() + optional
        && required.iter().all(|cap| capabilities.contains(cap))
}

pub(crate) fn permits_lifecycle(capabilities: &[AssistantCapability]) -> bool {
    capabilities.contains(&AssistantCapability::ManageLifecycle) && valid_capabilities(capabilities)
}

pub(crate) fn permits_settings(capabilities: &[AssistantCapability]) -> bool {
    capabilities.contains(&AssistantCapability::Configure) && valid_capabilities(capabilities)
}

fn permits_devices(capabilities: &[AssistantCapability]) -> bool {
    capabilities.contains(&AssistantCapability::ManageDevices) && valid_capabilities(capabilities)
}

fn controls_work(capabilities: &[AssistantCapability]) -> bool {
    [
        AssistantCapability::CancelTasks,
        AssistantCapability::SteerTasks,
    ]
    .iter()
    .any(|capability| capabilities.contains(capability))
}

/// Everything needed to see the work before acting on it.
fn observes_work(capabilities: &[AssistantCapability]) -> bool {
    [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
        AssistantCapability::ObserveActivity,
    ]
    .iter()
    .all(|capability| capabilities.contains(capability))
}

/// The scope belongs to exactly the rights over work, and a directory list is
/// complete or absent.
fn valid_control(
    capabilities: &[AssistantCapability],
    scoped: bool,
    start: Option<&[WorkStart]>,
) -> bool {
    scoped == (controls_work(capabilities) || start.is_some())
        && start.is_none_or(|start| observes_work(capabilities) && valid_starts(start))
}

/// The scope and the access exist only together, and only next to the rights
/// to see the work. They are no control of it.
fn valid_sessions(
    capabilities: &[AssistantCapability],
    scoped: bool,
    access: Option<&SessionAccess>,
) -> bool {
    scoped == access.is_some()
        && access.is_none_or(|access| observes_work(capabilities) && access.valid())
}

/// Whether a list of start directories can be granted. Names follow the rule
/// of the wire, which carries nothing else of an entry.
#[must_use]
pub fn valid_starts(start: &[WorkStart]) -> bool {
    (1..=MAX_WORK_STARTS).contains(&start.len())
        && start.iter().enumerate().all(|(index, entry)| {
            valid_start_name(&entry.name)
                && entry.path.is_absolute()
                && entry.path.to_str().is_some()
                && !start[..index]
                    .iter()
                    .any(|other| other.name == entry.name || other.path == entry.path)
        })
}

/// The rule of a workspace name on the wire.
#[must_use]
pub fn valid_start_name(name: &str) -> bool {
    (1..=80).contains(&name.len())
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The definition is left out on purpose. The right lasts until it is revoked
/// and survives a new definition, but it ends when another host takes over.
fn devices_scope(
    record: &crate::uia_catalog::PersonalUiaRecord,
) -> Result<ContentDigest, HostError> {
    host_scope("harw.personal-uia.device-management/v1", record)
}

/// Bound like [`devices_scope`], but to the control of work.
fn control_scope(
    record: &crate::uia_catalog::PersonalUiaRecord,
) -> Result<ContentDigest, HostError> {
    host_scope("harw.personal-uia.work-control/v1", record)
}

/// Bound like [`devices_scope`], but to the answers of approvals.
fn approval_scope(
    record: &crate::uia_catalog::PersonalUiaRecord,
) -> Result<ContentDigest, HostError> {
    host_scope("harw.personal-uia.approval-answers/v1", record)
}

/// Bound like [`devices_scope`], but to the sight of hosted sessions.
fn session_scope(
    record: &crate::uia_catalog::PersonalUiaRecord,
) -> Result<ContentDigest, HostError> {
    host_scope("harw.personal-uia.session-observation/v1", record)
}

fn host_scope(
    label: &str,
    record: &crate::uia_catalog::PersonalUiaRecord,
) -> Result<ContentDigest, HostError> {
    let bytes = serde_json::to_vec(&(
        label,
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.canonical_session,
        record.lifecycle.host,
        record.lifecycle.minimum_epoch,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&bytes))
}

pub(crate) fn permits_persona_revision(capabilities: &[AssistantCapability]) -> bool {
    capabilities.contains(&AssistantCapability::ReadPersonaRevision)
        && valid_capabilities(capabilities)
}

fn valid_capabilities(capabilities: &[AssistantCapability]) -> bool {
    use AssistantCapability::{
        DelegateTasks, Discover, ObserveActivity, ReadConversation, ReadPersonaRevision,
        SendMessage,
    };

    if capabilities.contains(&DelegateTasks) {
        return permits_personal_cycle(capabilities);
    }
    let allowed = [
        Discover,
        ReadConversation,
        SendMessage,
        ObserveActivity,
        ReadPersonaRevision,
        AssistantCapability::Configure,
        AssistantCapability::ManageLifecycle,
        AssistantCapability::ManageDevices,
        AssistantCapability::CancelTasks,
        AssistantCapability::SteerTasks,
    ];
    let chat = [Discover, ReadConversation, SendMessage]
        .iter()
        .all(|cap| capabilities.contains(cap));
    !capabilities.is_empty()
        && (!capabilities.contains(&AssistantCapability::ManageLifecycle)
            || capabilities.contains(&Discover))
        && (!capabilities.contains(&AssistantCapability::Configure) || chat)
        && (!capabilities.contains(&AssistantCapability::ManageDevices) || chat)
        && (!controls_work(capabilities) || observes_work(capabilities))
        && capabilities.len() <= allowed.len()
        && (!capabilities.contains(&ReadPersonaRevision) || capabilities.contains(&Discover))
        && capabilities.iter().enumerate().all(|(index, capability)| {
            allowed.contains(capability) && !capabilities[..index].contains(capability)
        })
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn denied() -> HostError {
    HostError::Denied("personal UIA grant is unavailable".into())
}

fn changed() -> HostError {
    HostError::Busy("personal UIA grant revision changed".into())
}

fn corrupt() -> HostError {
    HostError::Storage("invalid personal UIA grant storage".into())
}

#[cfg(test)]
mod tests {
    use std::{
        fs::Permissions,
        os::unix::fs::PermissionsExt as _,
        sync::{Mutex, mpsc},
    };

    use harw_protocol::uia::{AssistantInstanceId, AssistantScope, CoordinatorRef};
    use harw_types::TenantId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    struct Roster(Mutex<Option<VerifiedUserMembership>>);

    impl AssistantMembershipGate for Roster {
        fn with_current_member(
            &self,
            member: &VerifiedUserMembership,
            operation: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            let current = self.0.lock().map_err(|_| HostError::Revoked)?;
            if current.as_ref() != Some(member) {
                return Err(HostError::Revoked);
            }
            operation()
        }
    }

    fn fixture() -> TestResult<(
        tempfile::TempDir,
        AssistantInstanceRef,
        VerifiedUserMembership,
        Arc<Roster>,
    )> {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "owner".into(),
                },
                instance_id: AssistantInstanceId::parse("uia-example")?,
            },
            coordinator: CoordinatorRef {
                node: NodeId::try_from_str("coordinator")?,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let member = VerifiedUserMembership {
            user_id: instance.key.scope.user_id.clone(),
            tenant: instance.key.scope.tenant.clone(),
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 10,
        };
        let roster = Arc::new(Roster(Mutex::new(Some(member.clone()))));
        Ok((directory, instance, member, roster))
    }

    fn active_record(
        instance: &AssistantInstanceRef,
    ) -> TestResult<crate::uia_catalog::PersonalUiaRecord> {
        Ok(crate::uia_catalog::PersonalUiaRecord {
            instance: instance.key.clone(),
            coordinator_node: instance.coordinator.node.clone(),
            coordinator_key: instance.coordinator.key_fingerprint,
            canonical_session: harw_types::SessionId::new(),
            definition: harw_protocol::uia::DefinitionRef {
                id: "fixture".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            model_route: None,
        })
    }

    /// Accepts each listed member and may be entered again, like the registry.
    struct Roll(Vec<VerifiedUserMembership>);

    impl AssistantMembershipGate for Roll {
        fn with_current_member(
            &self,
            member: &VerifiedUserMembership,
            operation: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            if !self.0.contains(member) {
                return Err(HostError::Revoked);
            }
            operation()
        }
    }

    const MANAGER: [AssistantCapability; 4] = [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
        AssistantCapability::ManageDevices,
    ];

    #[test]
    fn device_management_needs_its_own_permanent_review_of_an_active_instance() -> TestResult {
        use crate::uia_catalog::LifecycleChange;
        use AssistantCapability::{
            Configure, DelegateTasks, ManageDevices, ManageLifecycle, ObserveActivity,
        };

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?;
        let forever = UNTIL_REVOKED;

        assert!(store.grant(&member, None, forever, &MANAGER).is_err());
        assert!(
            store
                .try_publish_coordinator_grant(&member, None, forever, &MANAGER)
                .is_err()
        );
        let mut configured = MANAGER.to_vec();
        configured.push(Configure);
        assert!(
            store
                .try_publish_settings_grant(&member, None, forever, &configured, &record)
                .is_err()
        );
        let mut operated = MANAGER.to_vec();
        operated.push(ManageLifecycle);
        assert!(
            store
                .try_publish_lifecycle_grant(&member, None, forever, &operated, &record)
                .is_err()
        );
        let issue = |expires_at, capabilities: &[AssistantCapability], record: &_| {
            store.try_publish_devices_grant(&member, None, expires_at, capabilities, record)
        };
        assert!(issue(expiry, &MANAGER, &record).is_err());
        assert!(issue(forever, &MANAGER[..3], &record).is_err());
        for missing in 0..3 {
            let mut partial = MANAGER.to_vec();
            partial.remove(missing);
            assert!(issue(forever, &partial, &record).is_err());
        }
        let paused =
            record.lifecycle_successor(LifecycleChange::Pause, instance.coordinator.epoch, None)?;
        assert!(issue(forever, &MANAGER, &paused).is_err());

        let mut all = MANAGER.to_vec();
        all.extend([ObserveActivity, DelegateTasks, Configure, ManageLifecycle]);
        assert!(permits_personal_cycle(&all));
        let revision = issue(forever, &all, &record)?;
        assert!(store.manages_devices(&member, revision, forever, &record)?);
        assert!(!store.manages_devices(&member, revision, expiry, &record)?);

        // A new definition leaves the right alone. Another host ends it.
        let mut redefined = record.clone();
        redefined.definition.digest = ContentDigest::of(b"other definition");
        assert!(store.manages_devices(&member, revision, forever, &redefined)?);
        let mut moved = record.clone();
        moved.lifecycle.host = Some(ContentDigest::of(b"other host"));
        moved.lifecycle.minimum_epoch = Some(instance.coordinator.epoch);
        assert!(!store.manages_devices(&member, revision, forever, &moved)?);

        let retired = store.revoke(&member.device, revision)?;
        assert!(!store.manages_devices(&member, retired, forever, &record)?);
        all.retain(|capability| *capability != ManageDevices);
        let ordinary =
            store.try_publish_lifecycle_grant(&member, Some(retired), forever, &all, &record)?;
        assert!(!store.manages_devices(&member, ordinary, forever, &record)?);
        Ok(())
    }

    #[test]
    fn stored_device_scope_is_optional_but_must_match_the_right() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let path = directory.path().join(store.record_name(&member.device)?);

        let ordinary = store.grant(&member, None, UNTIL_REVOKED, &MANAGER[..3])?;
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains("devices_scope"));
        assert!(store.current_grant(&instance, &member)?.is_some());

        store.try_publish_devices_grant(
            &member,
            Some(ordinary),
            UNTIL_REVOKED,
            &MANAGER,
            &record,
        )?;
        let mut row: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        row.as_object_mut()
            .and_then(|row| row.remove("devices_scope"))
            .ok_or("missing scope")?;
        std::fs::write(&path, serde_json::to_vec(&row)?)?;
        assert!(store.current_grant(&instance, &member).is_err());
        Ok(())
    }

    const WATCHER: [AssistantCapability; 4] = [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
        AssistantCapability::ObserveActivity,
    ];

    fn starts(names: &[&str]) -> Vec<WorkStart> {
        names
            .iter()
            .map(|name| WorkStart {
                name: (*name).to_owned(),
                path: Path::new("/srv").join(name),
            })
            .collect()
    }

    #[test]
    fn each_right_over_work_is_reviewed_and_used_on_its_own() -> TestResult {
        use AssistantCapability::{CancelTasks, DelegateTasks, SteerTasks};

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let forever = UNTIL_REVOKED;
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?;
        let with = |extra: &[AssistantCapability]| {
            let mut capabilities = WATCHER.to_vec();
            capabilities.extend_from_slice(extra);
            capabilities
        };
        let issue =
            |expected, expires_at, capabilities: &[AssistantCapability], start: &[WorkStart]| {
                store.try_publish_control_grant(
                    &member,
                    expected,
                    expires_at,
                    capabilities,
                    HostRights {
                        start,
                        ..HostRights::default()
                    },
                    &record,
                )
            };

        // No other publisher, no timed form, no partial basis, no empty right.
        for right in [CancelTasks, SteerTasks] {
            let capabilities = with(&[right]);
            assert!(store.grant(&member, None, forever, &capabilities).is_err());
            assert!(
                store
                    .try_publish_coordinator_grant(&member, None, forever, &capabilities)
                    .is_err()
            );
            assert!(issue(None, expiry, &capabilities, &[]).is_err());
            for missing in 0..WATCHER.len() {
                let mut partial = capabilities.clone();
                partial.remove(missing);
                assert!(issue(None, forever, &partial, &[]).is_err());
            }
        }
        assert!(issue(None, forever, &WATCHER, &[]).is_err());
        assert!(issue(None, forever, &WATCHER[..3], &starts(&["notes"])).is_err());
        let mut relative = starts(&["notes"]);
        relative[0].path = "notes".into();
        for invalid in [
            relative,
            starts(&["a b"]),
            starts(&["notes", "notes"]),
            starts(&["a", "b", "c", "d", "e"]),
        ] {
            assert!(issue(None, forever, &WATCHER, &invalid).is_err());
        }

        let mut expected = None;
        for (capabilities, start, allowed) in [
            (with(&[CancelTasks]), Vec::new(), WorkRight::Cancel),
            (with(&[SteerTasks]), Vec::new(), WorkRight::Steer),
            (WATCHER.to_vec(), starts(&["notes"]), WorkRight::Start),
        ] {
            let revision = issue(expected, forever, &capabilities, &start)?;
            expected = Some(revision);
            let granted = store.work_control(&member, revision, forever, &record)?;
            assert!(granted.start == start);
            for right in [WorkRight::Start, WorkRight::Cancel, WorkRight::Steer] {
                assert_eq!(granted.permits(right), right == allowed);
                let mut ran = false;
                let outcome = store.with_current_work_right(
                    &member,
                    revision,
                    forever,
                    &record,
                    right,
                    &mut || {
                        ran = true;
                        Ok(())
                    },
                );
                assert_eq!((outcome.is_ok(), ran), (right == allowed, right == allowed));
            }
        }

        // The right to delegate gives none of the three.
        let delegated = store.grant(&member, expected, forever, &with(&[DelegateTasks]))?;
        assert!(
            store.work_control(&member, delegated, forever, &record)?
                == WorkControlGrant::default()
        );
        Ok(())
    }

    #[test]
    fn rights_over_work_end_with_the_grant_and_with_the_host() -> TestResult {
        use AssistantCapability::{
            CancelTasks, Configure, DelegateTasks, ManageDevices, ManageLifecycle, SteerTasks,
        };

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let mut all = WATCHER.to_vec();
        all.extend([
            DelegateTasks,
            Configure,
            ManageLifecycle,
            ManageDevices,
            CancelTasks,
            SteerTasks,
        ]);
        assert!(permits_personal_cycle(&all));
        let revision = store.try_publish_control_grant(
            &member,
            None,
            UNTIL_REVOKED,
            &all,
            HostRights {
                start: &starts(&["notes", "offers"]),
                ..HostRights::default()
            },
            &record,
        )?;
        // The other reviewed rights keep their own scopes.
        let current = store
            .current_grant(&instance, &member)?
            .ok_or("lost combined grant")?;
        assert!(current.settings_scope == Some(record.settings_scope()?));
        assert!(current.lifecycle_scope == Some(record.lifecycle_scope()?));
        assert!(store.manages_devices(&member, revision, UNTIL_REVOKED, &record)?);
        let granted = store.work_control(&member, revision, UNTIL_REVOKED, &record)?;
        assert!(granted.cancel && granted.steer && granted.start.len() == 2);

        let mut moved = record.clone();
        moved.lifecycle.host = Some(ContentDigest::of(b"other host"));
        moved.lifecycle.minimum_epoch = Some(instance.coordinator.epoch);
        assert!(
            store.work_control(&member, revision, UNTIL_REVOKED, &moved)?
                == WorkControlGrant::default()
        );
        let mut ran = false;
        assert!(
            store
                .with_current_work_right(
                    &member,
                    revision,
                    UNTIL_REVOKED,
                    &moved,
                    WorkRight::Cancel,
                    &mut || {
                        ran = true;
                        Ok(())
                    },
                )
                .is_err()
        );
        store.revoke(&member.device, revision)?;
        assert!(
            store
                .with_current_work_right(
                    &member,
                    revision,
                    UNTIL_REVOKED,
                    &record,
                    WorkRight::Cancel,
                    &mut || {
                        ran = true;
                        Ok(())
                    },
                )
                .is_err()
        );
        assert!(!ran);
        assert!(matches!(
            store.work_control(&member, revision, UNTIL_REVOKED, &record),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn stored_rights_over_work_are_optional_but_must_match_their_scope() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let path = directory.path().join(store.record_name(&member.device)?);

        // An earlier row is read and written back in exactly the same form.
        let ordinary = store.grant(&member, None, UNTIL_REVOKED, &WATCHER)?;
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains("control_scope") && !text.contains("work_start"));
        let row: GrantRow = serde_json::from_str(&text)?;
        assert_eq!(serde_json::to_string(&row)?, text);

        store.try_publish_control_grant(
            &member,
            Some(ordinary),
            UNTIL_REVOKED,
            &WATCHER,
            HostRights {
                start: &starts(&["notes"]),
                ..HostRights::default()
            },
            &record,
        )?;
        let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        for field in ["control_scope", "work_start"] {
            let mut damaged = stored.clone();
            damaged
                .as_object_mut()
                .and_then(|row| row.remove(field))
                .ok_or("missing field")?;
            std::fs::write(&path, serde_json::to_vec(&damaged)?)?;
            assert!(store.current_grant(&instance, &member).is_err(), "{field}");
        }
        Ok(())
    }

    const ANSWER: HostRights<'static> = HostRights {
        start: &[],
        answer: true,
        sessions: None,
    };

    /// Whether the store reports the answer right and runs an effect with it.
    fn answers(
        store: &PersonalUiaGrantStore,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        record: &crate::uia_catalog::PersonalUiaRecord,
    ) -> TestResult<bool> {
        let reported = store.answers_approvals(member, revision, UNTIL_REVOKED, record)?;
        let mut ran = false;
        let outcome =
            store.with_current_approval_right(member, revision, UNTIL_REVOKED, record, &mut || {
                ran = true;
                Ok(())
            });
        assert_eq!((outcome.is_ok(), ran), (reported, reported));
        Ok(reported)
    }

    #[test]
    fn the_answer_right_is_reviewed_and_used_on_its_own() -> TestResult {
        use AssistantCapability::{
            CancelTasks, Configure, DelegateTasks, ManageDevices, ManageLifecycle, SteerTasks,
        };

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let forever = UNTIL_REVOKED;
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?;
        let with = |extra: &[AssistantCapability]| {
            let mut capabilities = WATCHER.to_vec();
            capabilities.extend_from_slice(extra);
            capabilities
        };
        let issue =
            |expected, expires_at, capabilities: &[AssistantCapability], rights: HostRights<'_>| {
                store.try_publish_control_grant(
                    &member,
                    expected,
                    expires_at,
                    capabilities,
                    rights,
                    &record,
                )
            };

        // No timed form, no partial basis and no grant without any right.
        assert!(issue(None, expiry, &WATCHER, ANSWER).is_err());
        assert!(issue(None, forever, &WATCHER, HostRights::default()).is_err());
        for missing in 0..WATCHER.len() {
            let mut partial = WATCHER.to_vec();
            partial.remove(missing);
            assert!(issue(None, forever, &partial, ANSWER).is_err());
        }

        // Alone it is no right over the work itself.
        let alone = issue(None, forever, &WATCHER, ANSWER)?;
        assert!(answers(&store, &member, alone, &record)?);
        assert!(
            store.work_control(&member, alone, forever, &record)? == WorkControlGrant::default()
        );
        assert!(
            store
                .answers_approvals(&member, alone, expiry, &record)
                .is_err()
        );

        // None of the rights over work brings it along, and both can hold.
        let start = starts(&["notes"]);
        let mut expected = Some(alone);
        for (capabilities, start) in [
            (with(&[CancelTasks]), &start[..0]),
            (with(&[SteerTasks]), &start[..0]),
            (WATCHER.to_vec(), &start[..]),
        ] {
            for answer in [false, true] {
                let rights = HostRights {
                    start,
                    answer,
                    sessions: None,
                };
                let revision = issue(expected, forever, &capabilities, rights)?;
                expected = Some(revision);
                assert_eq!(answers(&store, &member, revision, &record)?, answer);
                let granted = store.work_control(&member, revision, forever, &record)?;
                assert!(granted != WorkControlGrant::default());
                assert_eq!(granted.start.len(), start.len());
            }
        }

        // No other publisher yields it, with whatever capabilities.
        let sent = store.grant(&member, expected, forever, &WATCHER)?;
        assert!(!answers(&store, &member, sent, &record)?);
        let delegated = store.grant(&member, Some(sent), forever, &with(&[DelegateTasks]))?;
        assert!(!answers(&store, &member, delegated, &record)?);
        let coordinated =
            store.try_publish_coordinator_grant(&member, Some(delegated), forever, &WATCHER)?;
        assert!(!answers(&store, &member, coordinated, &record)?);
        let settings = store.try_publish_settings_grant(
            &member,
            Some(coordinated),
            forever,
            &with(&[Configure]),
            &record,
        )?;
        assert!(!answers(&store, &member, settings, &record)?);
        let lifecycle = store.try_publish_lifecycle_grant(
            &member,
            Some(settings),
            forever,
            &with(&[ManageLifecycle]),
            &record,
        )?;
        assert!(!answers(&store, &member, lifecycle, &record)?);
        let devices = store.try_publish_devices_grant(
            &member,
            Some(lifecycle),
            forever,
            &with(&[ManageDevices]),
            &record,
        )?;
        assert!(!answers(&store, &member, devices, &record)?);
        Ok(())
    }

    #[test]
    fn the_answer_right_ends_with_the_grant_and_with_the_host() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let revision = store.try_publish_control_grant(
            &member,
            None,
            UNTIL_REVOKED,
            &WATCHER,
            ANSWER,
            &record,
        )?;
        let mut redefined = record.clone();
        redefined.definition.digest = ContentDigest::of(b"other definition");
        assert!(answers(&store, &member, revision, &redefined)?);
        let mut moved = record.clone();
        moved.lifecycle.host = Some(ContentDigest::of(b"other host"));
        moved.lifecycle.minimum_epoch = Some(instance.coordinator.epoch);
        assert!(!answers(&store, &member, revision, &moved)?);

        store.revoke(&member.device, revision)?;
        let mut ran = false;
        assert!(
            store
                .with_current_approval_right(&member, revision, UNTIL_REVOKED, &record, &mut || {
                    ran = true;
                    Ok(())
                },)
                .is_err()
        );
        assert!(!ran);
        assert!(matches!(
            store.answers_approvals(&member, revision, UNTIL_REVOKED, &record),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn a_stored_answer_right_is_optional_but_needs_the_sight_of_the_work() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let path = directory.path().join(store.record_name(&member.device)?);

        // An earlier row is read and written back in exactly the same form.
        let ordinary = store.grant(&member, None, UNTIL_REVOKED, &WATCHER)?;
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains("approval_scope"));
        let row: GrantRow = serde_json::from_str(&text)?;
        assert_eq!(serde_json::to_string(&row)?, text);

        store.try_publish_control_grant(
            &member,
            Some(ordinary),
            UNTIL_REVOKED,
            &WATCHER,
            ANSWER,
            &record,
        )?;
        let mut stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert!(stored.get("approval_scope").is_some());
        assert!(stored.get("control_scope").is_none());
        assert!(store.current_grant(&instance, &member)?.is_some());
        stored["capabilities"]
            .as_array_mut()
            .ok_or("capabilities")?
            .retain(|capability| *capability != "observe_activity");
        std::fs::write(&path, serde_json::to_vec(&stored)?)?;
        assert!(store.current_grant(&instance, &member).is_err());
        Ok(())
    }

    /// Every grantable right for exactly one session.
    fn sight() -> TestResult<SessionAccess> {
        use AssistantSessionRight::{ApprovalNotices, Follow, ObserveMetadata, ReadHistory};
        Ok(SessionAccess {
            rights: vec![ObserveMetadata, ReadHistory, Follow, ApprovalNotices],
            scope: AssistantSessionScope::Selected {
                sessions: vec![harw_types::SessionId::try_from_str("s1")?],
            },
        })
    }

    #[test]
    fn session_access_is_reviewed_and_used_on_its_own() -> TestResult {
        use AssistantCapability::{
            CancelTasks, Configure, DelegateTasks, ManageDevices, ManageLifecycle, SteerTasks,
        };
        use AssistantSessionRight::{Cancel, Follow, Steer};

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let forever = UNTIL_REVOKED;
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?;
        let access = sight()?;
        let with = |extra: &[AssistantCapability]| {
            let mut capabilities = WATCHER.to_vec();
            capabilities.extend_from_slice(extra);
            capabilities
        };
        let issue = |expected,
                     expires_at,
                     capabilities: &[AssistantCapability],
                     sessions: &SessionAccess| {
            store.try_publish_control_grant(
                &member,
                expected,
                expires_at,
                capabilities,
                HostRights {
                    sessions: Some(sessions),
                    ..HostRights::default()
                },
                &record,
            )
        };
        let seen = |revision| store.session_access(&member, revision, forever, &record);

        // No timed form, no partial basis and no empty list.
        assert!(issue(None, expiry, &WATCHER, &access).is_err());
        for missing in 0..WATCHER.len() {
            let mut partial = WATCHER.to_vec();
            partial.remove(missing);
            assert!(issue(None, forever, &partial, &access).is_err());
        }
        // The rights to act need sessions that were selected one by one.
        for rights in [vec![Steer], vec![Cancel], vec![Follow, Steer, Cancel]] {
            let selected = SessionAccess {
                rights,
                scope: access.scope.clone(),
            };
            assert!(selected.valid());
        }
        let all = AssistantSessionScope::All {};
        for (rights, scope) in [
            (vec![], access.scope.clone()),
            (vec![Follow, Follow], access.scope.clone()),
            (vec![Steer], all.clone()),
            (vec![Follow, Cancel], all),
        ] {
            let refused = SessionAccess { rights, scope };
            assert!(!refused.valid());
            assert!(issue(None, forever, &WATCHER, &refused).is_err());
        }
        let nothing = SessionAccess {
            rights: access.rights.clone(),
            scope: AssistantSessionScope::Selected { sessions: vec![] },
        };
        assert!(issue(None, forever, &WATCHER, &nothing).is_err());

        // Alone it is no right over the work and answers nothing.
        let alone = issue(None, forever, &WATCHER, &access)?;
        assert!(seen(alone)?.as_ref() == Some(&access));
        assert!(
            store.work_control(&member, alone, forever, &record)? == WorkControlGrant::default()
        );
        assert!(!answers(&store, &member, alone, &record)?);
        assert!(
            store
                .session_access(&member, alone, expiry, &record)
                .is_err()
        );

        // The other separate rights do not bring it along.
        let start = starts(&["notes"]);
        let others = store.try_publish_control_grant(
            &member,
            Some(alone),
            forever,
            &with(&[CancelTasks, SteerTasks]),
            HostRights {
                start: &start,
                answer: true,
                sessions: None,
            },
            &record,
        )?;
        assert!(seen(others)?.is_none());

        // No other publisher yields it, with whatever capabilities.
        let sent = store.grant(&member, Some(others), forever, &WATCHER)?;
        assert!(seen(sent)?.is_none());
        let delegated = store.grant(&member, Some(sent), forever, &with(&[DelegateTasks]))?;
        assert!(seen(delegated)?.is_none());
        let coordinated =
            store.try_publish_coordinator_grant(&member, Some(delegated), forever, &WATCHER)?;
        assert!(seen(coordinated)?.is_none());
        let settings = store.try_publish_settings_grant(
            &member,
            Some(coordinated),
            forever,
            &with(&[Configure]),
            &record,
        )?;
        assert!(seen(settings)?.is_none());
        let lifecycle = store.try_publish_lifecycle_grant(
            &member,
            Some(settings),
            forever,
            &with(&[ManageLifecycle]),
            &record,
        )?;
        assert!(seen(lifecycle)?.is_none());
        let devices = store.try_publish_devices_grant(
            &member,
            Some(lifecycle),
            forever,
            &with(&[ManageDevices]),
            &record,
        )?;
        assert!(seen(devices)?.is_none());
        Ok(())
    }

    #[test]
    fn session_access_ends_with_the_grant_and_with_the_host() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let access = sight()?;
        let revision = store.try_publish_control_grant(
            &member,
            None,
            UNTIL_REVOKED,
            &WATCHER,
            HostRights {
                sessions: Some(&access),
                ..HostRights::default()
            },
            &record,
        )?;
        let seen = |record: &crate::uia_catalog::PersonalUiaRecord| {
            store.session_access(&member, revision, UNTIL_REVOKED, record)
        };
        let mut redefined = record.clone();
        redefined.definition.digest = ContentDigest::of(b"other definition");
        assert!(seen(&redefined)?.is_some());
        let mut moved = record.clone();
        moved.lifecycle.host = Some(ContentDigest::of(b"other host"));
        moved.lifecycle.minimum_epoch = Some(instance.coordinator.epoch);
        assert!(seen(&moved)?.is_none());

        store.revoke(&member.device, revision)?;
        assert!(matches!(seen(&record), Err(HostError::Revoked)));
        Ok(())
    }

    #[test]
    fn stored_session_access_is_optional_but_complete_and_never_acts_on_all() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let path = directory.path().join(store.record_name(&member.device)?);

        // An earlier row is read and written back in exactly the same form.
        let ordinary = store.grant(&member, None, UNTIL_REVOKED, &WATCHER)?;
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains("session_"));
        let row: GrantRow = serde_json::from_str(&text)?;
        assert_eq!(serde_json::to_string(&row)?, text);

        let access = sight()?;
        store.try_publish_control_grant(
            &member,
            Some(ordinary),
            UNTIL_REVOKED,
            &WATCHER,
            HostRights {
                sessions: Some(&access),
                ..HostRights::default()
            },
            &record,
        )?;
        let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert!(stored.get("control_scope").is_none());
        assert!(stored.get("approval_scope").is_none());
        assert!(store.current_grant(&instance, &member)?.is_some());
        for field in ["session_scope", "session_access"] {
            let mut damaged = stored.clone();
            damaged
                .as_object_mut()
                .and_then(|row| row.remove(field))
                .ok_or("missing field")?;
            std::fs::write(&path, serde_json::to_vec(&damaged)?)?;
            assert!(store.current_grant(&instance, &member).is_err(), "{field}");
        }
        let mut acting = stored;
        acting["session_access"]["rights"] = serde_json::json!(["follow", "steer"]);
        acting["session_access"]["scope"] = serde_json::to_value(AssistantSessionScope::All {})?;
        std::fs::write(&path, serde_json::to_vec(&acting)?)?;
        assert!(store.current_grant(&instance, &member).is_err());
        Ok(())
    }

    #[test]
    fn a_manager_revokes_another_device_inside_its_own_delivery() -> TestResult {
        let (directory, instance, member, _) = fixture()?;
        let mut target = member.clone();
        target.device = DeviceId::try_from_str("tablet")?;
        target.node = NodeId::try_from_str("tablet-node")?;
        target.key_fingerprint = [4; 32];
        let store = PersonalUiaGrantStore::open(
            directory.path(),
            instance.clone(),
            Arc::new(Roll(vec![member.clone(), target.clone()])),
        )?;
        let record = active_record(&instance)?;
        let forever = UNTIL_REVOKED;
        let plain = store.grant(&target, None, forever, &MANAGER[..3])?;
        let manager = store.try_publish_devices_grant(&member, None, forever, &MANAGER, &record)?;
        let missing = DeviceId::try_from_str("absent")?;
        let wrong = plain.checked_add(1).ok_or("revision")?;
        let end = |device: &DeviceId, expected| {
            store.revoke_for_manager(&member, manager, forever, &record, device, expected)
        };

        // The outer delivery holds the store lock shared the whole time.
        let mut outcome = None;
        store.with_current_notebook_delivery(&instance, &member, manager, forever, &mut || {
            assert_eq!(end(&missing, plain)?, None);
            assert_eq!(end(&target.device, wrong)?, None);
            assert!(end(&member.device, manager).is_err());
            assert!(
                store
                    .revoke_for_manager(&target, plain, forever, &record, &member.device, manager)
                    .is_err()
            );
            outcome = end(&target.device, plain)?;
            assert_eq!(end(&target.device, plain)?, None);
            Ok(())
        })?;
        let tombstone = outcome.ok_or("nothing revoked")?;
        assert_eq!(tombstone, wrong);
        assert_eq!(end(&target.device, tombstone)?, None);
        assert!(store.current_grant(&instance, &target)?.is_none());
        assert!(store.current_grant(&instance, &member)?.is_some());

        // A new local approval still has to name the tombstone.
        for stale in [None, Some(plain)] {
            assert!(store.grant(&target, stale, forever, &MANAGER[..3]).is_err());
        }
        store.grant(&target, Some(tombstone), forever, &MANAGER[..3])?;

        store.revoke(&member.device, manager)?;
        assert!(matches!(
            end(&target.device, tombstone),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn lifecycle_requires_an_exact_owner_review_and_survives_only_its_host() -> TestResult {
        use crate::uia_catalog::LifecycleChange;
        use AssistantCapability::{
            Configure, Discover, ManageLifecycle, ReadConversation, SendMessage,
        };

        let (directory, instance, member, roster) = fixture()?;
        let epoch = instance.coordinator.epoch;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let record = active_record(&instance)?;
        let pause = record.lifecycle_successor(LifecycleChange::Pause, epoch, None)?;
        assert!(record.lifecycle_scope()? == pause.lifecycle_scope()?);
        let mut moved = pause.clone();
        moved.lifecycle.host = Some(ContentDigest::of(b"other host"));
        moved.lifecycle.minimum_epoch = Some(epoch);
        assert!(record.lifecycle_scope()? != moved.lifecycle_scope()?);
        let permissions = [Discover, ManageLifecycle];
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(300))?;
        let past = Timestamp::now().checked_sub(jiff::SignedDuration::from_secs(1))?;
        let distant = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(30 * 24))?;
        assert!(store.grant(&member, None, expiry, &permissions).is_err());
        assert!(
            store
                .try_publish_coordinator_grant(&member, None, expiry, &permissions)
                .is_err()
        );
        assert!(
            store
                .try_publish_settings_grant(&member, None, expiry, &permissions, &record)
                .is_err()
        );
        assert!(
            store
                .try_publish_lifecycle_grant(&member, None, past, &permissions, &record)
                .is_err()
        );
        assert!(
            store
                .try_publish_lifecycle_grant(
                    &member,
                    None,
                    expiry,
                    &[Discover, ReadConversation, SendMessage, ManageLifecycle],
                    &pause
                )
                .is_err()
        );
        let revision =
            store.try_publish_lifecycle_grant(&member, None, expiry, &permissions, &pause)?;
        let current = store
            .current_grant(&instance, &member)?
            .ok_or("lost lifecycle grant")?;
        assert!(current.lifecycle_scope == Some(record.lifecycle_scope()?));
        assert!(current.settings_scope.is_none());
        let deliver = |capability| {
            store.with_current_delivery(
                &instance,
                &member,
                revision,
                expiry,
                capability,
                &mut || Ok(()),
            )
        };
        deliver(ManageLifecycle)?;
        for other in [ReadConversation, SendMessage, Configure] {
            assert!(deliver(other).is_err());
        }
        let retired = store.revoke(&member.device, revision)?;
        assert!(deliver(ManageLifecycle).is_err());

        // The owner chooses the time. There is no upper limit of one day.
        let long = store.try_publish_lifecycle_grant(
            &member,
            Some(retired),
            distant,
            &permissions,
            &record,
        )?;
        let retired = store.revoke(&member.device, long)?;

        // A new review can issue the same rights until they are revoked.
        let permanent = store.try_publish_lifecycle_grant(
            &member,
            Some(retired),
            UNTIL_REVOKED,
            &permissions,
            &record,
        )?;
        let current = store
            .current_grant(&instance, &member)?
            .ok_or("lost permanent lifecycle grant")?;
        assert_eq!(current.expires_at, UNTIL_REVOKED);
        assert!(current.lifecycle_scope == Some(record.lifecycle_scope()?));
        let deliver_until = |expires_at| {
            store.with_current_delivery(
                &instance,
                &member,
                permanent,
                expires_at,
                ManageLifecycle,
                &mut || Ok(()),
            )
        };
        deliver_until(UNTIL_REVOKED)?;
        assert!(deliver_until(expiry).is_err());
        store.revoke(&member.device, permanent)?;
        assert!(deliver_until(UNTIL_REVOKED).is_err());
        assert!(store.current_grant(&instance, &member)?.is_none());
        Ok(())
    }

    #[test]
    fn cycle_requires_all_five_explicit_grants_under_live_membership() -> TestResult {
        use AssistantCapability::{
            Configure, DelegateTasks, Discover, ObserveActivity, ReadConversation, SendMessage,
        };

        let (directory, instance, member, roster) = fixture()?;
        let store =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let all = [
            Discover,
            ReadConversation,
            SendMessage,
            ObserveActivity,
            DelegateTasks,
        ];
        let expiry = Timestamp::MAX;
        for missing in 0..4 {
            let mut partial = all.to_vec();
            partial.remove(missing);
            assert!(store.grant(&member, None, expiry, &partial).is_err());
        }
        for extra in [DelegateTasks, Configure] {
            let mut invalid = all;
            invalid[0] = extra;
            assert!(store.grant(&member, None, expiry, &invalid).is_err());
        }
        let ordinary = store.grant(&member, None, expiry, &all[..4])?;
        let mut effects = 0;
        let mut deliver = |revision, deadline| {
            store.with_current_delivery(
                &instance,
                &member,
                revision,
                deadline,
                DelegateTasks,
                &mut || {
                    assert!(roster.0.try_lock().is_err());
                    effects += 1;
                    Ok(())
                },
            )
        };
        assert!(deliver(ordinary, expiry).is_err());
        let approved = store.grant(&member, Some(ordinary), expiry, &all)?;
        assert!(deliver(ordinary, expiry).is_err());
        assert!(deliver(approved, Timestamp::UNIX_EPOCH).is_err());
        {
            let _publishing = store.lock()?;
            assert!(deliver(approved, expiry).is_err());
        }
        deliver(approved, expiry)?;
        *roster.0.lock().map_err(|_| HostError::Revoked)? = None;
        assert!(deliver(approved, expiry).is_err());
        *roster.0.lock().map_err(|_| HostError::Revoked)? = Some(member.clone());
        store.revoke(&member.device, approved)?;
        assert!(deliver(approved, expiry).is_err());
        assert_eq!(effects, 1);
        Ok(())
    }

    #[test]
    fn persona_revision_requires_discovery_and_the_exact_live_device_grant() -> TestResult {
        use AssistantCapability::{
            Configure, DelegateTasks, Discover, ObserveActivity, ReadConversation,
            ReadPersonaRevision, SendMessage,
        };

        let (directory, instance, member, roster) = fixture()?;
        let store =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let expiry = Timestamp::MAX;
        for invalid in [
            &[ReadPersonaRevision][..],
            &[
                ReadConversation,
                SendMessage,
                ObserveActivity,
                ReadPersonaRevision,
            ],
            &[Discover, ReadPersonaRevision, ReadPersonaRevision],
            &[Discover, ReadPersonaRevision, Configure],
        ] {
            assert!(store.grant(&member, None, expiry, invalid).is_err());
        }
        let prior = store.grant(&member, None, expiry, &[Discover, ObserveActivity])?;
        let mut delivered = 0;
        let mut check = |revision, deadline, capability| {
            store.with_current_delivery(
                &instance,
                &member,
                revision,
                deadline,
                capability,
                &mut || {
                    assert!(roster.0.try_lock().is_err());
                    delivered += 1;
                    Ok(())
                },
            )
        };
        assert!(check(prior, expiry, ReadPersonaRevision).is_err());
        let approved = store.try_publish_coordinator_grant(
            &member,
            Some(prior),
            expiry,
            &[Discover, ReadPersonaRevision],
        )?;
        assert!(check(prior, expiry, ReadPersonaRevision).is_err());
        assert!(check(approved, Timestamp::UNIX_EPOCH, ReadPersonaRevision).is_err());
        for other in [
            ReadConversation,
            SendMessage,
            ObserveActivity,
            DelegateTasks,
            Configure,
        ] {
            assert!(check(approved, expiry, other).is_err());
        }
        let mut changed = member.clone();
        changed.issued_revision += 1;
        *roster.0.lock().map_err(|_| HostError::Revoked)? = Some(changed);
        assert!(check(approved, expiry, ReadPersonaRevision).is_err());
        *roster.0.lock().map_err(|_| HostError::Revoked)? = Some(member.clone());
        check(approved, expiry, ReadPersonaRevision)?;
        store.revoke(&member.device, approved)?;
        assert!(check(approved, expiry, ReadPersonaRevision).is_err());
        assert_eq!(delivered, 1);
        Ok(())
    }

    #[test]
    fn persona_revision_never_substitutes_for_a_cycle_permission() -> TestResult {
        use AssistantCapability::{
            Configure, DelegateTasks, Discover, ObserveActivity, ReadConversation,
            ReadPersonaRevision, SendMessage,
        };

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let expiry = Timestamp::MAX;
        let mut capabilities = vec![
            Discover,
            ReadConversation,
            SendMessage,
            ObserveActivity,
            DelegateTasks,
        ];
        assert!(!permits_persona_revision(&capabilities));
        capabilities.push(ReadPersonaRevision);
        for missing in 0..4 {
            let mut partial = capabilities.clone();
            partial.remove(missing);
            assert!(store.grant(&member, None, expiry, &partial).is_err());
        }
        for extra in [ReadPersonaRevision, DelegateTasks, Configure] {
            let mut invalid = capabilities.clone();
            invalid.push(extra);
            assert!(store.grant(&member, None, expiry, &invalid).is_err());
        }
        let revision = store.grant(&member, None, expiry, &capabilities)?;
        let mut delivered = Vec::new();
        for capability in [ReadPersonaRevision, DelegateTasks] {
            store.with_current_delivery(
                &instance,
                &member,
                revision,
                expiry,
                capability,
                &mut || {
                    delivered.push(capability);
                    Ok(())
                },
            )?;
        }
        assert_eq!(delivered, [ReadPersonaRevision, DelegateTasks]);
        Ok(())
    }

    #[test]
    fn activity_delivery_requires_its_own_current_exact_device_grant() -> TestResult {
        use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let expiry = Timestamp::MAX;
        let history = store.grant(
            &member,
            None,
            expiry,
            &[Discover, ReadConversation, SendMessage],
        )?;
        let activity = store.grant(&member, Some(history), expiry, &[Discover, ObserveActivity])?;
        let mut delivered = 0;
        let mut send = || {
            delivered += 1;
            Ok(())
        };
        assert!(matches!(
            store.with_current_delivery(
                &instance,
                &member,
                history,
                expiry,
                ObserveActivity,
                &mut send,
            ),
            Err(HostError::Revoked)
        ));
        assert!(matches!(
            store.with_current_delivery(
                &instance,
                &member,
                activity,
                expiry,
                ReadConversation,
                &mut send,
            ),
            Err(HostError::Revoked)
        ));
        assert!(matches!(
            store.with_current_send(&instance, &member, activity, expiry, &mut send,),
            Err(HostError::Revoked)
        ));
        let mut other_member = member.clone();
        other_member.key_fingerprint = [9; 32];
        assert!(matches!(
            store.with_current_delivery(
                &instance,
                &other_member,
                activity,
                expiry,
                ObserveActivity,
                &mut send,
            ),
            Err(HostError::Revoked)
        ));
        store.with_current_delivery(
            &instance,
            &member,
            activity,
            expiry,
            ObserveActivity,
            &mut send,
        )?;
        store.revoke(&member.device, activity)?;
        assert!(matches!(
            store.with_current_delivery(
                &instance,
                &member,
                activity,
                expiry,
                ObserveActivity,
                &mut send,
            ),
            Err(HostError::Revoked)
        ));
        assert_eq!(delivered, 1);
        Ok(())
    }

    #[test]
    fn activity_delivery_allows_concurrent_grant_lookup_for_another_device() -> TestResult {
        use std::time::Duration;

        use AssistantCapability::ObserveActivity;

        const WAIT: Duration = Duration::from_secs(5);
        let (directory, instance, phone, roster) = fixture()?;
        let publisher = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let tablet = VerifiedUserMembership {
            device: DeviceId::try_from_str("tablet")?,
            node: NodeId::try_from_str("tablet-node")?,
            key_fingerprint: [4; 32],
            issued_revision: 11,
            ..phone.clone()
        };
        // Independent roster guards avoid serializing the reads in the fixture.
        // Both stores still open the same per-instance grant lock.
        let reader = PersonalUiaGrantStore::open(
            directory.path(),
            instance.clone(),
            Arc::new(Roster(Mutex::new(Some(tablet.clone())))),
        )?;
        let expiry = Timestamp::MAX;
        let revision = publisher.grant(&phone, None, expiry, &[ObserveActivity])?;
        let expected = reader.grant(&tablet, None, expiry, &[ObserveActivity])?;

        std::thread::scope(|scope| -> TestResult {
            let (entered, waiting) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let target = &instance;
            let delivery = scope.spawn(move || {
                publisher.with_current_delivery(
                    target,
                    &phone,
                    revision,
                    expiry,
                    ObserveActivity,
                    &mut || {
                        entered.send(()).map_err(|_| corrupt())?;
                        resume.recv_timeout(WAIT).map_err(|_| {
                            HostError::Busy("grant lookup blocked during delivery".into())
                        })
                    },
                )
            });
            waiting.recv_timeout(WAIT)?;
            let grant = reader
                .current_grant(&instance, &tablet)?
                .ok_or("lost tablet grant")?;
            let released = release.send(());
            delivery.join().map_err(|_| "delivery panicked")??;
            released?;
            assert!(grant.member == tablet);
            assert_eq!(grant.revision, expected);
            Ok(())
        })
    }

    #[test]
    fn grant_lookup_allows_delivery_but_excludes_replacement() -> TestResult {
        use AssistantCapability::ObserveActivity;

        let (directory, instance, member, roster) = fixture()?;
        let reader =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let writer = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let expiry = Timestamp::MAX;
        let revision = writer.grant(&member, None, expiry, &[ObserveActivity])?;
        let replace = || {
            writer.try_publish_coordinator_grant(
                &member,
                Some(revision),
                expiry,
                &[ObserveActivity],
            )
        };
        let mut deliveries = 0;
        let mut deliver = || {
            reader.with_current_delivery(
                &instance,
                &member,
                revision,
                expiry,
                ObserveActivity,
                &mut || {
                    deliveries += 1;
                    Ok(())
                },
            )
        };
        {
            let _lookup = reader.read_lock(GrantRead::Lookup)?;
            deliver()?;
            assert!(matches!(replace(), Err(HostError::Busy(_))));
        }
        assert!(replace()? > revision);
        assert!(matches!(deliver(), Err(HostError::Revoked)));
        assert_eq!(deliveries, 1);
        Ok(())
    }

    #[test]
    fn exact_scope_revision_and_explicit_grant_survive_restart() -> TestResult {
        use AssistantCapability::{Configure, Discover, ReadConversation, SendMessage};

        let (directory, instance, member, roster) = fixture()?;
        let store =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let expiry = Timestamp::MAX;
        assert!(store.current_grant(&instance, &member)?.is_none());
        assert!(store.grant(&member, None, expiry, &[Configure]).is_err());
        assert!(
            store
                .grant(&member, None, expiry, &[Discover, Discover])
                .is_err()
        );
        assert!(
            store
                .grant(&member, None, Timestamp::UNIX_EPOCH, &[Discover])
                .is_err()
        );
        let first = store.grant(&member, None, expiry, &[Discover, SendMessage])?;
        assert!(matches!(
            store.with_current_delivery(
                &instance,
                &member,
                first,
                expiry,
                ReadConversation,
                &mut || {
                    Err(HostError::Protocol(
                        "ungranted history reached transport".into(),
                    ))
                },
            ),
            Err(HostError::Revoked)
        ));
        assert!(store.grant(&member, None, expiry, &[Discover]).is_err());
        let mut committed = false;
        assert!(matches!(
            store.with_current_send(&instance, &member, first, expiry, &mut || {
                committed = true;
                Ok(())
            }),
            Err(HostError::Revoked)
        ));
        assert!(!committed);

        let second = store.grant(
            &member,
            Some(first),
            expiry,
            &[ReadConversation, SendMessage],
        )?;
        {
            let _lock = store.lock()?;
            assert!(matches!(
                store.with_current_delivery(
                    &instance,
                    &member,
                    second,
                    expiry,
                    ReadConversation,
                    &mut || {
                        Err(HostError::Protocol(
                            "delivery passed a busy write lock".into(),
                        ))
                    },
                ),
                Err(HostError::Revoked)
            ));
        }
        store.with_current_delivery(
            &instance,
            &member,
            second,
            expiry,
            ReadConversation,
            &mut || Ok(()),
        )?;
        let mut new_instance = instance.clone();
        new_instance.coordinator.epoch = second;
        let restarted =
            PersonalUiaGrantStore::open(directory.path(), new_instance.clone(), roster.clone())?;
        assert!(restarted.current_grant(&instance, &member)?.is_none());
        assert_eq!(
            restarted
                .current_grant(&new_instance, &member)?
                .ok_or("lost grant")?
                .revision,
            second,
        );
        let mut other = new_instance.clone();
        other.key.scope.issuer_key_fingerprint = [9; 32];
        assert!(restarted.current_grant(&other, &member)?.is_none());
        let mut rotated = member.clone();
        rotated.key_fingerprint = [4; 32];
        rotated.issued_revision += 1;
        {
            let mut current = roster.0.lock().map_err(|_| "roster unavailable")?;
            *current = Some(rotated.clone());
        }
        assert!(restarted.current_grant(&new_instance, &member)?.is_none());
        assert!(restarted.current_grant(&new_instance, &rotated)?.is_none());

        // Membership/key rotation does not grant the new device access.
        let revoked = restarted.revoke(&member.device, second)?;
        assert!(
            restarted
                .grant(&rotated, Some(second), expiry, &[Discover])
                .is_err()
        );
        let restored = restarted.grant(&rotated, Some(revoked), expiry, &[Discover])?;
        let view = restarted
            .current_grant(&new_instance, &rotated)?
            .ok_or("lost replacement")?;
        assert_eq!(view.revision, restored);
        assert_eq!(view.capabilities, vec![Discover]);
        Ok(())
    }

    #[test]
    fn offline_maintenance_is_read_only_until_grant_and_cannot_authorize_live_requests()
    -> TestResult {
        use AssistantCapability::{Discover, ReadConversation};

        let (directory, instance, member, roster) = fixture()?;
        let maintenance = PersonalUiaGrantStore::from_maintenance_directory(
            File::from(open_dir_nofollow(directory.path())?),
            instance.key.clone(),
            instance.coordinator.node.clone(),
            instance.coordinator.key_fingerprint,
            roster.clone(),
        )?;
        assert!(maintenance.administrative_state(&member.device)?.is_none());
        assert!(std::fs::read_dir(directory.path())?.next().is_none());
        let expiry = Timestamp::MAX;
        assert!(
            maintenance
                .grant(&member, None, expiry, &[Discover, ReadConversation])
                .is_err()
        );
        assert!(
            maintenance
                .grant(
                    &member,
                    None,
                    expiry,
                    &[Discover, AssistantCapability::ReadPersonaRevision]
                )
                .is_err()
        );
        let added = maintenance.grant(&member, None, expiry, &[Discover])?;
        assert!(maintenance.current_grant(&instance, &member)?.is_none());
        let mut sent = false;
        assert!(matches!(
            maintenance.with_current_send(&instance, &member, added, expiry, &mut || {
                sent = true;
                Ok(())
            }),
            Err(HostError::Revoked)
        ));
        assert!(!sent);

        let live = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        assert!(live.administrative_state(&member.device).is_err());
        let active = live
            .current_grant(&instance, &member)?
            .ok_or("missing presentation grant")?;
        assert_eq!(active.capabilities, vec![Discover]);
        assert!(
            maintenance
                .revoke(&member.device, added.checked_add(1).ok_or("revision")?)
                .is_err()
        );
        let revoked = maintenance.revoke(&member.device, added)?;
        let state = maintenance
            .administrative_state(&member.device)?
            .ok_or("missing tombstone")?;
        assert_eq!(state.revision, revoked);
        assert!(state.revoked);
        assert!(live.current_grant(&instance, &member)?.is_none());
        Ok(())
    }

    #[test]
    fn maintenance_recall_publication_holds_exact_send_grant_against_revocation() -> TestResult {
        use AssistantCapability::{Discover, ReadConversation, SendMessage};

        let (directory, instance, member, roster) = fixture()?;
        let live = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let maintenance = PersonalUiaGrantStore::from_maintenance_directory(
            File::from(open_dir_nofollow(directory.path())?),
            instance.key,
            instance.coordinator.node,
            instance.coordinator.key_fingerprint,
            roster.clone(),
        )?;
        let expiry = Timestamp::MAX;
        let revision = live.grant(
            &member,
            None,
            expiry,
            &[Discover, ReadConversation, SendMessage],
        )?;
        assert!(matches!(
            live.with_current_maintenance_recall_grant(&member, revision, expiry, || Ok(())),
            Err(HostError::Revoked),
        ));

        roster.with_current_member(&member, &mut || {
            maintenance.with_current_maintenance_recall_grant(&member, revision, expiry, || {
                assert!(matches!(live.mutation_lock(false), Err(HostError::Busy(_))));
                Ok(())
            })
        })?;

        let revoked = maintenance.revoke(&member.device, revision)?;
        assert!(matches!(
            maintenance
                .with_current_maintenance_recall_grant(&member, revision, expiry, || Ok(()),),
            Err(HostError::Revoked),
        ));
        let replaced = live.grant(
            &member,
            Some(revoked),
            expiry,
            &[Discover, ReadConversation],
        )?;
        assert!(matches!(
            maintenance
                .with_current_maintenance_recall_grant(&member, replaced, expiry, || Ok(()),),
            Err(HostError::Revoked),
        ));
        Ok(())
    }

    #[test]
    fn held_send_and_file_revocation_share_one_order() -> TestResult {
        use AssistantCapability::{ReadConversation, SendMessage};

        let (directory, instance, member, roster) = fixture()?;
        let writer =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let revoker = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let expiry = Timestamp::MAX;
        let initial = writer.grant(&member, None, expiry, &[ReadConversation, SendMessage])?;

        std::thread::scope(|scope| -> TestResult {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let writer = &writer;
            let instance = &instance;
            let member = &member;
            let writing = scope.spawn(move || {
                writer.with_current_send(instance, member, initial, expiry, &mut || {
                    entered_tx.send(()).map_err(|_| corrupt())?;
                    release_rx.recv().map_err(|_| corrupt())
                })
            });
            entered_rx.recv()?;

            // A separate store handle opens the exact lock used by revoke.
            // Test the lock while the admitted commit is still paused.
            let lock_result = open_beneath(
                revoker.directory.as_fd(),
                Path::new(LOCK),
                OpenMode::read_write(),
            )
            .map(|probe| probe.try_lock().is_err());
            let revoking = scope.spawn(move || revoker.revoke(&member.device, initial));
            release_tx.send(())?;
            assert!(lock_result?);
            writing.join().map_err(|_| "writer panicked")??;
            let revoked = revoking.join().map_err(|_| "revoker panicked")??;
            assert!(revoked > initial);
            Ok(())
        })?;

        assert!(writer.current_grant(&instance, &member)?.is_none());
        let mut committed = false;
        assert!(matches!(
            writer.with_current_send(&instance, &member, initial, expiry, &mut || {
                committed = true;
                Ok(())
            }),
            Err(HostError::Revoked)
        ));
        assert!(!committed);
        Ok(())
    }

    #[test]
    fn try_grant_never_waits_for_another_handle() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?;
        let other = PersonalUiaGrantStore::open(directory.path(), instance, roster)?;
        let expiry = Timestamp::now().checked_add(MAX_TIMED_GRANT)?;
        let held = other.mutation_lock(true)?;
        let chat = &MANAGER[..3];
        assert!(matches!(
            store.try_grant(&member, None, expiry, chat),
            Err(HostError::Busy(_))
        ));
        drop(held);
        let revision = store.try_grant(&member, None, expiry, chat)?;
        assert!(matches!(
            store.try_grant(&member, None, expiry, chat),
            Err(HostError::Busy(_))
        ));
        assert!(store.try_grant(&member, Some(revision), expiry, chat)? > revision);
        Ok(())
    }

    #[test]
    fn a_renewal_refuses_the_old_revision_and_runs_the_new_one_once() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?;
        let chat = &MANAGER[..3];
        let first_end = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(600))?;
        let first = store.grant(&member, None, first_end, chat)?;
        let next_end = Timestamp::now().checked_add(MAX_TIMED_GRANT)?;
        let next = store.try_grant(&member, Some(first), next_end, chat)?;
        assert!(store.current_grant(&instance, &member)?.is_some());

        let (mut sent, mut delivered) = (0, 0);
        // Neither an old revision nor an old end reaches the effect.
        for (revision, end) in [(first, first_end), (first, next_end), (next, first_end)] {
            assert!(matches!(
                store.with_current_send(&instance, &member, revision, end, &mut || {
                    sent += 1;
                    Ok(())
                }),
                Err(HostError::Revoked)
            ));
            assert!(matches!(
                store.with_current_delivery(
                    &instance,
                    &member,
                    revision,
                    end,
                    AssistantCapability::ReadConversation,
                    &mut || {
                        delivered += 1;
                        Ok(())
                    },
                ),
                Err(HostError::Revoked)
            ));
        }
        assert_eq!((sent, delivered), (0, 0));

        store.with_current_send(&instance, &member, next, next_end, &mut || {
            sent += 1;
            Ok(())
        })?;
        store.with_current_delivery(
            &instance,
            &member,
            next,
            next_end,
            AssistantCapability::ReadConversation,
            &mut || {
                delivered += 1;
                Ok(())
            },
        )?;
        assert_eq!((sent, delivered), (1, 1));
        Ok(())
    }

    #[test]
    fn review_scopes_name_only_the_scopes_of_included_rights() -> TestResult {
        use AssistantCapability::{Configure, ManageLifecycle};

        let (_directory, instance, _member, _roster) = fixture()?;
        let record = active_record(&instance)?;
        assert!(review_scopes(&record, &MANAGER)? == (None, None));
        let mut all = MANAGER.to_vec();
        all.extend([Configure, ManageLifecycle]);
        assert!(
            review_scopes(&record, &all)?
                == (
                    Some(record.settings_scope()?),
                    Some(record.lifecycle_scope()?)
                )
        );
        Ok(())
    }

    fn catalog_directory() -> TestResult<tempfile::TempDir> {
        Ok(tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?)
    }

    fn pinned(directory: &tempfile::TempDir) -> TestResult<File> {
        Ok(File::from(open_dir_nofollow(directory.path())?))
    }

    #[test]
    fn an_old_grant_copied_back_after_a_revocation_is_not_current() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let catalog = catalog_directory()?;
        let store =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?
                .with_floor(pinned(&catalog)?)?;
        let list = PersonalUiaGrantStore::from_maintenance_directory(
            pinned(&directory)?,
            instance.key.clone(),
            instance.coordinator.node.clone(),
            instance.coordinator.key_fingerprint,
            roster,
        )?
        .with_floor(pinned(&catalog)?)?;
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?;
        let chat = &MANAGER[..3];
        let first = store.grant(&member, None, expiry, chat)?;
        assert_eq!(first, NonZeroU64::MIN);
        assert!(store.current_grant(&instance, &member)?.is_some());
        let path = directory.path().join(store.record_name(&member.device)?);
        let old = std::fs::read(&path)?;
        store.revoke(&member.device, first)?;

        std::fs::write(&path, &old)?;
        assert!(store.current_grant(&instance, &member)?.is_none());
        let shown = list
            .administrative_state(&member.device)?
            .ok_or("missing row")?;
        assert!(shown.revoked && shown.revision == first);
        // A repeat still compares with the stored row and goes above both.
        let next = store.grant(&member, Some(first), expiry, chat)?;
        assert_eq!(next.get(), 3);
        assert!(store.current_grant(&instance, &member)?.is_some());
        // The grant directory holds nothing but its rows and the lock.
        for entry in std::fs::read_dir(directory.path())? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            assert!(name.starts_with("grant-") || name == LOCK);
        }
        // A damaged floor is not read as an absent one.
        for entry in std::fs::read_dir(catalog.path())? {
            std::fs::write(entry?.path(), b"{}")?;
        }
        assert!(store.current_grant(&instance, &member).is_err());
        assert!(store.revoke(&member.device, next).is_err());
        Ok(())
    }

    #[test]
    fn a_new_grant_starts_above_the_base_of_a_restore() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let directory_of_catalog = catalog_directory()?;
        // The lock file of a catalog exists since its first publication.
        let catalog = PersonalUiaCatalog::open(directory_of_catalog.path())?;
        catalog.compare_and_set(None, &active_record(&instance)?)?;
        catalog.raise_grant_floor(&instance.key, NonZeroU64::new(40).ok_or("zero")?)?;
        let store = PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster)?
            .with_floor(pinned(&directory_of_catalog)?)?;
        let chat = &MANAGER[..3];
        let expiry = Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?;
        let first = store.grant(&member, None, expiry, chat)?;
        assert_eq!(first.get(), 41);
        assert_eq!(store.revoke(&member.device, first)?.get(), 42);
        // The base applies to new grants. It does not end this one.
        catalog.raise_grant_floor(&instance.key, NonZeroU64::new(90).ok_or("zero")?)?;
        let next = store.grant(&member, NonZeroU64::new(42), expiry, chat)?;
        assert_eq!(next.get(), 91);
        catalog.raise_grant_floor(&instance.key, NonZeroU64::new(95).ok_or("zero")?)?;
        assert!(store.current_grant(&instance, &member)?.is_some());
        Ok(())
    }

    #[test]
    fn floors_change_neither_session_access_nor_a_store_without_them() -> TestResult {
        let (directory, instance, member, roster) = fixture()?;
        let catalog = catalog_directory()?;
        let store =
            PersonalUiaGrantStore::open(directory.path(), instance.clone(), roster.clone())?
                .with_floor(pinned(&catalog)?)?;
        let record = active_record(&instance)?;
        let access = sight()?;
        let revision = store.try_publish_control_grant(
            &member,
            None,
            UNTIL_REVOKED,
            &WATCHER,
            HostRights {
                sessions: Some(&access),
                ..HostRights::default()
            },
            &record,
        )?;
        assert_eq!(revision, NonZeroU64::MIN);
        assert!(
            store
                .session_access(&member, revision, UNTIL_REVOKED, &record)?
                .as_ref()
                == Some(&access)
        );

        let plain = PersonalUiaGrantStore::open(directory.path(), instance, roster)?;
        assert_eq!(plain.revoke(&member.device, revision)?.get(), 2);
        assert_eq!(
            plain
                .grant(
                    &member,
                    NonZeroU64::new(2),
                    Timestamp::now().checked_add(jiff::SignedDuration::from_hours(1))?,
                    &MANAGER[..3],
                )?
                .get(),
            3
        );
        Ok(())
    }
}
