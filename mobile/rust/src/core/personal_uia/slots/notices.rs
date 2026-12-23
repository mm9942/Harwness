//! Reminders, results and proposals. Each read checks the current grant first.
//! A page keeps its cursor and its revisions in Rust: the app can only ask for
//! the older page or acknowledge a notice this page has shown. The host reports
//! every refusal as a withdrawal, usually because the owner has not released
//! the notices to this device, so that answer never ends the visit.

use super::super::{
    MobileCore, MobilePersonalUiaSelection, MobilePersonalUiaSettingsStatus as Status,
    ServerProfile,
};
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaLane, PersonalUiaReader, recovery, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_NOTICES_PAGE, AssistantCapability, AssistantNoticeKind, AssistantNoticeRow,
        AssistantNoticeSource, AssistantNoticesAction, AssistantNoticesReply,
        AssistantNoticesRequest, AssistantNoticesResult, AssistantPermissionsRequest,
    },
    harw_types::ContentDigest,
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::Weak,
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// The host admits this path through the conversation right. The release of
/// the notices is separate and only a read can tell whether it exists.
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

/// What a notice is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoticeKind {
    Reminder,
    Research,
    Outreach,
    Watch,
    Briefing,
    Proposal,
    Work,
    Approval,
    Security,
}

/// What caused a notice. A reference only and never a grant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoticeSource {
    Schedule {
        id: String,
    },
    Watch {
        id: String,
    },
    Proposal {
        id: String,
    },
    Incident {
        id: String,
    },
    Work {
        work: String,
        /// None means the attempt was not reported.
        attempt: Option<u64>,
    },
    Approval {
        approval_id: String,
    },
    /// The item ID never crosses UniFFI.
    Message,
    /// Foreign text and a foreign address.
    Web {
        name: String,
        url: String,
    },
}

/// One notice. A protected one carries no content.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaNotice {
    /// Opaque selector for `acknowledge_notice`. Never display it.
    pub id: String,
    pub revision: u64,
    pub kind: MobilePersonalUiaNoticeKind,
    pub created_at: String,
    pub due_at: Option<String>,
    pub expires_at: Option<String>,
    /// None means unread on every device of the owner.
    pub acknowledged_at: Option<String>,
    /// Judged by the clock of the host.
    pub expired: bool,
    pub protected: bool,
    pub title: Option<String>,
    pub text: Option<String>,
    pub source: Option<MobilePersonalUiaNoticeSource>,
}

/// One page, newest first. Without the status `Ready` everything is empty,
/// which says nothing about the notices of the owner.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaNotices {
    pub status: Status,
    pub valid_for_millis: u64,
    pub checked_at: Option<String>,
    pub rows: Vec<MobilePersonalUiaNotice>,
    pub has_older: bool,
    /// All unread notices, not only this page. None means not counted.
    pub unread: Option<u32>,
    pub review: Option<Arc<MobilePersonalUiaNoticeReview>>,
}

impl MobilePersonalUiaNotices {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            checked_at: None,
            rows: Vec::new(),
            has_older: false,
            unread: None,
            review: None,
        }
    }
}

/// Binds the older page and each acknowledgement to one shown page. It serves
/// several calls and ends with the lease of that page.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaNoticeReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    grant: NonZeroU64,
    #[cfg(feature = "onion")]
    sharing: NonZeroU64,
    #[cfg(feature = "onion")]
    until: Instant,
    #[cfg(feature = "onion")]
    unread_only: bool,
    #[cfg(feature = "onion")]
    next: Option<String>,
    /// Each shown notice with content and its revision.
    #[cfg(feature = "onion")]
    shown: Vec<(String, u64)>,
}

/// What the host did with one acknowledgement. Only `Acknowledged` changes
/// something, and it applies to all devices of the owner.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoticeResult {
    Acknowledged {
        at: String,
        /// Already read before, possibly on another device.
        replay: bool,
    },
    Changed,
    Gone,
    Protected,
}

/// `Unconfirmed` means the host may have stored the acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaNoticeAnswer {
    pub status: Status,
    pub result: Option<MobilePersonalUiaNoticeResult>,
}

impl MobilePersonalUiaNoticeAnswer {
    fn missing(status: Status) -> Self {
        Self {
            status,
            result: None,
        }
    }
}

/// A device-local opaque observation of the newest unread notice. No text,
/// title, kind, name or notice identifier reaches an Android alert.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaNoticeAlert {
    pub status: Status,
    pub scope_digest: Option<String>,
    /// None with the status `Ready` means no unread notice.
    pub event_digest: Option<String>,
    /// Creation time of that notice. An older one is no new event.
    pub event_millis: Option<i64>,
    pub valid_for_millis: u64,
}

impl MobilePersonalUiaNoticeAlert {
    fn missing(status: Status) -> Self {
        Self {
            status,
            scope_digest: None,
            event_digest: None,
            event_millis: None,
            valid_for_millis: 0,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Read the newest page. This acknowledges nothing.
    pub async fn notices(&self, unread_only: bool) -> MobilePersonalUiaNotices {
        #[cfg(feature = "onion")]
        {
            self.read_notices(unread_only, None, None)
                .await
                .unwrap_or_else(MobilePersonalUiaNotices::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = unread_only;
            MobilePersonalUiaNotices::missing(Status::Unsupported)
        }
    }

    /// Read the page after the one of this review, with the same filter.
    pub async fn older_notices(
        &self,
        review: Arc<MobilePersonalUiaNoticeReview>,
    ) -> MobilePersonalUiaNotices {
        #[cfg(feature = "onion")]
        {
            let Some(after) = review.next.clone() else {
                return MobilePersonalUiaNotices::missing(Status::RefreshRequired);
            };
            self.read_notices(review.unread_only, Some(&review), Some(after))
                .await
                .unwrap_or_else(MobilePersonalUiaNotices::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = review;
            MobilePersonalUiaNotices::missing(Status::Unsupported)
        }
    }

    /// Mark one shown notice as read on all devices of the owner. Sent at most
    /// once. After an uncertain outcome only a new read tells the state.
    pub async fn acknowledge_notice(
        &self,
        review: Arc<MobilePersonalUiaNoticeReview>,
        id: String,
    ) -> MobilePersonalUiaNoticeAnswer {
        #[cfg(feature = "onion")]
        {
            let Some(revision) = shown_revision(&review.shown, &id) else {
                return MobilePersonalUiaNoticeAnswer::missing(Status::RefreshRequired);
            };
            let action = AssistantNoticesAction::Acknowledge { id, revision };
            match self
                .visit_notices(Call::Acknowledge, action, Some(&review))
                .await
            {
                Ok((reply, _)) => answer(reply.result),
                Err(status) => MobilePersonalUiaNoticeAnswer::missing(status),
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (review, id);
            MobilePersonalUiaNoticeAnswer::missing(Status::Unsupported)
        }
    }
}

#[uniffi::export]
impl MobileCore {
    /// An independent read for an already reviewed selection, like
    /// `read_personal_uia_alert`. It changes no read state.
    pub async fn read_personal_uia_notice_alert(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
    ) -> MobilePersonalUiaNoticeAlert {
        #[cfg(feature = "onion")]
        {
            if selection.discovery_link.is_some()
                || expected_profile != selection.profile
                || recovery::device_digest(&self.local) != selection.recovery_device
            {
                return MobilePersonalUiaNoticeAlert::missing(Status::RefreshRequired);
            }
            let Ok(reader) = self.personal_uia_reader(expected_profile, selection.expected.clone())
            else {
                return MobilePersonalUiaNoticeAlert::missing(Status::RefreshRequired);
            };
            observe_notice(&reader, &selection)
                .await
                .unwrap_or_else(MobilePersonalUiaNoticeAlert::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            MobilePersonalUiaNoticeAlert::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
#[derive(Clone, Copy)]
enum Call {
    First,
    Older,
    Acknowledge,
}

#[cfg(feature = "onion")]
impl Call {
    /// The meaning of a failure of the notices exchange. A refused first page
    /// means a missing release and a refused further page a changed one. The
    /// host can refuse the answer after it stored an acknowledgement.
    fn failed(self, status: Status) -> Status {
        match (self, status) {
            (Self::First, Status::Revoked | Status::Denied) => Status::Denied,
            (Self::Older, Status::Revoked | Status::Denied) => Status::RefreshRequired,
            (Self::Acknowledge, Status::Revoked | Status::Denied) => Status::Unconfirmed,
            (_, status) => status,
        }
    }

    /// The answer arrived, but its lease or the visit has ended.
    fn late(self) -> Status {
        match self {
            Self::First | Self::Older => Status::RefreshRequired,
            Self::Acknowledge => Status::Unconfirmed,
        }
    }
}

/// The time one answer may still be used.
#[cfg(feature = "onion")]
struct Lease {
    until: Instant,
    millis: u64,
}

#[cfg(feature = "onion")]
impl Lease {
    fn new(started: Instant, checked: Timestamp, expires: Timestamp) -> Self {
        let millis = valid_interval(checked, expires).min(LEASE_MILLIS);
        Self {
            until: started + Duration::from_millis(millis),
            millis,
        }
    }

    fn live(&self) -> bool {
        Instant::now() < self.until
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn read_notices(
        &self,
        unread_only: bool,
        review: Option<&MobilePersonalUiaNoticeReview>,
        after: Option<String>,
    ) -> Result<MobilePersonalUiaNotices, Status> {
        let call = if after.is_some() {
            Call::Older
        } else {
            Call::First
        };
        let action = AssistantNoticesAction::Page {
            after,
            limit: ASSISTANT_NOTICES_PAGE,
            unread_only,
        };
        let (reply, lease) = self.visit_notices(call, action, review).await?;
        page(reply, &lease, unread_only, Arc::downgrade(&self.reader))
    }

    /// One permissions check and at most one request. A review that no longer
    /// fits is refused before anything is sent.
    async fn visit_notices(
        &self,
        call: Call,
        action: AssistantNoticesAction,
        review: Option<&MobilePersonalUiaNoticeReview>,
    ) -> Result<(AssistantNoticesReply, Lease), Status> {
        let started = Instant::now();
        if !self.reader.current()
            || review.is_some_and(|review| {
                started >= review.until
                    || review
                        .reader
                        .upgrade()
                        .is_none_or(|reader| !Arc::ptr_eq(&reader, &self.reader))
            })
        {
            return Err(Status::RefreshRequired);
        }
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
        if !permissions
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
        {
            return Err(Status::Denied);
        }
        let mut until = Lease::new(started, permissions.checked_at, permissions.expires_at).until;
        if let Some(review) = review {
            if review.grant != permissions.grant_revision {
                return Err(Status::RefreshRequired);
            }
            until = until.min(review.until);
        }
        let writing = action.writes();
        let request = AssistantNoticesRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: permissions.grant_revision,
            sharing_revision: review.map(|review| review.sharing),
            action,
        };
        request.validate().map_err(|_| Status::Unavailable)?;
        let reply = self
            .exchange_notices(request, (writing, Some(until)))
            .await
            .map_err(|status| call.failed(status))?;
        let lease = Lease::new(started, reply.checked_at, reply.expires_at);
        if !lease.live() || !self.reader.current() {
            return Err(call.late());
        }
        Ok((reply, lease))
    }
}

#[cfg(feature = "onion")]
fn page(
    reply: AssistantNoticesReply,
    lease: &Lease,
    unread_only: bool,
    reader: Weak<PersonalUiaReader>,
) -> Result<MobilePersonalUiaNotices, Status> {
    let AssistantNoticesResult::Page { rows, next, unread } = reply.result else {
        return Err(Status::Unavailable);
    };
    let shown = rows
        .iter()
        .filter(|row| !row.protected)
        .map(|row| (row.id.clone(), row.revision))
        .collect();
    Ok(MobilePersonalUiaNotices {
        status: Status::Ready,
        valid_for_millis: lease.millis,
        checked_at: Some(reply.checked_at.to_string()),
        rows: rows
            .into_iter()
            .map(|row| project(row, reply.checked_at))
            .collect(),
        has_older: next.is_some(),
        unread,
        review: Some(Arc::new(MobilePersonalUiaNoticeReview {
            reader,
            grant: reply.grant_revision,
            sharing: reply.sharing_revision,
            until: lease.until,
            unread_only,
            next,
            shown,
        })),
    })
}

/// Reads one unread notice on the background lane, which never occupies the
/// lane of a foreground read.
#[cfg(feature = "onion")]
async fn observe_notice(
    reader: &Arc<PersonalUiaReader>,
    selection: &MobilePersonalUiaSelection,
) -> Result<MobilePersonalUiaNoticeAlert, Status> {
    let started = Instant::now();
    let permissions = reader
        .exchange_permissions(
            AssistantPermissionsRequest {
                instance: selection.expected.clone(),
                definition: selection.definition.clone(),
                config_revision: selection.config_revision,
            },
            false,
            PersonalUiaLane::Alert,
        )
        .await?;
    if !permissions
        .capabilities
        .contains(&AssistantCapability::ReadConversation)
    {
        return Err(Status::Denied);
    }
    let request = AssistantNoticesRequest {
        instance: selection.expected.clone(),
        definition: selection.definition.clone(),
        config_revision: selection.config_revision,
        grant_revision: permissions.grant_revision,
        sharing_revision: None,
        action: AssistantNoticesAction::Page {
            after: None,
            limit: ASSISTANT_NOTICES_PAGE,
            unread_only: true,
        },
    };
    request.validate().map_err(|_| Status::Unavailable)?;
    let until = Lease::new(started, permissions.checked_at, permissions.expires_at).until;
    let mut reply = reader
        .exchange_notices(request, (false, Some(until)), PersonalUiaLane::Alert)
        .await
        .map_err(|status| Call::First.failed(status))?;
    let lease = Lease::new(started, reply.checked_at, reply.expires_at);
    if let AssistantNoticesResult::Page { rows, .. } = &mut reply.result
        && rows
            .iter()
            .any(|row| row.kind != AssistantNoticeKind::Security)
    {
        let quiet =
            super::policy::quiet_kinds(reader, selection, reply.grant_revision, lease.until).await;
        rows.retain(|row| !quiet.contains(&row.kind));
    }
    if !lease.live() || !reader.current() {
        return Err(Call::First.late());
    }
    // The second read has used a part of the time.
    let left = lease.until.saturating_duration_since(Instant::now());
    alert(
        &reply,
        selection.recovery_device,
        selection.recovery_source,
        u64::try_from(left.as_millis()).map_or(lease.millis, |left| left.min(lease.millis)),
    )
}

#[cfg(feature = "onion")]
fn alert(
    reply: &AssistantNoticesReply,
    device: ContentDigest,
    source: ContentDigest,
    valid_for_millis: u64,
) -> Result<MobilePersonalUiaNoticeAlert, Status> {
    let AssistantNoticesResult::Page { rows, .. } = &reply.result else {
        return Err(Status::Unavailable);
    };
    let mut bytes = b"harw.android.personal-uia.notice-scope/v1\0".to_vec();
    serde_json::to_writer(
        &mut bytes,
        &(
            device,
            source,
            &reply.instance,
            &reply.definition,
            reply.config_revision,
            reply.grant_revision,
            reply.sharing_revision,
        ),
    )
    .map_err(|_| Status::Unavailable)?;
    let scope = ContentDigest::of(&bytes);
    let newest = rows.first();
    Ok(MobilePersonalUiaNoticeAlert {
        status: Status::Ready,
        scope_digest: Some(scope.to_string()),
        event_digest: newest.map(|row| {
            let mut bytes = b"harw.android.personal-uia.notice-event/v1\0".to_vec();
            bytes.extend_from_slice(scope.as_bytes());
            bytes.extend_from_slice(row.id.as_bytes());
            bytes.extend_from_slice(&row.revision.to_be_bytes());
            ContentDigest::of(&bytes).to_string()
        }),
        event_millis: newest.map(|row| row.created_at.as_millisecond()),
        valid_for_millis,
    })
}

#[cfg(feature = "onion")]
fn shown_revision(shown: &[(String, u64)], id: &str) -> Option<u64> {
    shown
        .iter()
        .find(|(known, _)| known == id)
        .map(|(_, revision)| *revision)
}

#[cfg(feature = "onion")]
fn answer(result: AssistantNoticesResult) -> MobilePersonalUiaNoticeAnswer {
    let (status, result) = match result {
        AssistantNoticesResult::Acknowledged {
            acknowledged_at,
            replay,
            ..
        } => (
            Status::Applied,
            MobilePersonalUiaNoticeResult::Acknowledged {
                at: acknowledged_at.to_string(),
                replay,
            },
        ),
        AssistantNoticesResult::Conflict {
            current_revision: None,
            ..
        } => (Status::Ready, MobilePersonalUiaNoticeResult::Gone),
        AssistantNoticesResult::Conflict { .. } => {
            (Status::Ready, MobilePersonalUiaNoticeResult::Changed)
        }
        AssistantNoticesResult::Protected { .. } => {
            (Status::Ready, MobilePersonalUiaNoticeResult::Protected)
        }
        AssistantNoticesResult::Page { .. } => {
            return MobilePersonalUiaNoticeAnswer::missing(Status::Unconfirmed);
        }
    };
    MobilePersonalUiaNoticeAnswer {
        status,
        result: Some(result),
    }
}

/// Protected content does not pass this point, whatever the row holds.
#[cfg(feature = "onion")]
fn project(row: AssistantNoticeRow, checked_at: Timestamp) -> MobilePersonalUiaNotice {
    let open = !row.protected;
    MobilePersonalUiaNotice {
        id: row.id,
        revision: row.revision,
        kind: row.kind.into(),
        created_at: row.created_at.to_string(),
        due_at: row.due_at.map(|time| time.to_string()),
        expires_at: row.expires_at.map(|time| time.to_string()),
        acknowledged_at: row.acknowledged_at.map(|time| time.to_string()),
        expired: row.expires_at.is_some_and(|time| time <= checked_at),
        protected: row.protected,
        title: row.title.filter(|_| open),
        text: row.text.filter(|_| open),
        source: row.source.filter(|_| open).map(Into::into),
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoticeKind> for MobilePersonalUiaNoticeKind {
    fn from(kind: AssistantNoticeKind) -> Self {
        match kind {
            AssistantNoticeKind::Reminder => Self::Reminder,
            AssistantNoticeKind::Research => Self::Research,
            AssistantNoticeKind::Outreach => Self::Outreach,
            AssistantNoticeKind::Watch => Self::Watch,
            AssistantNoticeKind::Briefing => Self::Briefing,
            AssistantNoticeKind::Proposal => Self::Proposal,
            AssistantNoticeKind::Work => Self::Work,
            AssistantNoticeKind::Approval => Self::Approval,
            AssistantNoticeKind::Security => Self::Security,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoticeSource> for MobilePersonalUiaNoticeSource {
    fn from(source: AssistantNoticeSource) -> Self {
        match source {
            AssistantNoticeSource::Schedule { id } => Self::Schedule { id },
            AssistantNoticeSource::Watch { id } => Self::Watch { id },
            AssistantNoticeSource::Proposal { id } => Self::Proposal { id },
            AssistantNoticeSource::Incident { id } => Self::Incident { id },
            AssistantNoticeSource::Work { work, attempt } => Self::Work { work, attempt },
            AssistantNoticeSource::Approval { approval_id } => Self::Approval { approval_id },
            AssistantNoticeSource::Message { .. } => Self::Message,
            AssistantNoticeSource::Web { name, url } => Self::Web { name, url },
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn row(id: &str, created: i64) -> Result<AssistantNoticeRow, jiff::Error> {
        Ok(AssistantNoticeRow {
            id: id.into(),
            revision: u64::MAX - 1,
            kind: AssistantNoticeKind::Research,
            created_at: Timestamp::from_second(created)?,
            due_at: None,
            expires_at: Some(Timestamp::from_second(100)?),
            acknowledged_at: None,
            protected: false,
            title: Some("Title".into()),
            text: Some("Text".into()),
            source: Some(AssistantNoticeSource::Schedule { id: "trip".into() }),
        })
    }

    fn reply(
        rows: Vec<AssistantNoticeRow>,
        unread: Option<u32>,
        sharing: u64,
    ) -> Result<AssistantNoticesReply, Box<dyn std::error::Error>> {
        Ok(serde_json::from_value(serde_json::json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "gateway", "issuer_key_fingerprint": vec![1;32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "first" },
                "coordinator": { "node": "gateway", "key_fingerprint": vec![1;32], "epoch": 5 }
            },
            "definition": { "id": "fixture", "revision": 3, "digest": "ab".repeat(32) },
            "config_revision": 7, "grant_revision": 4, "sharing_revision": sharing,
            "checked_at": "1970-01-01T00:01:40Z", "expires_at": "1970-01-01T00:10:00Z",
            "result": AssistantNoticesResult::Page { rows, next: None, unread }
        }))?)
    }

    #[test]
    fn a_failed_read_has_no_count_and_no_rows() {
        for status in [Status::Denied, Status::Unsupported, Status::Busy] {
            let shown = MobilePersonalUiaNotices::missing(status);
            assert_eq!(shown.status, status);
            assert_eq!(shown.valid_for_millis, 0);
            assert!(shown.unread.is_none() && shown.checked_at.is_none());
            assert!(shown.rows.is_empty() && !shown.has_older && shown.review.is_none());
        }
    }

    #[test]
    fn a_refusal_never_retires_the_visit_or_claims_an_unstored_acknowledgement() {
        for refusal in [Status::Revoked, Status::Denied] {
            assert_eq!(Call::First.failed(refusal), Status::Denied);
            assert_eq!(Call::Older.failed(refusal), Status::RefreshRequired);
            assert_eq!(Call::Acknowledge.failed(refusal), Status::Unconfirmed);
        }
        for call in [Call::First, Call::Older, Call::Acknowledge] {
            for status in [
                Status::Unsupported,
                Status::Unavailable,
                Status::Busy,
                Status::RefreshRequired,
                Status::Unconfirmed,
            ] {
                assert_eq!(call.failed(status), status);
            }
        }
        assert_eq!(Call::First.late(), Status::RefreshRequired);
        assert_eq!(Call::Older.late(), Status::RefreshRequired);
        assert_eq!(Call::Acknowledge.late(), Status::Unconfirmed);
    }

    #[test]
    fn a_protected_notice_has_no_content() -> TestResult {
        let checked = Timestamp::from_second(100)?;
        let shown = project(row("a", 50)?, checked);
        assert_eq!(shown.kind, MobilePersonalUiaNoticeKind::Research);
        assert_eq!(shown.revision, u64::MAX - 1);
        assert!(shown.expired && shown.acknowledged_at.is_none());
        assert_eq!(
            shown.source,
            Some(MobilePersonalUiaNoticeSource::Schedule { id: "trip".into() })
        );
        let mut hidden = row("a", 50)?;
        hidden.protected = true;
        let hidden = project(hidden, Timestamp::from_second(99)?);
        assert!(hidden.protected && !hidden.expired);
        assert!(hidden.title.is_none() && hidden.text.is_none() && hidden.source.is_none());
        Ok(())
    }

    #[test]
    fn a_source_keeps_an_unknown_attempt_and_drops_the_message_item() {
        for attempt in [None, Some(0), Some(u64::MAX)] {
            let source = AssistantNoticeSource::Work {
                work: "job".into(),
                attempt,
            };
            assert_eq!(
                MobilePersonalUiaNoticeSource::from(source),
                MobilePersonalUiaNoticeSource::Work {
                    work: "job".into(),
                    attempt,
                }
            );
        }
        let message = AssistantNoticeSource::Message {
            item: harw_types::ItemId::new(),
        };
        assert_eq!(
            MobilePersonalUiaNoticeSource::from(message),
            MobilePersonalUiaNoticeSource::Message
        );
    }

    #[test]
    fn an_acknowledgement_reports_exactly_what_the_host_did() -> TestResult {
        let at = Timestamp::from_second(50)?;
        let done = answer(AssistantNoticesResult::Acknowledged {
            id: "a".into(),
            revision: 1,
            acknowledged_at: at,
            replay: true,
        });
        assert_eq!(done.status, Status::Applied);
        assert_eq!(
            done.result,
            Some(MobilePersonalUiaNoticeResult::Acknowledged {
                at: at.to_string(),
                replay: true,
            })
        );
        for (current_revision, expected) in [
            (None, MobilePersonalUiaNoticeResult::Gone),
            (Some(2), MobilePersonalUiaNoticeResult::Changed),
        ] {
            let conflict = answer(AssistantNoticesResult::Conflict {
                id: "a".into(),
                current_revision,
            });
            assert_eq!(conflict.status, Status::Ready);
            assert_eq!(conflict.result, Some(expected));
        }
        let shown = [("a".to_owned(), 3)];
        assert_eq!(shown_revision(&shown, "a"), Some(3));
        assert_eq!(shown_revision(&shown, "b"), None);
        Ok(())
    }

    #[test]
    fn an_alert_names_the_newest_notice_without_its_content() -> TestResult {
        let (device, source) = (ContentDigest::of(b"device"), ContentDigest::of(b"source"));
        let observe = |rows, sharing| -> Result<_, Box<dyn std::error::Error>> {
            alert(&reply(rows, None, sharing)?, device, source, 1_000)
                .map_err(|_| "readable alert".into())
        };
        let empty = observe(Vec::new(), 8)?;
        assert_eq!(empty.status, Status::Ready);
        assert!(empty.scope_digest.is_some());
        assert!(empty.event_digest.is_none() && empty.event_millis.is_none());

        let first = observe(vec![row("private-id", 50)?], 8)?;
        assert_eq!(first.scope_digest, empty.scope_digest);
        assert_eq!(first.event_millis, Some(50_000));
        let shown = format!("{first:?}");
        for private in ["private-id", "Title", "Text", "trip"] {
            assert!(!shown.contains(private), "{private}");
        }
        assert_eq!(first, observe(vec![row("private-id", 50)?], 8)?);
        let mut changed = row("private-id", 50)?;
        changed.revision = 1;
        assert_ne!(first.event_digest, observe(vec![changed], 8)?.event_digest);
        let released = observe(vec![row("private-id", 50)?], 9)?;
        assert_ne!(first.scope_digest, released.scope_digest);
        assert_ne!(first.event_digest, released.event_digest);
        Ok(())
    }

    #[test]
    fn a_page_keeps_an_unknown_count_and_binds_only_notices_with_content() -> TestResult {
        let lease = Lease {
            until: Instant::now(),
            millis: 1_000,
        };
        for unread in [None, Some(0), Some(3)] {
            let mut hidden = row("b", 40)?;
            hidden.protected = true;
            hidden.title = None;
            hidden.text = None;
            hidden.source = None;
            let shown = page(
                reply(vec![row("a", 50)?, hidden], unread, 8)?,
                &lease,
                true,
                Weak::new(),
            )
            .map_err(|_| "readable page")?;
            assert_eq!(shown.unread, unread);
            assert!(shown.rows.len() == 2 && !shown.has_older);
            let review = shown.review.ok_or("review")?;
            assert_eq!(review.sharing.get(), 8);
            assert_eq!(review.shown, [("a".to_owned(), u64::MAX - 1)]);
        }
        Ok(())
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn notices_are_unsupported_without_the_onion_lane() {
    let visit = MobilePersonalUiaVisit {};
    assert!(!available(&visit));
    assert_eq!(visit.notices(true).await.status, Status::Unsupported);
    let review = Arc::new(MobilePersonalUiaNoticeReview {});
    assert_eq!(
        visit.older_notices(Arc::clone(&review)).await.status,
        Status::Unsupported
    );
    assert_eq!(
        visit.acknowledge_notice(review, "a".into()).await.status,
        Status::Unsupported
    );
}
