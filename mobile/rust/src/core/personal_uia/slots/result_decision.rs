//! Decisions on finished results. The owner reads one verified result,
//! previews a decision and confirms it. A decision starts, publishes and
//! grants nothing. The app names a result by its position on one page and
//! never supplies a stored id, a digest, a revision or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantCheckOutcome, AssistantDecidableResult,
        AssistantDecisionRecord, AssistantPermissionsRequest, AssistantResultContent,
        AssistantResultDecision, AssistantResultDecisionAction, AssistantResultDecisionChange,
        AssistantResultDecisionReply, AssistantResultDecisionRequest,
        AssistantResultDecisionResult, AssistantResultReference, AssistantResultTarget,
    },
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Only the conversation right counts here. The right to observe is checked
/// before each list, and an older host is noticed only on the first read.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileResultDecisionKind {
    Accepted,
    Rejected,
    /// Needs a note. The owner sends any message separately in the chat.
    ClarificationRequested,
}

/// Every position refers to the page of the passed review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileResultDecisionCommand {
    /// The newest verified results, those without a decision first.
    Load,
    Open {
        index: u32,
    },
    Preview {
        decision: MobileResultDecisionKind,
        note: Option<String>,
    },
    /// Sends exactly the previewed decision once.
    Confirm,
}

/// One verified result without its content.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileResultDecisionRow {
    /// None for a contribution or if the host could not show it.
    pub title: Option<String>,
    /// The other assistant that made the contribution.
    pub from: Option<String>,
    pub updated_at: String,
    pub decided: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileResultDecisionOutcome {
    Met,
    NotMet,
    Unresolved,
}

/// How the other assistant judged one criterion of its own work.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileResultDecisionCheck {
    pub criterion: String,
    pub outcome: MobileResultDecisionOutcome,
    pub note: Option<String>,
}

/// Untrusted text of another assistant. Display only, and only as plain text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileResultDecisionOutput {
    pub findings: Vec<String>,
    pub limitations: Vec<String>,
    pub open_questions: Vec<String>,
    pub checks: Vec<MobileResultDecisionCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileResultDecisionContent {
    Cycle {
        objective: String,
        criteria: Vec<String>,
        verified_criteria: u32,
    },
    Contribution {
        from: String,
        /// None if only an artifact was verified.
        output: Option<MobileResultDecisionOutput>,
    },
}

/// A stored decision with its receipt.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileResultDecisionRecord {
    pub revision: u64,
    pub decision: MobileResultDecisionKind,
    pub note: Option<String>,
    pub decided_at: String,
    pub receipt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileResultDecisionResult {
    Results {
        rows: Vec<MobileResultDecisionRow>,
        /// An empty partial page does not mean that there is no result.
        partial: bool,
    },
    View {
        /// None if the host could not show the content.
        content: Option<MobileResultDecisionContent>,
        current: Option<MobileResultDecisionRecord>,
        history: Vec<MobileResultDecisionRecord>,
        /// False if this device may only view results.
        writable: bool,
    },
    /// There is no verified result to decide on.
    Missing,
    Review {
        decision: MobileResultDecisionKind,
        note: Option<String>,
    },
    Applied {
        record: MobileResultDecisionRecord,
        /// The same decision had already been stored.
        replay: bool,
    },
    /// The result or its decision changed. Nothing was stored.
    Conflict {
        /// No verified result is available any more.
        gone: bool,
    },
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileResultDecisionReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileResultDecisionPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileResultDecisionResult>,
    /// Absent if nothing can follow, for example on a read-only result.
    pub review: Option<Arc<MobileResultDecisionReview>>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Only `Load` starts without a review. Any other command consumes the
    /// review of the page before, even if it fails.
    pub async fn result_decision(
        &self,
        command: MobileResultDecisionCommand,
        reviewed: Option<Arc<MobileResultDecisionReview>>,
    ) -> MobileResultDecisionPage {
        #[cfg(feature = "onion")]
        let status = match self.review_result(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileResultDecisionPage {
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
    Rows(Vec<AssistantResultTarget>),
    Opened {
        target: AssistantResultTarget,
        result: AssistantResultReference,
        /// Revision of the newest decision, zero if there is none.
        expected: u64,
    },
    Reviewed {
        change: AssistantResultDecisionChange,
        review: String,
        review_until: Timestamp,
    },
}

#[cfg(feature = "onion")]
impl Bound {
    fn action(
        self,
        command: MobileResultDecisionCommand,
    ) -> Result<AssistantResultDecisionAction, Status> {
        match (self, command) {
            (Self::Rows(targets), MobileResultDecisionCommand::Open { index }) => {
                let target = usize::try_from(index)
                    .ok()
                    .and_then(|index| targets.into_iter().nth(index))
                    .ok_or(Status::RefreshRequired)?;
                Ok(AssistantResultDecisionAction::Inspect { target })
            }
            (
                Self::Opened {
                    target,
                    result,
                    expected,
                },
                MobileResultDecisionCommand::Preview { decision, note },
            ) => Ok(AssistantResultDecisionAction::Preview {
                change: AssistantResultDecisionChange {
                    target,
                    result,
                    expected,
                    decision: decision.into(),
                    note,
                },
            }),
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                MobileResultDecisionCommand::Confirm,
            ) => Ok(AssistantResultDecisionAction::Apply {
                change,
                review,
                review_until,
            }),
            _ => Err(Status::RefreshRequired),
        }
    }
}

/// The history also holds decisions on earlier results, whose revisions go on.
#[cfg(feature = "onion")]
fn newest(current: Option<&AssistantDecisionRecord>, history: &[AssistantDecisionRecord]) -> u64 {
    current
        .into_iter()
        .chain(history)
        .map(|record| record.revision.get())
        .max()
        .unwrap_or(0)
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantResultDecisionResult,
    expires: Timestamp,
    writable: bool,
    previewed: Option<AssistantResultDecisionChange>,
) -> Result<(MobileResultDecisionResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantResultDecisionResult::List { rows, partial } => {
            let shown = MobileResultDecisionResult::Results {
                rows: rows.iter().map(Into::into).collect(),
                partial,
            };
            let targets: Vec<_> = rows.into_iter().map(|row| row.target).collect();
            let next = (!targets.is_empty()).then_some(Bound::Rows(targets));
            (shown, next, expires)
        }
        AssistantResultDecisionResult::View {
            target,
            result,
            current,
            history,
            content,
            ..
        } => {
            let next = writable.then(|| Bound::Opened {
                target,
                result,
                expected: newest(current.as_ref(), &history),
            });
            let shown = MobileResultDecisionResult::View {
                content: content.map(Into::into),
                current: current.map(Into::into),
                history: history.into_iter().map(Into::into).collect(),
                writable,
            };
            (shown, next, expires)
        }
        AssistantResultDecisionResult::Unavailable { .. } => {
            (MobileResultDecisionResult::Missing, None, expires)
        }
        AssistantResultDecisionResult::Review {
            review,
            review_until,
        } => {
            let change = previewed.ok_or(Status::Unavailable)?;
            let shown = MobileResultDecisionResult::Review {
                decision: change.decision.into(),
                note: change.note.clone(),
            };
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
            };
            (shown, Some(next), expires.min(review_until))
        }
        AssistantResultDecisionResult::Applied { record, replay, .. } => (
            MobileResultDecisionResult::Applied {
                record: record.into(),
                replay,
            },
            None,
            expires,
        ),
        AssistantResultDecisionResult::Conflict { result, .. } => (
            MobileResultDecisionResult::Conflict {
                gone: result.is_none(),
            },
            None,
            expires,
        ),
        AssistantResultDecisionResult::Protected {} => {
            (MobileResultDecisionResult::Protected, None, expires)
        }
    })
}

/// The host can still refuse after it stored a decision, so then the outcome
/// is open. The permission read already ended the view of a withdrawn grant,
/// so a refused read never does.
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
    async fn review_result(
        &self,
        command: MobileResultDecisionCommand,
        reviewed: Option<Arc<MobileResultDecisionReview>>,
    ) -> Result<MobileResultDecisionPage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, until, action) = match reviewed {
            None if command == MobileResultDecisionCommand::Load => {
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
                    .contains(&AssistantCapability::ObserveActivity)
                {
                    return Err(Status::Denied);
                }
                let budget = valid_interval(permissions.checked_at, permissions.expires_at)
                    .min(LEASE_MILLIS);
                (
                    permissions.grant_revision,
                    None,
                    started + Duration::from_millis(budget),
                    AssistantResultDecisionAction::List {},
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
                let action = saved.state.action(command)?;
                (saved.grant, Some(saved.sharing), saved.until, action)
            }
            _ => return Err(Status::RefreshRequired),
        };
        let writing = action.writes();
        let previewed = match &action {
            AssistantResultDecisionAction::Preview { change } => Some(change.clone()),
            _ => None,
        };
        let request = AssistantResultDecisionRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let AssistantResultDecisionReply {
            grant_revision,
            sharing_revision: sharing,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = self
            .exchange_result_decision(request, (writing, Some(until)))
            .await
            .map_err(|status| refused(status, writing, sharing_revision.is_some()))?;
        let (result, next, expires) = project(result, expires_at, writable, previewed)?;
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
            Arc::new(MobileResultDecisionReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant: grant_revision,
                    sharing,
                    until,
                    state,
                })),
            })
        });
        Ok(MobileResultDecisionPage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
        })
    }
}

#[cfg(feature = "onion")]
impl From<AssistantResultDecision> for MobileResultDecisionKind {
    fn from(item: AssistantResultDecision) -> Self {
        match item {
            AssistantResultDecision::Accepted => Self::Accepted,
            AssistantResultDecision::Rejected => Self::Rejected,
            AssistantResultDecision::ClarificationRequested => Self::ClarificationRequested,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileResultDecisionKind> for AssistantResultDecision {
    fn from(item: MobileResultDecisionKind) -> Self {
        match item {
            MobileResultDecisionKind::Accepted => Self::Accepted,
            MobileResultDecisionKind::Rejected => Self::Rejected,
            MobileResultDecisionKind::ClarificationRequested => Self::ClarificationRequested,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantCheckOutcome> for MobileResultDecisionOutcome {
    fn from(item: AssistantCheckOutcome) -> Self {
        match item {
            AssistantCheckOutcome::Met => Self::Met,
            AssistantCheckOutcome::NotMet => Self::NotMet,
            AssistantCheckOutcome::Unresolved => Self::Unresolved,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDecidableResult> for MobileResultDecisionRow {
    fn from(item: &AssistantDecidableResult) -> Self {
        Self {
            title: item.title.clone(),
            from: item.from.as_ref().map(|from| from.as_str().to_owned()),
            updated_at: item.updated_at.to_string(),
            decided: !item.requires_owner_acceptance,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantDecisionRecord> for MobileResultDecisionRecord {
    fn from(item: AssistantDecisionRecord) -> Self {
        Self {
            revision: item.revision.get(),
            decision: item.decision.into(),
            note: item.note,
            decided_at: item.decided_at.to_string(),
            receipt: item.receipt.to_string(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantResultContent> for MobileResultDecisionContent {
    fn from(item: AssistantResultContent) -> Self {
        match item {
            AssistantResultContent::Cycle {
                objective,
                criteria,
                verified_criteria,
                ..
            } => Self::Cycle {
                objective,
                criteria,
                verified_criteria: verified_criteria.get(),
            },
            AssistantResultContent::Contribution { from, output } => Self::Contribution {
                from: from.as_str().to_owned(),
                output: output.map(|output| {
                    let output = *output;
                    MobileResultDecisionOutput {
                        findings: output.findings,
                        limitations: output.limitations,
                        open_questions: output.open_questions,
                        checks: output
                            .checks
                            .into_iter()
                            .map(|check| MobileResultDecisionCheck {
                                criterion: check.criterion,
                                outcome: check.outcome.into(),
                                note: check.note,
                            })
                            .collect(),
                    }
                }),
            },
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_types::{ContentDigest, WorkId};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn target() -> AssistantResultTarget {
        AssistantResultTarget::Contribution {
            work: WorkId("private-work".into()),
        }
    }

    fn result() -> AssistantResultReference {
        AssistantResultReference {
            digest: ContentDigest::of(b"result"),
            revision: NonZeroU64::MIN,
        }
    }

    fn record(revision: u64) -> Result<AssistantDecisionRecord, &'static str> {
        Ok(AssistantDecisionRecord {
            revision: NonZeroU64::new(revision).ok_or("revision")?,
            result: result(),
            decision: AssistantResultDecision::Accepted,
            note: None,
            decided_at: Timestamp::UNIX_EPOCH,
            receipt: ContentDigest::of(&revision.to_be_bytes()),
        })
    }

    fn preview() -> MobileResultDecisionCommand {
        MobileResultDecisionCommand::Preview {
            decision: MobileResultDecisionKind::Rejected,
            note: Some("Too short".into()),
        }
    }

    #[test]
    fn each_page_only_permits_its_own_next_step() {
        let open = |index| MobileResultDecisionCommand::Open { index };
        assert!(matches!(
            Bound::Rows(vec![target()]).action(open(0)),
            Ok(AssistantResultDecisionAction::Inspect { .. })
        ));
        for command in [
            open(1),
            open(u32::MAX),
            preview(),
            MobileResultDecisionCommand::Load,
            MobileResultDecisionCommand::Confirm,
        ] {
            assert!(matches!(
                Bound::Rows(vec![target()]).action(command),
                Err(Status::RefreshRequired)
            ));
        }
        let opened = || Bound::Opened {
            target: target(),
            result: result(),
            expected: 3,
        };
        assert!(matches!(
            opened().action(preview()),
            Ok(AssistantResultDecisionAction::Preview { change })
                if change.expected == 3 && change.note.as_deref() == Some("Too short")
        ));
        assert!(matches!(
            opened().action(MobileResultDecisionCommand::Confirm),
            Err(Status::RefreshRequired)
        ));
    }

    #[test]
    fn a_confirmation_repeats_the_reviewed_change() -> TestResult {
        let change = AssistantResultDecisionChange {
            target: target(),
            result: result(),
            expected: 0,
            decision: AssistantResultDecision::Accepted,
            note: None,
        };
        let review = AssistantResultDecisionResult::Review {
            review: "token".into(),
            review_until: Timestamp::UNIX_EPOCH,
        };
        let (shown, next, until) =
            project(review.clone(), Timestamp::MAX, true, Some(change.clone()))
                .map_err(|status| format!("{status:?}"))?;
        assert_eq!(until, Timestamp::UNIX_EPOCH);
        assert_eq!(
            shown,
            MobileResultDecisionResult::Review {
                decision: MobileResultDecisionKind::Accepted,
                note: None,
            }
        );
        let next = next.ok_or("no review")?;
        assert!(matches!(
            next.action(MobileResultDecisionCommand::Confirm),
            Ok(AssistantResultDecisionAction::Apply { change: sent, .. }) if sent == change
        ));
        assert!(project(review, Timestamp::MAX, true, None).is_err());
        Ok(())
    }

    #[test]
    fn a_read_only_or_missing_result_permits_no_decision() -> TestResult {
        let view = |current: Option<AssistantDecisionRecord>, history| {
            AssistantResultDecisionResult::View {
                target: target(),
                result: result(),
                requires_owner_acceptance: current.is_none(),
                current,
                history,
                content: None,
            }
        };
        let next = |result, writable| {
            project(result, Timestamp::MAX, writable, None)
                .map(|(_, next, _)| next)
                .map_err(|status| format!("{status:?}"))
        };
        assert!(next(view(None, Vec::new()), false)?.is_none());
        assert!(matches!(
            next(view(None, Vec::new()), true)?,
            Some(Bound::Opened { expected: 0, .. })
        ));
        // The newest decision can belong to an earlier result.
        assert!(matches!(
            next(view(None, vec![record(4)?]), true)?,
            Some(Bound::Opened { expected: 4, .. })
        ));
        let missing = AssistantResultDecisionResult::Unavailable { target: target() };
        assert!(next(missing, true)?.is_none());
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
        assert_eq!(
            refused(Status::Unavailable, true, true),
            Status::Unavailable
        );
    }
}
