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
        AssistantWatchChange, AssistantWatchDecisionKind, AssistantWatchDecisionLimits,
        AssistantWatchDecisionMissing, AssistantWatchDecisionOutcome, AssistantWatchDecisionRow,
        AssistantWatchDecisionsAction, AssistantWatchDecisionsChange,
        AssistantWatchDecisionsResult, AssistantWatchDecisionsStatus,
        AssistantWatchDecisionsSwitch, AssistantWatchDecisionsWait, AssistantWatchEvent,
        AssistantWatchField, AssistantWatchFreshness, AssistantWatchGap, AssistantWatchGapReason,
        AssistantWatchPredicate, AssistantWatchRefusal, AssistantWatchRow, AssistantWatchSource,
        AssistantWatchStatus, AssistantWatchesAction, AssistantWatchesReply,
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

/// Why a new watch of another server was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchRefusal {
    NotConnected,
    NotReachable,
    NoRight,
    NotOffered,
    /// A reason of a newer host.
    Unknown,
}

/// Local minutes after midnight. The quiet time may span midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileWatchDecisionLimits {
    pub per_day: u8,
    pub quiet_from_minute: u16,
    pub quiet_until_minute: u16,
}

/// Why the assistant decides nothing now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchDecisionsWait {
    /// Another device of the owner switched it on.
    AnotherDevice,
    /// This device or the assistant was set up again.
    OwnerChanged,
    HostedElsewhere,
    Paused,
    Policy,
    QuietHours,
    NewWorkPaused,
    /// The release for the watches is missing.
    Access,
    ModelChanged,
    DailyLimit,
    /// The host cannot tell now.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchDecisionKind {
    Observe,
    Answer,
    Plan,
    Delegate,
    Ask,
    Wait,
}

/// Why there was no usable answer of the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchDecisionMissing {
    NotSent,
    Timeout,
    NoAnswer,
    InvalidAnswer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchDecisionOutcome {
    Asking,
    /// Unknown. The request is never sent again.
    Interrupted,
    Pending,
    Nothing,
    /// The answer or question is in the inbox.
    Entered,
    /// Only a proposal, which the owner has to confirm.
    Proposed,
    ListFull,
    /// The switch went off before anything followed.
    Dropped,
    NotDelivered,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileWatchDecisionsSwitch {
    pub limits: MobileWatchDecisionLimits,
    pub time_zone: String,
    /// None is unknown, never zero. It may exceed a lowered limit.
    pub used_today: Option<u8>,
    /// None means that nothing holds a decision back.
    pub waits_for: Option<MobileWatchDecisionsWait>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileWatchDecisionRow {
    pub at: String,
    /// None while the outcome of the request is open.
    pub kind: Option<MobileWatchDecisionKind>,
    /// Untrusted text of a model.
    pub reason: Option<String>,
    pub missing: Option<MobileWatchDecisionMissing>,
    pub outcome: MobileWatchDecisionOutcome,
}

/// The decisions of the assistant after an event of a watch.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWatchDecisions {
    Status {
        /// None means off.
        switch: Option<MobileWatchDecisionsSwitch>,
        /// Newest first, also while the switch is off.
        recent: Vec<MobileWatchDecisionRow>,
        /// False if this device may only read them.
        writable: bool,
    },
    Review {
        /// None switches them off. Then the other fields are absent, too.
        limits: Option<MobileWatchDecisionLimits>,
        time_zone: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        /// Absent if the model has no effort to choose.
        effort: Option<String>,
    },
    Applied {
        switch: Option<MobileWatchDecisionsSwitch>,
        recent: Vec<MobileWatchDecisionRow>,
    },
    /// The switch or its terms changed in the meantime. Nothing was changed.
    Conflict,
    Protected,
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
    /// Sends the preview again while another server is being asked.
    Repeat,
    /// Reads the decisions beside a listed page and leaves its review as it
    /// is.
    Decisions,
    /// Previews the switch of the decisions or its new limits.
    SwitchDecisionsOn {
        limits: MobileWatchDecisionLimits,
    },
    SwitchDecisionsOff,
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
    /// `Busy` together with a `review` means that the other server is being
    /// asked. Repeat with `Repeat` after a preview, or with `Confirm` after a
    /// confirmation.
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileWatchesResult>,
    /// Absent if nothing can follow, for example after a final result.
    pub review: Option<Arc<MobileWatchesReview>>,
    /// Only the answer to a command about the decisions. Then `result` is
    /// absent.
    #[uniffi(default = None)]
    pub decisions: Option<MobileWatchDecisions>,
    /// Only present beside `Protected`. None means that no reason was given.
    #[uniffi(default = None)]
    pub refusal: Option<MobileWatchRefusal>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Load` starts without a review. `Decisions` reads beside the listed page
    /// of a review without using it up, or starts without one. Any other
    /// command consumes the review of the page before, even if it fails. A
    /// preview or confirmation which asks another server can answer `Busy`
    /// with a new `review`, then `Repeat` or `Confirm` sends the same request.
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
            decisions: None,
            refusal: None,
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

#[cfg(feature = "onion")]
impl MobileWatchesReview {
    /// Single use.
    fn take(&self, now: Instant) -> Option<Authority> {
        self.page
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|saved| now < saved.until)
    }

    /// Grant, release and end of a listed page for one more read. Its own next
    /// step stays possible.
    fn beside(&self, now: Instant) -> Option<(NonZeroU64, NonZeroU64, Instant)> {
        let slot = self.page.lock().ok()?;
        slot.as_ref()
            .filter(|saved| now < saved.until && matches!(saved.state, Bound::Listed { .. }))
            .map(|saved| (saved.grant, saved.sharing, saved.until))
    }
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
    /// A preview which waits for another server. Only the same one follows.
    Asking(Box<(AssistantWatchChange, MobileWatchChange)>),
    /// The shown decisions, which this device may switch.
    Deciding,
    Switching {
        change: AssistantWatchDecisionsChange,
        review: String,
        review_until: Timestamp,
    },
}

/// A previewed change.
#[cfg(feature = "onion")]
enum Previewed {
    /// Also what the app shows of it.
    Watch(Box<(AssistantWatchChange, MobileWatchChange)>),
    Decisions(AssistantWatchDecisionsChange),
}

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
            (Self::Asking(asked), MobileWatchesCommand::Repeat) => {
                let (change, shown) = *asked;
                Ok(previewing(change, shown))
            }
            (Self::Deciding, MobileWatchesCommand::SwitchDecisionsOn { limits }) => {
                let limits = limits.into();
                switching(AssistantWatchDecisionsChange::On { limits })
            }
            (Self::Deciding, MobileWatchesCommand::SwitchDecisionsOff) => {
                switching(AssistantWatchDecisionsChange::Off {})
            }
            (
                Self::Switching {
                    change,
                    review,
                    review_until,
                },
                MobileWatchesCommand::Confirm,
            ) => Ok((
                AssistantWatchesAction::Decisions {
                    action: AssistantWatchDecisionsAction::Apply {
                        change,
                        review,
                        review_until,
                    },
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
        Some(Previewed::Watch(Box::new((change, shown)))),
    )
}

/// Whether the host has to ask another server about this change. A node is
/// answered at once, and worker profiles name the coordinator itself.
#[cfg(feature = "onion")]
fn asks_another_server(change: &AssistantWatchChange, own: &NodeId) -> bool {
    let AssistantWatchChange::Create { source, .. } = change else {
        return false;
    };
    source.elsewhere()
        && !matches!(source, AssistantWatchSource::Node { .. })
        && source.node().is_some_and(|node| node != own)
}

/// Asks the host what this switch means. Limits it cannot accept stay here.
#[cfg(feature = "onion")]
fn switching(
    change: AssistantWatchDecisionsChange,
) -> Result<(AssistantWatchesAction, Option<Previewed>), Status> {
    if !change.valid() {
        return Err(Status::Denied);
    }
    let action = AssistantWatchDecisionsAction::Preview {
        change: change.clone(),
    };
    Ok((
        AssistantWatchesAction::Decisions { action },
        Some(Previewed::Decisions(change)),
    ))
}

#[cfg(feature = "onion")]
fn decisions() -> AssistantWatchesAction {
    AssistantWatchesAction::Decisions {
        action: AssistantWatchDecisionsAction::Status {},
    }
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
            let Some(Previewed::Watch(previewed)) = previewed else {
                return Err(Status::Unavailable);
            };
            let (change, shown) = *previewed;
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
        AssistantWatchesResult::Protected { .. } => (MobileWatchesResult::Protected, None, expires),
        // It has its own projection.
        AssistantWatchesResult::Decisions { .. } => return Err(Status::Unavailable),
    })
}

/// The same for an answer about the decisions.
#[cfg(feature = "onion")]
fn project_decisions(
    result: AssistantWatchDecisionsResult,
    expires: Timestamp,
    writable: bool,
    previewed: Option<Previewed>,
) -> Result<(MobileWatchDecisions, Option<Bound>, Timestamp), Status> {
    let shown = |status: AssistantWatchDecisionsStatus| {
        (
            status.switch.map(MobileWatchDecisionsSwitch::from),
            status
                .recent
                .into_iter()
                .map(MobileWatchDecisionRow::from)
                .collect::<Vec<_>>(),
        )
    };
    Ok(match result {
        AssistantWatchDecisionsResult::Status { status } => {
            let (switch, recent) = shown(status);
            (
                MobileWatchDecisions::Status {
                    switch,
                    recent,
                    writable,
                },
                writable.then_some(Bound::Deciding),
                expires,
            )
        }
        AssistantWatchDecisionsResult::Review {
            review,
            review_until,
            terms,
        } => {
            let Some(Previewed::Decisions(change)) = previewed else {
                return Err(Status::Unavailable);
            };
            let limits = match &change {
                AssistantWatchDecisionsChange::On { limits } => Some((*limits).into()),
                AssistantWatchDecisionsChange::Off {} => None,
            };
            // Without its terms nobody can judge what is switched on.
            if limits.is_some() != terms.is_some() {
                return Err(Status::Unavailable);
            }
            let (time_zone, model) = terms.map(|terms| (terms.time_zone, terms.model)).unzip();
            let (provider, model, effort) = match model {
                Some(choice) => (Some(choice.provider), Some(choice.model), choice.effort),
                None => (None, None, None),
            };
            (
                MobileWatchDecisions::Review {
                    limits,
                    time_zone,
                    provider,
                    model,
                    effort,
                },
                Some(Bound::Switching {
                    change,
                    review,
                    review_until,
                }),
                expires.min(review_until),
            )
        }
        AssistantWatchDecisionsResult::Applied { status } => {
            let (switch, recent) = shown(status);
            (
                MobileWatchDecisions::Applied { switch, recent },
                None,
                expires,
            )
        }
        AssistantWatchDecisionsResult::Conflict {} => {
            (MobileWatchDecisions::Conflict, None, expires)
        }
        AssistantWatchDecisionsResult::Protected {} => {
            (MobileWatchDecisions::Protected, None, expires)
        }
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
            None if matches!(
                command,
                MobileWatchesCommand::Load | MobileWatchesCommand::Decisions
            ) =>
            {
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
                    if command == MobileWatchesCommand::Load {
                        list(None)
                    } else {
                        decisions()
                    },
                    None,
                )
            }
            Some(review)
                if review.reader.ptr_eq(&Arc::downgrade(&self.reader))
                    && command == MobileWatchesCommand::Decisions =>
            {
                let (grant, sharing, until) =
                    review.beside(started).ok_or(Status::RefreshRequired)?;
                (grant, Some(sharing), until, decisions(), None)
            }
            Some(review) if review.reader.ptr_eq(&Arc::downgrade(&self.reader)) => {
                // Single use. Taken before any suspension.
                let saved = review.take(started).ok_or(Status::RefreshRequired)?;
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
        // What may follow if the host is still asking another server.
        let own = &self.reader.expected.coordinator.node;
        let asked = match (&action, &previewed) {
            (AssistantWatchesAction::Preview { change }, Some(Previewed::Watch(previewed)))
                if asks_another_server(change, own) =>
            {
                Some(Bound::Asking(previewed.clone()))
            }
            (
                AssistantWatchesAction::Apply {
                    change,
                    review,
                    review_until,
                },
                _,
            ) if asks_another_server(change, own) => Some(Bound::Reviewed {
                change: change.clone(),
                review: review.clone(),
                review_until: *review_until,
            }),
            _ => None,
        };
        let request = AssistantWatchesRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let exchanged = self.exchange_watches(request, (writing, Some(until))).await;
        // Only the same request follows, and only until the old end.
        let left = until.saturating_duration_since(Instant::now());
        if let (Err(Status::Busy), Some(state), Some(sharing)) =
            (&exchanged, asked, sharing_revision)
            && !left.is_zero()
            && self.reader.current()
        {
            return Ok(MobileWatchesPage {
                status: Status::Busy,
                valid_for_millis: u64::try_from(left.as_millis())
                    .unwrap_or(0)
                    .min(LEASE_MILLIS),
                result: None,
                review: Some(Arc::new(MobileWatchesReview {
                    reader: Arc::downgrade(&self.reader),
                    page: Mutex::new(Some(Authority {
                        grant: grant_revision,
                        sharing,
                        until,
                        state,
                    })),
                })),
                decisions: None,
                refusal: None,
            });
        }
        let AssistantWatchesReply {
            grant_revision,
            sharing_revision: sharing,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = exchanged.map_err(|status| refused(status, writing, sharing_revision.is_some()))?;
        let refusal = match &result {
            AssistantWatchesResult::Protected { reason } => reason.map(Into::into),
            _ => None,
        };
        let (result, decisions, next, expires) = match result {
            AssistantWatchesResult::Decisions { result } => {
                let (shown, next, expires) =
                    project_decisions(*result, expires_at, writable, previewed)?;
                (None, Some(shown), next, expires)
            }
            result => {
                let (shown, next, expires) =
                    project(result, (checked_at, expires_at), writable, previewed)?;
                (Some(shown), None, next, expires)
            }
        };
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
            result,
            review,
            decisions,
            refusal,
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
same_variants!(
    AssistantWatchRefusal,
    MobileWatchRefusal,
    NotConnected,
    NotReachable,
    NoRight,
    NotOffered,
    Unknown
);
#[cfg(feature = "onion")]
same_variants!(
    AssistantWatchDecisionsWait,
    MobileWatchDecisionsWait,
    AnotherDevice,
    OwnerChanged,
    HostedElsewhere,
    Paused,
    Policy,
    QuietHours,
    NewWorkPaused,
    Access,
    ModelChanged,
    DailyLimit,
    Unknown
);
#[cfg(feature = "onion")]
same_variants!(
    AssistantWatchDecisionKind,
    MobileWatchDecisionKind,
    Observe,
    Answer,
    Plan,
    Delegate,
    Ask,
    Wait
);
#[cfg(feature = "onion")]
same_variants!(
    AssistantWatchDecisionMissing,
    MobileWatchDecisionMissing,
    NotSent,
    Timeout,
    NoAnswer,
    InvalidAnswer
);
#[cfg(feature = "onion")]
same_variants!(
    AssistantWatchDecisionOutcome,
    MobileWatchDecisionOutcome,
    Asking,
    Interrupted,
    Pending,
    Nothing,
    Entered,
    Proposed,
    ListFull,
    Dropped,
    NotDelivered
);

#[cfg(feature = "onion")]
impl From<AssistantWatchDecisionLimits> for MobileWatchDecisionLimits {
    fn from(item: AssistantWatchDecisionLimits) -> Self {
        Self {
            per_day: item.per_day,
            quiet_from_minute: item.quiet_from_minute,
            quiet_until_minute: item.quiet_until_minute,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileWatchDecisionLimits> for AssistantWatchDecisionLimits {
    fn from(item: MobileWatchDecisionLimits) -> Self {
        Self {
            per_day: item.per_day,
            quiet_from_minute: item.quiet_from_minute,
            quiet_until_minute: item.quiet_until_minute,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchDecisionsSwitch> for MobileWatchDecisionsSwitch {
    fn from(item: AssistantWatchDecisionsSwitch) -> Self {
        Self {
            limits: item.limits.into(),
            time_zone: item.time_zone,
            used_today: item.used_today,
            waits_for: item.waits_for.map(Into::into),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWatchDecisionRow> for MobileWatchDecisionRow {
    fn from(item: AssistantWatchDecisionRow) -> Self {
        Self {
            at: item.at.to_string(),
            kind: item.kind.map(Into::into),
            reason: item.reason,
            missing: item.missing.map(Into::into),
            outcome: item.outcome.into(),
        }
    }
}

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
        let (shown, next, until) = project(review.clone(), span, true, previewed).map_err(text)?;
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
    fn only_a_chat_or_job_of_another_server_is_asked_about() -> TestResult {
        let own = NodeId::try_from("coord")?;
        let asks = |source: MobileWatchSource| -> Result<bool, String> {
            let change = AssistantWatchChange::Create {
                id: "private-watch".into(),
                source: AssistantWatchSource::try_from(source).map_err(text)?,
                predicate: AssistantWatchPredicate::Events {
                    on: vec![AssistantWatchEvent::Unreachable],
                },
                expires_at: None,
                max_events: None,
            };
            Ok(asks_another_server(&change, &own))
        };
        let session = |node: Option<&str>| MobileWatchSource::Session {
            node: node.map(str::to_owned),
            session: "session".into(),
        };
        assert!(asks(session(Some("laptop")))?);
        assert!(asks(MobileWatchSource::Job {
            node: Some("laptop".into()),
            job: "job".into(),
        })?);
        for source in [
            session(None),
            session(Some("coord")),
            MobileWatchSource::Node {
                node: "laptop".into(),
            },
            MobileWatchSource::Project {
                node: Some("laptop".into()),
                project: "project".into(),
            },
        ] {
            assert!(!asks(source)?);
        }
        let remove = AssistantWatchChange::Remove {
            id: "private-watch".into(),
            expected: 4,
        };
        assert!(!asks_another_server(&remove, &own));
        Ok(())
    }

    #[test]
    fn a_waiting_preview_only_repeats_itself() -> TestResult {
        let (action, previewed) = listed(None, true)
            .action(create(DAY_SECONDS, None))
            .map_err(text)?;
        let AssistantWatchesAction::Preview { change } = action else {
            return Err("no preview".into());
        };
        let Some(Previewed::Watch(previewed)) = previewed else {
            return Err("nothing previewed".into());
        };
        let asking = || Bound::Asking(previewed.clone());
        assert!(matches!(
            asking().action(MobileWatchesCommand::Repeat),
            Ok((AssistantWatchesAction::Preview { change: sent }, Some(_))) if sent == change
        ));
        for command in [
            MobileWatchesCommand::Confirm,
            MobileWatchesCommand::Next,
            create(DAY_SECONDS, None),
        ] {
            assert!(matches!(
                asking().action(command),
                Err(Status::RefreshRequired)
            ));
        }
        assert!(matches!(
            listed(None, true).action(MobileWatchesCommand::Repeat),
            Err(Status::RefreshRequired)
        ));
        Ok(())
    }

    #[test]
    fn every_refusal_keeps_its_reason() {
        for (wire, shown) in [
            (
                AssistantWatchRefusal::NotConnected,
                MobileWatchRefusal::NotConnected,
            ),
            (
                AssistantWatchRefusal::NotReachable,
                MobileWatchRefusal::NotReachable,
            ),
            (AssistantWatchRefusal::NoRight, MobileWatchRefusal::NoRight),
            (
                AssistantWatchRefusal::NotOffered,
                MobileWatchRefusal::NotOffered,
            ),
            (AssistantWatchRefusal::Unknown, MobileWatchRefusal::Unknown),
        ] {
            assert_eq!(MobileWatchRefusal::from(wire), shown);
        }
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

    const LIMITS: MobileWatchDecisionLimits = MobileWatchDecisionLimits {
        per_day: 4,
        quiet_from_minute: 1320,
        quiet_until_minute: 480,
    };

    fn status(switched: bool) -> AssistantWatchDecisionsStatus {
        AssistantWatchDecisionsStatus {
            switch: switched.then(|| AssistantWatchDecisionsSwitch {
                limits: LIMITS.into(),
                time_zone: "Europe/Berlin".into(),
                since: Timestamp::UNIX_EPOCH,
                used_today: None,
                waits_for: Some(AssistantWatchDecisionsWait::AnotherDevice),
            }),
            recent: vec![AssistantWatchDecisionRow {
                watch: "private-watch".into(),
                at: Timestamp::UNIX_EPOCH,
                kind: None,
                reason: None,
                missing: None,
                outcome: AssistantWatchDecisionOutcome::Interrupted,
                next_not_before: None,
            }],
        }
    }

    fn reviewing(switched: bool) -> Result<AssistantWatchDecisionsResult, serde_json::Error> {
        let mut result = serde_json::json!({
            "kind": "review", "review": "token", "review_until": Timestamp::UNIX_EPOCH,
        });
        if switched {
            result["terms"] = serde_json::json!({
                "time_zone": "Europe/Berlin", "model": {"provider": "local", "model": "small"},
            });
        }
        serde_json::from_value(result)
    }

    #[test]
    fn decisions_only_permit_a_reviewed_switch() {
        let on = |limits| MobileWatchesCommand::SwitchDecisionsOn { limits };
        assert!(matches!(
            Bound::Deciding.action(on(LIMITS)),
            Ok((
                AssistantWatchesAction::Decisions {
                    action: AssistantWatchDecisionsAction::Preview {
                        change: AssistantWatchDecisionsChange::On { limits },
                    },
                },
                Some(Previewed::Decisions(_)),
            )) if MobileWatchDecisionLimits::from(limits) == LIMITS
        ));
        assert!(matches!(
            Bound::Deciding.action(MobileWatchesCommand::SwitchDecisionsOff),
            Ok((AssistantWatchesAction::Decisions { .. }, Some(_)))
        ));
        for wrong in [
            MobileWatchDecisionLimits {
                per_day: 0,
                ..LIMITS
            },
            MobileWatchDecisionLimits {
                per_day: 25,
                ..LIMITS
            },
            MobileWatchDecisionLimits {
                quiet_from_minute: 480,
                ..LIMITS
            },
            MobileWatchDecisionLimits {
                quiet_until_minute: 1440,
                ..LIMITS
            },
        ] {
            assert!(matches!(
                Bound::Deciding.action(on(wrong)),
                Err(Status::Denied)
            ));
        }
        for command in [
            MobileWatchesCommand::Load,
            MobileWatchesCommand::Next,
            MobileWatchesCommand::Remove { index: 0 },
            MobileWatchesCommand::Confirm,
            MobileWatchesCommand::Decisions,
            create(DAY_SECONDS, None),
        ] {
            assert!(matches!(
                Bound::Deciding.action(command),
                Err(Status::RefreshRequired)
            ));
        }
        let switching = || Bound::Switching {
            change: AssistantWatchDecisionsChange::Off {},
            review: "token".into(),
            review_until: Timestamp::UNIX_EPOCH,
        };
        for command in [
            MobileWatchesCommand::Next,
            MobileWatchesCommand::Decisions,
            MobileWatchesCommand::SwitchDecisionsOff,
            on(LIMITS),
        ] {
            assert!(matches!(
                switching().action(command),
                Err(Status::RefreshRequired)
            ));
        }
        for command in [on(LIMITS), MobileWatchesCommand::SwitchDecisionsOff] {
            assert!(matches!(
                listed(None, true).action(command),
                Err(Status::RefreshRequired)
            ));
        }
    }

    #[test]
    fn a_confirmation_repeats_the_previewed_switch() -> TestResult {
        for command in [
            MobileWatchesCommand::SwitchDecisionsOn { limits: LIMITS },
            MobileWatchesCommand::SwitchDecisionsOff,
        ] {
            let switched = command != MobileWatchesCommand::SwitchDecisionsOff;
            let (action, previewed) = Bound::Deciding.action(command).map_err(text)?;
            assert!(!action.writes());
            let AssistantWatchesAction::Decisions {
                action: AssistantWatchDecisionsAction::Preview { change },
            } = action
            else {
                return Err("no preview".into());
            };
            let (shown, next, until) =
                project_decisions(reviewing(switched)?, Timestamp::MAX, true, previewed)
                    .map_err(text)?;
            assert_eq!(until, Timestamp::UNIX_EPOCH);
            let MobileWatchDecisions::Review {
                limits,
                time_zone,
                provider,
                model,
                effort: None,
            } = shown
            else {
                return Err("no review".into());
            };
            assert_eq!(limits, switched.then_some(LIMITS));
            assert_eq!(time_zone.is_some(), switched);
            assert_eq!((provider.is_some(), model.is_some()), (switched, switched));
            let (action, previewed) = next
                .ok_or("no review")?
                .action(MobileWatchesCommand::Confirm)
                .map_err(text)?;
            assert!(action.writes() && previewed.is_none());
            assert!(matches!(
                action,
                AssistantWatchesAction::Decisions {
                    action: AssistantWatchDecisionsAction::Apply { change: sent, review, .. },
                } if sent == change && review == "token"
            ));
            assert!(matches!(
                project_decisions(reviewing(switched)?, Timestamp::MAX, true, None),
                Err(Status::Unavailable)
            ));
        }
        // A review of a watch never confirms a switch.
        let (_, previewed) = listed(None, true)
            .action(create(DAY_SECONDS, None))
            .map_err(text)?;
        assert!(project_decisions(reviewing(true)?, Timestamp::MAX, true, previewed).is_err());
        Ok(())
    }

    #[test]
    fn a_read_only_status_binds_nothing_and_an_unknown_use_stays_unknown() -> TestResult {
        for writable in [false, true] {
            let result = AssistantWatchDecisionsResult::Status {
                status: status(true),
            };
            let (shown, next, _) =
                project_decisions(result, Timestamp::MAX, writable, None).map_err(text)?;
            assert_eq!(matches!(next, Some(Bound::Deciding)), writable);
            assert!(matches!(
                shown,
                MobileWatchDecisions::Status { switch: Some(switch), recent, writable: found }
                    if found == writable
                        && switch.used_today.is_none()
                        && switch.waits_for == Some(MobileWatchDecisionsWait::AnotherDevice)
                        && recent[0].kind.is_none()
            ));
        }
        for result in [
            AssistantWatchDecisionsResult::Applied {
                status: status(false),
            },
            AssistantWatchDecisionsResult::Conflict {},
            AssistantWatchDecisionsResult::Protected {},
        ] {
            let (_, next, _) =
                project_decisions(result, Timestamp::MAX, true, None).map_err(text)?;
            assert!(next.is_none());
        }
        Ok(())
    }

    #[test]
    fn reading_the_decisions_leaves_the_listed_page_usable() {
        let now = Instant::now();
        let review = |state| MobileWatchesReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                until: now + Duration::from_secs(1),
                state,
            })),
        };
        let page = review(listed(None, true));
        for _ in 0..2 {
            assert!(page.beside(now).is_some());
        }
        assert!(page.beside(now + Duration::from_secs(1)).is_none());
        assert!(page.take(now).is_some_and(|saved| {
            saved
                .state
                .action(MobileWatchesCommand::Remove { index: 0 })
                .is_ok()
        }));
        assert!(page.beside(now).is_none() && page.take(now).is_none());
        assert!(review(Bound::Deciding).beside(now).is_none());
    }

    #[test]
    fn a_word_of_the_decisions_survives_both_directions() {
        for item in [
            MobileWatchDecisionsWait::AnotherDevice,
            MobileWatchDecisionsWait::OwnerChanged,
            MobileWatchDecisionsWait::HostedElsewhere,
            MobileWatchDecisionsWait::Paused,
            MobileWatchDecisionsWait::Policy,
            MobileWatchDecisionsWait::QuietHours,
            MobileWatchDecisionsWait::NewWorkPaused,
            MobileWatchDecisionsWait::Access,
            MobileWatchDecisionsWait::ModelChanged,
            MobileWatchDecisionsWait::DailyLimit,
            MobileWatchDecisionsWait::Unknown,
        ] {
            let wire = AssistantWatchDecisionsWait::from(item);
            assert_eq!(MobileWatchDecisionsWait::from(wire), item);
        }
        for item in [
            MobileWatchDecisionKind::Observe,
            MobileWatchDecisionKind::Answer,
            MobileWatchDecisionKind::Plan,
            MobileWatchDecisionKind::Delegate,
            MobileWatchDecisionKind::Ask,
            MobileWatchDecisionKind::Wait,
        ] {
            let wire = AssistantWatchDecisionKind::from(item);
            assert_eq!(MobileWatchDecisionKind::from(wire), item);
        }
        for item in [
            MobileWatchDecisionMissing::NotSent,
            MobileWatchDecisionMissing::Timeout,
            MobileWatchDecisionMissing::NoAnswer,
            MobileWatchDecisionMissing::InvalidAnswer,
        ] {
            let wire = AssistantWatchDecisionMissing::from(item);
            assert_eq!(MobileWatchDecisionMissing::from(wire), item);
        }
        for item in [
            MobileWatchDecisionOutcome::Asking,
            MobileWatchDecisionOutcome::Interrupted,
            MobileWatchDecisionOutcome::Pending,
            MobileWatchDecisionOutcome::Nothing,
            MobileWatchDecisionOutcome::Entered,
            MobileWatchDecisionOutcome::Proposed,
            MobileWatchDecisionOutcome::ListFull,
            MobileWatchDecisionOutcome::Dropped,
            MobileWatchDecisionOutcome::NotDelivered,
        ] {
            let wire = AssistantWatchDecisionOutcome::from(item);
            assert_eq!(MobileWatchDecisionOutcome::from(wire), item);
        }
    }
}
