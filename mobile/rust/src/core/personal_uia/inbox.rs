//! Unread state is fetched independently from history. A mark requires
//! both the most recent page published to this visit and a fresh review
//! of the effective device grant. The item ID never crosses UniFFI.

use super::{
    MobileCore, MobilePersonalUiaSelection, MobilePersonalUiaSettingsStatus as Status,
    MobilePersonalUiaVisit, ServerProfile,
};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::{PersonalUiaLane, PersonalUiaReader, recovery},
    harw_protocol::uia::{AssistantInboxReply, AssistantInboxRequest},
    harw_types::{ContentDigest, ItemId},
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
    },
};

/// A device-local opaque observation. No avatar, display name, message
/// content or internal transcript identifier reaches an Android alert.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaAlert {
    pub status: Status,
    pub scope_digest: Option<String>,
    pub event_digest: Option<String>,
    pub valid_for_millis: u64,
}

impl MobilePersonalUiaAlert {
    fn missing(status: Status) -> Self {
        Self {
            status,
            scope_digest: None,
            event_digest: None,
            valid_for_millis: 0,
        }
    }

    #[cfg(feature = "onion")]
    fn project(reply: &AssistantInboxReply, device: ContentDigest, source: ContentDigest) -> Self {
        let mut bytes = b"harw.android.personal-uia.alert-scope/v1\0".to_vec();
        if serde_json::to_writer(
            &mut bytes,
            &(
                device,
                source,
                &reply.instance,
                &reply.definition,
                reply.config_revision,
                reply.grant_revision,
            ),
        )
        .is_err()
        {
            return Self::missing(Status::Unavailable);
        }
        let scope = ContentDigest::of(&bytes);
        let event_digest = reply.latest_unread.as_ref().map(|message| {
            let mut bytes = b"harw.android.personal-uia.alert-event/v1\0".to_vec();
            bytes.extend_from_slice(scope.as_bytes());
            bytes.extend_from_slice(message.as_str().as_bytes());
            ContentDigest::of(&bytes).to_string()
        });
        Self {
            status: Status::Ready,
            scope_digest: Some(scope.to_string()),
            event_digest,
            valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at),
        }
    }
}

#[uniffi::export]
impl MobileCore {
    /// An independent read for an already reviewed selection. No discovery,
    /// epoch migration, read acknowledgement, chat or activity effect.
    pub async fn read_personal_uia_alert(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
    ) -> MobilePersonalUiaAlert {
        #[cfg(feature = "onion")]
        {
            if selection.discovery_link.is_some()
                || expected_profile != selection.profile
                || recovery::device_digest(&self.local) != selection.recovery_device
            {
                return MobilePersonalUiaAlert::missing(Status::RefreshRequired);
            }
            let Ok(reader) = self.personal_uia_reader(expected_profile, selection.expected.clone())
            else {
                return MobilePersonalUiaAlert::missing(Status::RefreshRequired);
            };
            let request = AssistantInboxRequest {
                instance: selection.expected.clone(),
                definition: selection.definition.clone(),
                config_revision: selection.config_revision,
                grant_revision: None,
                through: None,
            };
            match reader
                .exchange_inbox(request, false, PersonalUiaLane::Alert)
                .await
            {
                Err(status) => MobilePersonalUiaAlert::missing(status),
                Ok(reply) => MobilePersonalUiaAlert::project(
                    &reply,
                    selection.recovery_device,
                    selection.recovery_source,
                ),
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            MobilePersonalUiaAlert::missing(Status::Unsupported)
        }
    }
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaInbox {
    pub alert: MobilePersonalUiaAlert,
    pub status: Status,
    pub unread_count: Option<u32>,
    pub initials: Option<String>,
    pub avatar_png: Option<Vec<u8>>,
    pub review: Option<Arc<MobilePersonalUiaInboxReview>>,
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaInboxReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Weak<ItemId>,
    #[cfg(feature = "onion")]
    grant: Mutex<Option<NonZeroU64>>,
}

impl MobilePersonalUiaInbox {
    fn missing(status: Status) -> Self {
        Self {
            status,
            alert: MobilePersonalUiaAlert::missing(status),
            unread_count: None,
            initials: None,
            avatar_png: None,
            review: None,
        }
    }

    #[cfg(feature = "onion")]
    fn ready(
        visit: &MobilePersonalUiaVisit,
        status: Status,
        reply: AssistantInboxReply,
        review: Option<Arc<MobilePersonalUiaInboxReview>>,
    ) -> Self {
        Self {
            status,
            alert: MobilePersonalUiaAlert::project(
                &reply,
                recovery::device_digest(&visit.reader.local),
                visit.recovery_scope.binding_digest(),
            ),
            unread_count: Some(reply.unread_count),
            initials: Some(reply.initials),
            avatar_png: reply.avatar_png,
            review,
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    pub(super) fn invalidate_inbox_page(&self) {
        if let Ok(mut current) = self.inbox_page.lock() {
            *current = None;
        }
    }

    pub(super) fn inbox_request(&self) -> AssistantInboxRequest {
        AssistantInboxRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: None,
            through: None,
        }
    }

    fn inbox_page_snapshot(&self) -> Weak<ItemId> {
        self.inbox_page
            .lock()
            .ok()
            .and_then(|current| current.as_ref().map(Arc::downgrade))
            .unwrap_or_default()
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Recheck the exact grant and current unread item on both sides of
    /// the history read. Never fall back to another item or a writable page.
    pub async fn alert_history(
        &self,
        event_digest: String,
    ) -> Result<super::MobilePersonalUiaHistoryPage, super::MobileError> {
        #[cfg(feature = "onion")]
        {
            if event_digest.len() != 64 || !event_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(super::unavailable());
            }
            let check = || async {
                let reply = self
                    .exchange_inbox(self.inbox_request(), false)
                    .await
                    .map_err(|_| super::unavailable())?;
                let alert = MobilePersonalUiaAlert::project(
                    &reply,
                    recovery::device_digest(&self.reader.local),
                    self.recovery_scope.binding_digest(),
                );
                if alert.event_digest.as_ref() != Some(&event_digest) {
                    return Err(super::unavailable());
                }
                reply.latest_unread.ok_or_else(super::unavailable)
            };
            let target = check().await?;
            let result = self
                .read_page_targeted(false, false, Some(target.clone()))
                .await?;
            if check().await? != target || !self.reader.current() {
                return Err(super::unavailable());
            }
            Ok(result.history)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = event_digest;
            Err(super::unavailable())
        }
    }

    pub async fn inbox(&self) -> MobilePersonalUiaInbox {
        #[cfg(feature = "onion")]
        {
            let page = self.inbox_page_snapshot();
            match self.exchange_inbox(self.inbox_request(), false).await {
                Err(status) => MobilePersonalUiaInbox::missing(status),
                Ok(reply) => {
                    let review = (reply.unread_count > 0
                        && page.strong_count() > 0
                        && page.ptr_eq(&self.inbox_page_snapshot()))
                    .then(|| {
                        Arc::new(MobilePersonalUiaInboxReview {
                            reader: Arc::downgrade(&self.reader),
                            page,
                            grant: Mutex::new(Some(reply.grant_revision)),
                        })
                    });
                    MobilePersonalUiaInbox::ready(self, Status::Ready, reply, review)
                }
            }
        }
        #[cfg(not(feature = "onion"))]
        MobilePersonalUiaInbox::missing(Status::Unsupported)
    }

    pub async fn mark_inbox_read(
        &self,
        review: Arc<MobilePersonalUiaInboxReview>,
    ) -> MobilePersonalUiaInbox {
        #[cfg(feature = "onion")]
        {
            let stale = || MobilePersonalUiaInbox::missing(Status::RefreshRequired);
            if !self.reader.current()
                || !review.reader.ptr_eq(&Arc::downgrade(&self.reader))
                || !review.page.ptr_eq(&self.inbox_page_snapshot())
            {
                return stale();
            }
            let Some(page) = review.page.upgrade() else {
                return stale();
            };
            let Some(revision) = review.grant.lock().ok().and_then(|mut slot| slot.take()) else {
                return stale();
            };
            let mut request = self.inbox_request();
            request.grant_revision = Some(revision);
            request.through = Some((*page).clone());
            match self.exchange_inbox(request, true).await {
                Err(status) => MobilePersonalUiaInbox::missing(status),
                Ok(reply) => MobilePersonalUiaInbox::ready(self, Status::Applied, reply, None),
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = review;
            MobilePersonalUiaInbox::missing(Status::Unsupported)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unavailable_inbox_is_distinct_from_zero_unread() {
        for status in [
            Status::Unsupported,
            Status::Denied,
            Status::Unconfirmed,
            Status::Unavailable,
        ] {
            let inbox = MobilePersonalUiaInbox::missing(status);
            assert!(inbox.unread_count.is_none());
            assert!(inbox.alert.scope_digest.is_none() && inbox.alert.event_digest.is_none());
            assert!(
                inbox.initials.is_none() && inbox.avatar_png.is_none() && inbox.review.is_none()
            );
        }
    }

    #[cfg(feature = "onion")]
    #[test]
    fn reloading_the_same_item_does_not_restore_a_review() {
        let item = Arc::new(ItemId::new());
        let prior = Arc::downgrade(&item);
        let another_page = Arc::new((*item).clone());
        assert!(!prior.ptr_eq(&Arc::downgrade(&another_page)));
        drop(item);
        assert!(prior.upgrade().is_none());
    }
}
