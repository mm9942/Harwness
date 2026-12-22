//! Devices with access to the assistant and their exact rights. The app can
//! end the access of another device but never gives a right here: granting
//! belongs to docs/planning/pr180-persistent-uia/26-owner-approvals.md. The
//! app names a device only by its position on one reviewed page and never
//! supplies a revision.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_DEVICES_PAGE, AssistantCapability, AssistantDeviceRight, AssistantDeviceRow,
        AssistantDeviceState, AssistantDevicesAction, AssistantDevicesReply,
        AssistantDevicesRequest, AssistantDevicesResult, AssistantPermissionsRequest,
    },
    harw_types::DeviceId,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Only the conversation right counts here. The presentation is read to
/// observe and never reports the right to send, so each read checks that one.
/// An older host is noticed only on the first read.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

/// One exact right of a device. Display only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaDeviceRight {
    Discover,
    ReadConversation,
    SendMessage,
    Configure,
    ObserveActivity,
    DelegateTasks,
    ReadPersonaRevision,
    ManageLifecycle,
    CancelTasks,
    SteerTasks,
    AnswerApprovals,
    ManageDevices,
}

/// The access of one device as the host reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaDeviceState {
    /// Enrolled, but without a grant for this assistant.
    Missing,
    Active,
    Expired,
    Revoked,
    /// The access names an earlier key or membership of the device.
    Stale,
    /// Valid until revoked, but at rest because it is not an owner device now.
    Dormant,
}

/// One entry of the list.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaDevice {
    pub device: String,
    pub node: String,
    /// Chosen freely. It never identifies the device on its own.
    pub label: Option<String>,
    /// The beginning of the key fingerprint, for comparison by a person.
    pub fingerprint: String,
    pub state: MobilePersonalUiaDeviceState,
    pub rights: Vec<MobilePersonalUiaDeviceRight>,
    /// None means no grant or an unknown revision, never zero.
    pub grant_revision: Option<u64>,
    pub expires_at: Option<String>,
    /// The access has no end of its own.
    pub until_revoked: bool,
    /// None means unknown.
    pub changed_at: Option<String>,
    /// The device that asks. It never offers its own revocation.
    pub current: bool,
    pub can_revoke: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaDevicesResult {
    Page {
        rows: Vec<MobilePersonalUiaDevice>,
        /// False if this device may only view the list.
        can_manage: bool,
        /// Opaque selector of the next page. Never display it.
        next: Option<String>,
    },
    Revoked {
        device: String,
        revision: u64,
    },
    /// The entry or the list changed in the meantime. This request changed
    /// nothing.
    Changed,
    Protected,
}

/// Single-use permission to revoke one device of one page.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaDevicesReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<ReviewedPage>>,
}

/// One answer. Without the status `Ready` the result is empty, which says
/// nothing about the access of any device.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaDevices {
    pub status: Status,
    /// Zero for everything except a page.
    pub valid_for_millis: u64,
    pub result: Option<MobilePersonalUiaDevicesResult>,
    /// Absent if no device of the page can be revoked.
    pub review: Option<Arc<MobilePersonalUiaDevicesReview>>,
}

impl MobilePersonalUiaDevices {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }

    /// An answer after which only a new read can follow.
    #[cfg(feature = "onion")]
    fn answered(result: MobilePersonalUiaDevicesResult) -> Self {
        Self {
            result: Some(result),
            ..Self::missing(Status::Ready)
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Read the first page, or the page after the given selector.
    pub async fn devices_page(&self, after: Option<String>) -> MobilePersonalUiaDevices {
        #[cfg(feature = "onion")]
        {
            self.read_devices(after)
                .await
                .unwrap_or_else(MobilePersonalUiaDevices::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = after;
            MobilePersonalUiaDevices::missing(Status::Unsupported)
        }
    }

    /// End the access of the device at this position of the reviewed page.
    /// The review is consumed even if this fails. `RefreshRequired` means that
    /// nothing was sent. After `Unconfirmed` the access may have ended, so
    /// read the list again and never repeat the request.
    pub async fn revoke_device(
        &self,
        review: Arc<MobilePersonalUiaDevicesReview>,
        index: u32,
    ) -> MobilePersonalUiaDevices {
        #[cfg(feature = "onion")]
        {
            self.revoke_reviewed_device(&review, index)
                .await
                .unwrap_or_else(MobilePersonalUiaDevices::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (review, index);
            MobilePersonalUiaDevices::missing(Status::Unsupported)
        }
    }
}

/// The exact device and the grant revision the owner has seen.
#[cfg(feature = "onion")]
type Target = (DeviceId, NonZeroU64);

#[cfg(feature = "onion")]
struct ReviewedPage {
    grant: NonZeroU64,
    until: Instant,
    /// One entry per displayed row in the same order. None cannot be revoked.
    targets: Vec<Option<Target>>,
}

/// The host never revokes the asking device, so its own row offers nothing.
#[cfg(feature = "onion")]
fn target(row: &AssistantDeviceRow) -> Option<Target> {
    row.grant_revision
        .filter(|revision| row.can_revoke && !row.current && revision.get() < u64::MAX)
        .map(|revision| (row.device.clone(), revision))
}

/// The host answers `Revoked` for every refusal on this path, also for a
/// selector that no longer names a device. The permission read just before
/// already ended the view of a withdrawn grant, so here it never does.
#[cfg(feature = "onion")]
fn refused_page(status: Status, continues: bool) -> Result<MobilePersonalUiaDevicesResult, Status> {
    match status {
        Status::Revoked if continues => Ok(MobilePersonalUiaDevicesResult::Changed),
        Status::Revoked => Err(Status::Unavailable),
        _ => Err(status),
    }
}

/// The host can still answer `Revoked` after it stored the revocation.
#[cfg(feature = "onion")]
fn lost_revocation(status: Status) -> Status {
    match status {
        Status::Revoked => Status::Unconfirmed,
        _ => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn read_devices(
        &self,
        after: Option<String>,
    ) -> Result<MobilePersonalUiaDevices, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let permissions = self
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
            )
            .await?;
        let required = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        if !required
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        let continues = after.is_some();
        let request = AssistantDevicesRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: permissions.grant_revision,
            action: AssistantDevicesAction::Page {
                after,
                limit: ASSISTANT_DEVICES_PAGE,
            },
        };
        request.validate().map_err(|_| Status::Unavailable)?;
        let operation = (false, Some(started + Duration::from_millis(budget)));
        let AssistantDevicesReply {
            grant_revision,
            checked_at,
            expires_at,
            can_manage,
            result,
            ..
        } = match self.exchange_devices(request, operation).await {
            Ok(reply) => reply,
            Err(status) => {
                return refused_page(status, continues).map(MobilePersonalUiaDevices::answered);
            }
        };
        let valid = valid_interval(checked_at, expires_at).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid);
        if Instant::now() >= until || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let AssistantDevicesResult::Page { rows, next } = result else {
            return Err(Status::Unavailable);
        };
        let targets: Vec<_> = rows.iter().map(target).collect();
        let review = targets.iter().any(Option::is_some).then(|| {
            Arc::new(MobilePersonalUiaDevicesReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(ReviewedPage {
                    grant: grant_revision,
                    until,
                    targets,
                })),
            })
        });
        Ok(MobilePersonalUiaDevices {
            status: Status::Ready,
            valid_for_millis: valid,
            result: Some(MobilePersonalUiaDevicesResult::Page {
                rows: rows.into_iter().map(Into::into).collect(),
                can_manage,
                next,
            }),
            review,
        })
    }

    /// `RefreshRequired` is possible only before the request is sent.
    async fn revoke_reviewed_device(
        &self,
        review: &MobilePersonalUiaDevicesReview,
        index: u32,
    ) -> Result<MobilePersonalUiaDevices, Status> {
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        // Single use. Taken before any suspension.
        let page = review
            .page
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|page| Instant::now() < page.until)
            .ok_or(Status::RefreshRequired)?;
        let (device, expected) = usize::try_from(index)
            .ok()
            .and_then(|index| page.targets.get(index))
            .cloned()
            .flatten()
            .ok_or(Status::RefreshRequired)?;
        let request = AssistantDevicesRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: page.grant,
            action: AssistantDevicesAction::Revoke { device, expected },
        };
        request.validate().map_err(|_| Status::Denied)?;
        let reply = self
            .exchange_devices(request, (true, Some(page.until)))
            .await
            .map_err(lost_revocation)?;
        // A verified answer stays valid even if the page expired meanwhile.
        let result = match reply.result {
            AssistantDevicesResult::Revoked { device, revision } => {
                MobilePersonalUiaDevicesResult::Revoked {
                    device: device.to_string(),
                    revision: revision.get(),
                }
            }
            AssistantDevicesResult::Conflict => MobilePersonalUiaDevicesResult::Changed,
            AssistantDevicesResult::Protected => MobilePersonalUiaDevicesResult::Protected,
            AssistantDevicesResult::Page { .. } => return Err(Status::Unconfirmed),
        };
        Ok(MobilePersonalUiaDevices::answered(result))
    }
}

#[cfg(feature = "onion")]
macro_rules! projection {
    ($from:ident, $to:ident, $($variant:ident),+) => {
        impl From<$from> for $to {
            fn from(item: $from) -> Self {
                match item { $($from::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
projection!(
    AssistantDeviceRight,
    MobilePersonalUiaDeviceRight,
    Discover,
    ReadConversation,
    SendMessage,
    Configure,
    ObserveActivity,
    DelegateTasks,
    ReadPersonaRevision,
    ManageLifecycle,
    CancelTasks,
    SteerTasks,
    AnswerApprovals,
    ManageDevices
);
#[cfg(feature = "onion")]
projection!(
    AssistantDeviceState,
    MobilePersonalUiaDeviceState,
    Missing,
    Active,
    Expired,
    Revoked,
    Stale,
    Dormant
);

#[cfg(feature = "onion")]
impl From<AssistantDeviceRow> for MobilePersonalUiaDevice {
    fn from(item: AssistantDeviceRow) -> Self {
        let can_revoke = target(&item).is_some();
        let lasting = matches!(
            item.state,
            AssistantDeviceState::Active | AssistantDeviceState::Dormant
        );
        Self {
            device: item.device.to_string(),
            node: item.node.to_string(),
            label: item.label,
            fingerprint: item.fingerprint,
            state: item.state.into(),
            rights: item.rights.into_iter().map(Into::into).collect(),
            grant_revision: item.grant_revision.map(NonZeroU64::get),
            until_revoked: lasting && item.expires_at.is_none(),
            expires_at: item.expires_at.map(|time| time.to_string()),
            changed_at: item.changed_at.map(|time| time.to_string()),
            current: item.current,
            can_revoke,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A revocable device without an end. `changes` replaces single fields.
    fn row(changes: Value) -> serde_json::Result<AssistantDeviceRow> {
        let mut row = json!({
            "device": "tablet", "node": "host", "label": "Tablet",
            "fingerprint": "ab12cd34", "state": "active",
            "rights": ["discover", "manage_devices"], "grant_revision": 4,
            "changed_at": "2026-12-22T10:00:00Z", "current": false, "can_revoke": true,
        });
        if let (Some(row), Value::Object(changes)) = (row.as_object_mut(), changes) {
            row.extend(changes);
        }
        serde_json::from_value(row)
    }

    #[test]
    fn unknown_values_stay_unknown_and_only_a_lasting_grant_has_no_end() -> TestResult {
        let missing = MobilePersonalUiaDevice::from(row(json!({
            "label": null, "state": "missing", "rights": [], "grant_revision": null,
            "changed_at": null, "can_revoke": false,
        }))?);
        assert_eq!(missing.state, MobilePersonalUiaDeviceState::Missing);
        assert!(missing.label.is_none() && missing.grant_revision.is_none());
        assert!(missing.expires_at.is_none() && missing.changed_at.is_none());
        assert!(!missing.until_revoked && !missing.can_revoke && missing.rights.is_empty());

        let active = MobilePersonalUiaDevice::from(row(json!({}))?);
        assert!(active.until_revoked && active.can_revoke);
        assert_eq!(active.grant_revision, Some(4));
        assert_eq!(active.changed_at.as_deref(), Some("2026-12-22T10:00:00Z"));
        assert_eq!(
            active.rights,
            [
                MobilePersonalUiaDeviceRight::Discover,
                MobilePersonalUiaDeviceRight::ManageDevices
            ]
        );

        let dormant =
            MobilePersonalUiaDevice::from(row(json!({"state": "dormant", "rights": []}))?);
        assert_eq!(dormant.state, MobilePersonalUiaDeviceState::Dormant);
        assert!(dormant.until_revoked && dormant.rights.is_empty());

        let timed =
            MobilePersonalUiaDevice::from(row(json!({"expires_at": "2026-12-24T10:00:00Z"}))?);
        assert!(!timed.until_revoked);
        assert_eq!(timed.expires_at.as_deref(), Some("2026-12-24T10:00:00Z"));

        let last = MobilePersonalUiaDevice::from(row(json!({"grant_revision": u64::MAX}))?);
        assert_eq!(last.grant_revision, Some(u64::MAX));
        assert!(!last.can_revoke);
        Ok(())
    }

    #[test]
    fn only_another_device_with_an_exact_revision_can_be_revoked() -> TestResult {
        let exact = NonZeroU64::new(4).ok_or("revision")?;
        let (device, revision) = target(&row(json!({}))?).ok_or("target")?;
        assert_eq!(device.as_str(), "tablet");
        assert_eq!(revision, exact);
        for refused in [
            json!({"current": true}),
            json!({"can_revoke": false}),
            json!({"grant_revision": null}),
            json!({"grant_revision": u64::MAX}),
        ] {
            let refused = row(refused)?;
            assert!(target(&refused).is_none());
            assert!(!MobilePersonalUiaDevice::from(refused).can_revoke);
        }
        Ok(())
    }

    #[test]
    fn a_refused_page_never_reads_as_a_withdrawn_grant() {
        assert_eq!(
            refused_page(Status::Revoked, true),
            Ok(MobilePersonalUiaDevicesResult::Changed)
        );
        assert_eq!(
            refused_page(Status::Revoked, false),
            Err(Status::Unavailable)
        );
        for status in [
            Status::Unsupported,
            Status::Denied,
            Status::Busy,
            Status::Unavailable,
            Status::RefreshRequired,
        ] {
            assert_eq!(refused_page(status, true), Err(status));
            assert_eq!(refused_page(status, false), Err(status));
        }
    }

    #[test]
    fn a_refusal_after_a_revocation_leaves_the_outcome_open() {
        assert_eq!(lost_revocation(Status::Revoked), Status::Unconfirmed);
        for status in [
            Status::Unsupported,
            Status::Denied,
            Status::Busy,
            Status::Unavailable,
            Status::RefreshRequired,
            Status::Unconfirmed,
        ] {
            assert_eq!(lost_revocation(status), status);
        }
    }

    #[test]
    fn a_failure_shows_no_devices_and_permits_no_revocation() {
        for status in [Status::Denied, Status::Unsupported, Status::Unconfirmed] {
            let shown = MobilePersonalUiaDevices::missing(status);
            assert_eq!(shown.status, status);
            assert_eq!(shown.valid_for_millis, 0);
            assert!(shown.result.is_none() && shown.review.is_none());
        }
    }
}
