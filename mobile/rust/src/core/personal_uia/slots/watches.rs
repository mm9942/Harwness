//! Sources the assistant keeps an eye on. A watch reads only state, title and
//! times the owner may already see. It sends nothing to its source and cannot
//! approve anything. The app names a watch by its position on one page and
//! never supplies a stored id, a revision, an end time or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_WATCHES_PAGE, AssistantCapability, AssistantPermissionsRequest,
        AssistantWatchChange, AssistantWatchEvent, AssistantWatchField, AssistantWatchFreshness,
        AssistantWatchGap, AssistantWatchGapReason, AssistantWatchPredicate, AssistantWatchRow,
        AssistantWatchSource, AssistantWatchStatus, AssistantWatchesAction, AssistantWatchesReply,
        AssistantWatchesRequest, AssistantWatchesResult,
    },
    harw_types::{NodeId, SessionId, WorkId},
    jiff::{SignedDuration, Timestamp},
    std::{
        num::{NonZeroU16, NonZeroU64},
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;
#[cfg(feature = "onion")]
const DAY_SECONDS: u32 = 86_400;
/// Latest end the host accepts for a new watch.
#[cfg(feature = "onion")]
const MAX_DAYS: u32 = 366;

/// An older host or a missing share is noticed only on the first read.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        [
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ]
        .iter()
        .all(|right| visit.verified_presentation.capabilities.contains(right))
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

/// What is watched. Without a node this is the coordinator.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchSource {
    Session {
        node: Option<String>,
        session: String,
    },
    Project {
        node: Option<String>,
        project: String,
    },
    Job {
        node: Option<String>,
        job: String,
    },
    Goal {
        node: Option<String>,
        goal: String,
    },
    /// An entry of the work list. The handle is opaque and never displayed.
    Work {
        work: String,
    },
    /// The assistant's own pending approvals.
    Approvals,
    Node {
        node: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchEvent {
    /// Waiting for an input or an approval.
    Waiting,
    Completed,
    Failed,
    Blocked,
    Stale,
    Unreachable,
    /// Only for a node.
    Available,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchField {
    State,
    Title,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchPredicate {
    Events {
        on: Vec<MobileWatchEvent>,
    },
    /// Reports only a change of the named fields. Not for a node or approvals.
    Change {
        fields: Vec<MobileWatchField>,
        poll_seconds: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchFreshness {
    /// The source was never read successfully.
    Unverified,
    Fresh,
    Stale,
    Unreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchGapReason {
    CursorLost,
    CursorReset,
    SourceUnavailable,
}

/// Events since this time may be missing.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileWatchGap {
    pub reason: MobileWatchGapReason,
    pub since: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchStatus {
    Active,
    Expired,
    Finished,
    /// The owner may no longer see the source, so the watch stopped.
    AccessLost,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileWatchRow {
    pub source: MobileWatchSource,
    pub predicate: MobileWatchPredicate,
    /// Foreign text. Absent after the access was lost.
    pub label: Option<String>,
    pub status: MobileWatchStatus,
    pub freshness: MobileWatchFreshness,
    /// None means the source was never verified.
    pub last_verified_at: Option<String>,
    /// A gap never reads as "nothing happened".
    pub gap: Option<MobileWatchGap>,
    pub events: u32,
    pub last_event_at: Option<String>,
    pub expires_at: Option<String>,
    pub max_events: Option<u16>,
}

/// The exact change under review.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchChange {
    Create {
        source: MobileWatchSource,
        predicate: MobileWatchPredicate,
        expires_at: String,
        max_events: Option<u16>,
    },
    Remove {
        row: MobileWatchRow,
    },
}

/// Every position refers to the page of the passed review.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchesCommand {
    Load,
    Next,
    /// Previews a new watch. Its end counts from the time of the host.
    Create {
        source: MobileWatchSource,
        predicate: MobileWatchPredicate,
        expires_in_seconds: u32,
        max_events: Option<u16>,
    },
    /// Previews the end of a watch.
    Remove {
        index: u32,
    },
    /// Sends exactly the previewed change once.
    Confirm,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchesResult {
    Watches {
        rows: Vec<MobileWatchRow>,
        more: bool,
        /// None means the total is unknown.
        total: Option<u32>,
        /// False if this device may only read the watches.
        writable: bool,
    },
    Review {
        change: MobileWatchChange,
        /// Title of the source as the owner may see it now.
        label: Option<String>,
    },
    Created {
        row: MobileWatchRow,
    },
    Removed,
    LimitReached,
    /// The watch changed in the meantime. Nothing was changed.
    Conflict,
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileWatchesReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileWatchesPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileWatchesResult>,
    /// Absent if nothing can follow, for example after a final result.
    pub review: Option<Arc<MobileWatchesReview>>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Only `Load` starts without a review. Any other command consumes the
    /// review of the page before, even if it fails.
    pub async fn watches(
        &self,
        command: MobileWatchesCommand,
        reviewed: Option<Arc<MobileWatchesReview>>,
    ) -> MobileWatchesPage {
        #[cfg(feature = "onion")]
        let status = match self.review_watches(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileWatchesPage {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    until: Instant,
    state: Bound,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
enum Bound {
    Listed {
        rows: Vec<AssistantWatchRow>,
        next: Option<String>,
        writable: bool,
        checked_at: Timestamp,
    },
    Reviewed {
        change: AssistantWatchChange,
        review: String,
        review_until: Timestamp,
    },
}

/// A previewed change and what the app shows of it.
#[cfg(feature = "onion")]
type Previewed = (AssistantWatchChange, MobileWatchChange);

#[cfg(feature = "onion")]
impl Bound {
    fn action(
        self,
        command: MobileWatchesCommand,
    ) -> Result<(AssistantWatchesAction, Option<Previewed>), Status> {
        match (self, command) {
            (
                Self::Listed {
                    next: Some(after), ..
                },
                MobileWatchesCommand::Next,
            ) => Ok((list(Some(after)), None)),
            (
                Self::Listed {
                    writable: false, ..
                },
                MobileWatchesCommand::Create { .. } | MobileWatchesCommand::Remove { .. },
            ) => Err(Status::Denied),
            (
                Self::Listed { checked_at, .. },
                MobileWatchesCommand::Create {
                    source,
                    predicate,
                    expires_in_seconds,
                    max_events,
                },
            ) => {
                let expires_at = ends_at(checked_at, expires_in_seconds).ok_or(Status::Denied)?;
                let shown = MobileWatchChange::Create {
                    source: source.clone(),
                    predicate: predicate.clone(),
                    expires_at: expires_at.to_string(),
                    max_events,
                };
                let change = AssistantWatchChange::Create {
                    id: format!("watch-{}", WorkId::new().as_str()),
                    source: source.try_into()?,
                    predicate: predicate.into(),
                    expires_at: Some(expires_at),
                    max_events: max_events
                        .map(|max| NonZeroU16::new(max).ok_or(Status::Denied))
                        .transpose()?,
                };
                Ok(previewing(change, shown))
            }
            (Self::Listed { rows, .. }, MobileWatchesCommand::Remove { index }) => {
                let row = usize::try_from(index)
                    .ok()
                    .and_then(|index| rows.into_iter().nth(index))
                    .ok_or(Status::RefreshRequired)?;
                let change = AssistantWatchChange::Remove {
                    id: row.id.clone(),
                    expected: row.revision,
                };
                Ok(previewing(
                    change,
                    MobileWatchChange::Remove { row: row.into() },
                ))
            }
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                MobileWatchesCommand::Confirm,
            ) => Ok((
                AssistantWatchesAction::Apply {
                    change,
                    review,
                    review_until,
                },
                None,
            )),
            _ => Err(Status::RefreshRequired),
        }
    }
}

#[cfg(feature = "onion")]
fn list(after: Option<String>) -> AssistantWatchesAction {
    AssistantWatchesAction::Page {
        after,
        limit: ASSISTANT_WATCHES_PAGE,
    }
}

#[cfg(feature = "onion")]
fn previewing(
    change: AssistantWatchChange,
    shown: MobileWatchChange,
) -> (AssistantWatchesAction, Option<Previewed>) {
    (
        AssistantWatchesAction::Preview {
            change: change.clone(),
        },
        Some((change, shown)),
    )
}

/// Whole seconds from the time of the host, never from the clock of the phone.
#[cfg(feature = "onion")]
fn ends_at(checked_at: Timestamp, seconds: u32) -> Option<Timestamp> {
    if !(DAY_SECONDS..=MAX_DAYS * DAY_SECONDS).contains(&seconds) {
        return None;
    }
    Timestamp::from_second(checked_at.as_second())
        .ok()?
        .checked_add(SignedDuration::from_secs(i64::from(seconds)))
        .ok()
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantWatchesResult,
    (checked_at, expires): (Timestamp, Timestamp),
    writable: bool,
    previewed: Option<Previewed>,
) -> Result<(MobileWatchesResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantWatchesResult::Page { rows, next, total } => {
            let shown = MobileWatchesResult::Watches {
                rows: rows.iter().cloned().map(Into::into).collect(),
                more: next.is_some(),
                total,
                writable,
            };
            let bound = (writable || next.is_some()).then_some(Bound::Listed {
                rows,
                next,
                writable,
                checked_at,
            });
            (shown, bound, expires)
        }
        AssistantWatchesResult::Review {
            review,
            review_until,
            label,
        } => {
            let (change, shown) = previewed.ok_or(Status::Unavailable)?;
            (
                MobileWatchesResult::Review {
                    change: shown,
                    label,
                },
                Some(Bound::Reviewed {
                    change,
                    review,
                    review_until,
                }),
                expires.min(review_until),
            )
        }
        AssistantWatchesResult::Applied { row } => (
            MobileWatchesResult::Created { row: (*row).into() },
            None,
            expires,
        ),
        AssistantWatchesResult::Removed { .. } => (MobileWatchesResult::Removed, None, expires),
        AssistantWatchesResult::LimitReached => (MobileWatchesResult::LimitReached, None, expires),
        AssistantWatchesResult::Conflict => (MobileWatchesResult::Conflict, None, expires),
        AssistantWatchesResult::Protected => (MobileWatchesResult::Protected, None, expires),
    })
}

/// The host can still refuse after it stored a change, so then the outcome is
/// open. The permission read already ended the view of a withdrawn grant, so a
/// refused read never does.
#[cfg(feature = "onion")]
fn refused(status: Status, writing: bool, bound: bool) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy if writing => Status::Unconfirmed,
        Status::Revoked if bound => Status::RefreshRequired,
        Status::Revoked => Status::Unavailable,
        status => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn review_watches(
        &self,
        command: MobileWatchesCommand,
        reviewed: Option<Arc<MobileWatchesReview>>,
    ) -> Result<MobileWatchesPage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, until, action, previewed) = match reviewed {
            None if command == MobileWatchesCommand::Load => {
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
                let budget = valid_interval(permissions.checked_at, permissions.expires_at)
                    .min(LEASE_MILLIS);
                (
                    permissions.grant_revision,
                    None,
                    started + Duration::from_millis(budget),
                    list(None),
                    None,
                )
            }
            Some(review) if review.reader.ptr_eq(&Arc::downgrade(&self.reader)) => {
                // Single use. Taken before any suspension.
                let saved = review
                    .page
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .filter(|saved| started < saved.until)
                    .ok_or(Status::RefreshRequired)?;
                let (action, previewed) = saved.state.action(command)?;
                (
                    saved.grant,
                    Some(saved.sharing),
                    saved.until,
                    action,
                    previewed,
                )
            }
            _ => return Err(Status::RefreshRequired),
        };
        let writing = action.writes();
        let request = AssistantWatchesRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let AssistantWatchesReply {
            grant_revision,
            sharing_revision: sharing,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = self
            .exchange_watches(request, (writing, Some(until)))
            .await
            .map_err(|status| refused(status, writing, sharing_revision.is_some()))?;
        let (result, next, expires) =
            project(result, (checked_at, expires_at), writable, previewed)?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            return Err(if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
        }
        let review = next.map(|state| {
            Arc::new(MobileWatchesReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant: grant_revision,
                    sharing,
                    until,
                    state,
                })),
            })
        });
        Ok(MobileWatchesPage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
        })
    }
}

#[cfg(feature = "onion")]
fn node_id(node: Option<String>) -> Result<Option<NodeId>, Status> {
    node.map(|node| NodeId::try_from(node).map_err(|_| Status::Denied))
        .transpose()
}

#[cfg(feature = "onion")]
impl TryFrom<MobileWatchSource> for AssistantWatchSource {
    type Error = Status;

    fn try_from(item: MobileWatchSource) -> Result<Self, Status> {
        Ok(match item {
            MobileWatchSource::Session { node, session } => Self::Session {
                node: node_id(node)?,
                session: SessionId::try_from(session).map_err(|_| Status::Denied)?,
            },
            MobileWatchSource::Project { node, project } => Self::Project {
                node: node_id(node)?,
                project,
            },
            MobileWatchSource::Job { node, job } => Self::Job {
                node: node_id(node)?,
                job: WorkId::try_from(job).map_err(|_| Status::Denied)?,
            },
            MobileWatchSource::Goal { node, goal } => Self::Goal {
                node: node_id(node)?,
                goal,
            },
            MobileWatchSource::Work { work } => Self::Work { work },
            MobileWatchSource::Approvals => Self::Approvals,
            MobileWatchSource::Node { node } => Self::Node {
                node: NodeId::try_from(node).map_err(|_| Status::Denied)?,
            },
        })
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchSource> for MobileWatchSource {
    fn from(item: AssistantWatchSource) -> Self {
        let name = |node: Option<NodeId>| node.map(|node| node.as_str().to_owned());
        match item {
            AssistantWatchSource::Session { node, session } => Self::Session {
                node: name(node),
                session: session.as_str().to_owned(),
            },
            AssistantWatchSource::Project { node, project } => Self::Project {
                node: name(node),
                project,
            },
            AssistantWatchSource::Job { node, job } => Self::Job {
                node: name(node),
                job: job.as_str().to_owned(),
            },
            AssistantWatchSource::Goal { node, goal } => Self::Goal {
                node: name(node),
                goal,
            },
            AssistantWatchSource::Work { work } => Self::Work { work },
            AssistantWatchSource::Approvals => Self::Approvals,
            AssistantWatchSource::Node { node } => Self::Node {
                node: node.as_str().to_owned(),
            },
        }
    }
}

/// Two enums with the same variants, converted in both directions.
#[cfg(feature = "onion")]
macro_rules! same_variants {
    ($wire:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$wire> for $mobile {
            fn from(item: $wire) -> Self {
                match item {
                    $($wire::$variant => Self::$variant,)+
                }
            }
        }

        impl From<$mobile> for $wire {
            fn from(item: $mobile) -> Self {
                match item {
                    $($mobile::$variant => Self::$variant,)+
                }
            }
        }
    };
}

#[cfg(feature = "onion")]
same_variants!(
    AssistantWatchEvent,
    MobileWatchEvent,
    Waiting,
    Completed,
    Failed,
    Blocked,
    Stale,
    Unreachable,
    Available
);
#[cfg(feature = "onion")]
same_variants!(AssistantWatchField, MobileWatchField, State, Title);

#[cfg(feature = "onion")]
impl From<AssistantWatchPredicate> for MobileWatchPredicate {
    fn from(item: AssistantWatchPredicate) -> Self {
        match item {
            AssistantWatchPredicate::Events { on } => Self::Events {
                on: on.into_iter().map(Into::into).collect(),
            },
            AssistantWatchPredicate::Change {
                fields,
                poll_seconds,
            } => Self::Change {
                fields: fields.into_iter().map(Into::into).collect(),
                poll_seconds,
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileWatchPredicate> for AssistantWatchPredicate {
    fn from(item: MobileWatchPredicate) -> Self {
        match item {
            MobileWatchPredicate::Events { on } => Self::Events {
                on: on.into_iter().map(Into::into).collect(),
            },
            MobileWatchPredicate::Change {
                fields,
                poll_seconds,
            } => Self::Change {
                fields: fields.into_iter().map(Into::into).collect(),
                poll_seconds,
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchFreshness> for MobileWatchFreshness {
    fn from(item: AssistantWatchFreshness) -> Self {
        match item {
            AssistantWatchFreshness::Unverified => Self::Unverified,
            AssistantWatchFreshness::Fresh => Self::Fresh,
            AssistantWatchFreshness::Stale => Self::Stale,
            AssistantWatchFreshness::Unreachable => Self::Unreachable,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchGap> for MobileWatchGap {
    fn from(item: AssistantWatchGap) -> Self {
        Self {
            reason: match item.reason {
                AssistantWatchGapReason::CursorLost => MobileWatchGapReason::CursorLost,
                AssistantWatchGapReason::CursorReset => MobileWatchGapReason::CursorReset,
                AssistantWatchGapReason::SourceUnavailable => {
                    MobileWatchGapReason::SourceUnavailable
                }
            },
            since: item.since.to_string(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchStatus> for MobileWatchStatus {
    fn from(item: AssistantWatchStatus) -> Self {
        match item {
            AssistantWatchStatus::Active => Self::Active,
            AssistantWatchStatus::Expired => Self::Expired,
            AssistantWatchStatus::Finished => Self::Finished,
            AssistantWatchStatus::AccessLost => Self::AccessLost,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchRow> for MobileWatchRow {
    fn from(item: AssistantWatchRow) -> Self {
        let time = |time: Option<Timestamp>| time.map(|time| time.to_string());
        Self {
            source: item.source.into(),
            predicate: item.predicate.into(),
            label: item.label,
            status: item.status.into(),
            freshness: item.freshness.into(),
            last_verified_at: time(item.last_verified_at),
            gap: item.gap.map(Into::into),
            events: item.events,
            last_event_at: time(item.last_event_at),
            expires_at: time(item.expires_at),
            max_events: item.max_events.map(NonZeroU16::get),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn text(status: Status) -> String {
        format!("{status:?}")
    }

    fn row() -> AssistantWatchRow {
        AssistantWatchRow {
            id: "private-watch".into(),
            revision: 4,
            source: AssistantWatchSource::Approvals,
            predicate: AssistantWatchPredicate::Events {
                on: vec![AssistantWatchEvent::Waiting],
            },
            label: None,
            status: AssistantWatchStatus::AccessLost,
            freshness: AssistantWatchFreshness::Unverified,
            last_verified_at: None,
            gap: None,
            events: 0,
            last_event_at: None,
            expires_at: Some(Timestamp::UNIX_EPOCH),
            max_events: None,
        }
    }

    fn listed(next: Option<&str>, writable: bool) -> Bound {
        Bound::Listed {
            rows: vec![row()],
            next: next.map(str::to_owned),
            writable,
            checked_at: Timestamp::UNIX_EPOCH,
        }
    }

    fn create(expires_in_seconds: u32, max_events: Option<u16>) -> MobileWatchesCommand {
        MobileWatchesCommand::Create {
            source: MobileWatchSource::Node {
                node: "laptop".into(),
            },
            predicate: MobileWatchPredicate::Events {
                on: vec![MobileWatchEvent::Unreachable, MobileWatchEvent::Available],
            },
            expires_in_seconds,
            max_events,
        }
    }

    #[test]
    fn every_source_survives_both_directions() -> TestResult {
        let node = || Some("laptop".to_owned());
        for source in [
            MobileWatchSource::Session {
                node: node(),
                session: "session".into(),
            },
            MobileWatchSource::Project {
                node: None,
                project: "project".into(),
            },
            MobileWatchSource::Job {
                node: node(),
                job: "job".into(),
            },
            MobileWatchSource::Goal {
                node: None,
                goal: "goal".into(),
            },
            MobileWatchSource::Work {
                work: "handle".into(),
            },
            MobileWatchSource::Approvals,
            MobileWatchSource::Node {
                node: "laptop".into(),
            },
        ] {
            let wire = AssistantWatchSource::try_from(source.clone()).map_err(text)?;
            assert!(MobileWatchSource::from(wire) == source);
        }
        let empty = MobileWatchSource::Node { node: "  ".into() };
        assert!(matches!(
            AssistantWatchSource::try_from(empty),
            Err(Status::Denied)
        ));
        let change = MobileWatchPredicate::Change {
            fields: vec![MobileWatchField::State, MobileWatchField::Title],
            poll_seconds: 300,
        };
        let wire = AssistantWatchPredicate::from(change.clone());
        assert!(MobileWatchPredicate::from(wire) == change);
        Ok(())
    }

    #[test]
    fn each_page_only_permits_its_own_next_step() {
        assert!(matches!(
            listed(Some("cursor"), true).action(MobileWatchesCommand::Next),
            Ok((AssistantWatchesAction::Page { after: Some(after), .. }, None))
                if after == "cursor"
        ));
        assert!(matches!(
            listed(None, true).action(MobileWatchesCommand::Remove { index: 0 }),
            Ok((
                AssistantWatchesAction::Preview {
                    change: AssistantWatchChange::Remove { id, expected: 4 },
                },
                Some(_),
            )) if id == "private-watch"
        ));
        for command in [
            MobileWatchesCommand::Load,
            MobileWatchesCommand::Next,
            MobileWatchesCommand::Remove { index: 1 },
            MobileWatchesCommand::Confirm,
        ] {
            assert!(matches!(
                listed(None, true).action(command),
                Err(Status::RefreshRequired)
            ));
        }
        for command in [
            create(DAY_SECONDS, None),
            MobileWatchesCommand::Remove { index: 0 },
        ] {
            assert!(matches!(
                listed(Some("cursor"), false).action(command),
                Err(Status::Denied)
            ));
        }
        let reviewed = || Bound::Reviewed {
            change: AssistantWatchChange::Remove {
                id: "private-watch".into(),
                expected: 4,
            },
            review: "token".into(),
            review_until: Timestamp::UNIX_EPOCH,
        };
        for command in [MobileWatchesCommand::Next, create(DAY_SECONDS, None)] {
            assert!(matches!(
                reviewed().action(command),
                Err(Status::RefreshRequired)
            ));
        }
    }

    #[test]
    fn a_confirmation_repeats_the_previewed_change() -> TestResult {
        let (action, previewed) = listed(None, true)
            .action(create(7 * DAY_SECONDS, Some(1)))
            .map_err(text)?;
        let AssistantWatchesAction::Preview { change } = action else {
            return Err("no preview".into());
        };
        let review = AssistantWatchesResult::Review {
            review: "token".into(),
            review_until: Timestamp::UNIX_EPOCH,
            label: None,
        };
        let span = (Timestamp::UNIX_EPOCH, Timestamp::MAX);
        let (shown, next, until) =
            project(review.clone(), span, true, previewed).map_err(text)?;
        assert_eq!(until, Timestamp::UNIX_EPOCH);
        assert!(matches!(
            shown,
            MobileWatchesResult::Review {
                change: MobileWatchChange::Create { expires_at, max_events: Some(1), .. },
                label: None,
            } if expires_at == "1970-01-08T00:00:00Z"
        ));
        let next = next.ok_or("no review")?;
        assert!(matches!(
            next.action(MobileWatchesCommand::Confirm),
            Ok((AssistantWatchesAction::Apply { change: sent, .. }, None)) if sent == change
        ));
        assert!(matches!(
            project(review, span, true, None),
            Err(Status::Unavailable)
        ));
        Ok(())
    }

    #[test]
    fn a_new_watch_ends_at_a_whole_second_of_the_host() -> TestResult {
        let checked = Timestamp::new(100, 987_654_321)?;
        let end = ends_at(checked, DAY_SECONDS).ok_or("no end")?;
        assert_eq!(end, Timestamp::from_second(100 + i64::from(DAY_SECONDS))?);
        for seconds in [0, DAY_SECONDS - 1, MAX_DAYS * DAY_SECONDS + 1, u32::MAX] {
            assert!(ends_at(checked, seconds).is_none());
        }
        assert!(ends_at(Timestamp::MAX, DAY_SECONDS).is_none());
        assert!(matches!(
            listed(None, true).action(create(DAY_SECONDS, Some(0))),
            Err(Status::Denied)
        ));
        Ok(())
    }

    #[test]
    fn a_read_only_page_permits_only_the_next_page() -> TestResult {
        let bound = |next: Option<&str>, writable| {
            let page = AssistantWatchesResult::Page {
                rows: vec![row()],
                next: next.map(str::to_owned),
                total: None,
            };
            let span = (Timestamp::UNIX_EPOCH, Timestamp::MAX);
            project(page, span, writable, None).map_err(text)
        };
        let (shown, next, _) = bound(None, false)?;
        assert!(next.is_none());
        // An unknown total never becomes zero, and a lost source has no title.
        assert!(matches!(
            shown,
            MobileWatchesResult::Watches { rows, more: false, total: None, writable: false }
                if rows.iter().all(|row| {
                    row.label.is_none() && row.status == MobileWatchStatus::AccessLost
                })
        ));
        assert!(bound(Some("cursor"), false)?.1.is_some());
        assert!(bound(None, true)?.1.is_some());
        Ok(())
    }

    #[test]
    fn a_refused_confirmation_leaves_the_outcome_open() {
        for status in [Status::Revoked, Status::Denied, Status::Busy] {
            assert_eq!(refused(status, true, true), Status::Unconfirmed);
        }
        assert_eq!(
            refused(Status::Revoked, false, true),
            Status::RefreshRequired
        );
        assert_eq!(refused(Status::Revoked, false, false), Status::Unavailable);
        assert_eq!(refused(Status::Denied, false, true), Status::Denied);
    }
}
