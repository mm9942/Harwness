//! Decisions on finished results. The owner reads one verified result,
//! previews a decision and confirms it. A decision starts, publishes and
//! grants nothing, and it never changes or informs another server. A
//! comparison only reads. The app names a result by its position on one page
//! and never supplies a stored id, a digest, a revision or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::{MobileContributionKind, MobilePersonalUiaVisit, MobilePersonalUiaWorkState};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantCheckOutcome, AssistantComparedResult,
        AssistantContributionResult, AssistantDecidableResult, AssistantDecisionRecord,
        AssistantPermissionsRequest, AssistantResultContent, AssistantResultDecision,
        AssistantResultDecisionAction, AssistantResultDecisionChange, AssistantResultDecisionReply,
        AssistantResultDecisionRequest, AssistantResultDecisionResult, AssistantResultGap,
        AssistantResultReference, AssistantResultTarget,
    },
    harw_types::NodeId,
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
    /// The newest verified results, those without a decision first, also those
    /// from other servers if the host provides them.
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
    /// Puts the opened result next to the other answers to its task.
    Compare,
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
    /// Exactly for a result from another server. Assistants on two servers can
    /// have the same ID.
    #[uniffi(default = None)]
    pub server: Option<String>,
    /// False if this device may not open the result.
    #[uniffi(default = true)]
    pub can_open: bool,
}

/// Why work has no readable result. None of these is an empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileResultDecisionGap {
    /// The host has no such request, or no text for its confirmed result.
    Missing,
    /// The stored text does not match its receipt.
    Damaged,
    /// The other server did not confirm an outcome.
    Unconfirmed,
    /// Not finished yet.
    Open,
    Failed,
    /// Declined or cancelled.
    Cancelled,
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
    /// Statements from another server, which the view names.
    Peer {
        from: String,
        kind: MobileContributionKind,
        state: MobilePersonalUiaWorkState,
        /// The receipt of the other server that this text belongs to.
        receipt: String,
        /// None if the host could not show the text.
        output: Option<MobileResultDecisionOutput>,
    },
}

/// One answer to a task, also if there is no result. Neither text nor a gap
/// means that the text did not fit here. Opening the row shows it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileResultDecisionAnswer {
    pub from: String,
    /// Exactly for an answer from another server.
    pub server: Option<String>,
    /// True for the result that the comparison started from.
    pub asked: bool,
    /// One entry for each criterion in the order of the task. Empty if there
    /// is a gap.
    pub outcomes: Vec<MobileResultDecisionOutcome>,
    pub output: Option<MobileResultDecisionOutput>,
    pub gap: Option<MobileResultDecisionGap>,
    pub can_open: bool,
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
        /// The host answered only the list for older apps, so results from
        /// other servers are not in it.
        #[uniffi(default = false)]
        own_only: bool,
        /// This device may not see results from other servers.
        #[uniffi(default = false)]
        restricted: bool,
    },
    View {
        /// None if the host could not show the content.
        content: Option<MobileResultDecisionContent>,
        current: Option<MobileResultDecisionRecord>,
        history: Vec<MobileResultDecisionRecord>,
        /// False if this device may only view results.
        writable: bool,
        /// Exactly for a result from another server, also without content.
        #[uniffi(default = None)]
        server: Option<String>,
        /// `Compare` can follow.
        #[uniffi(default = false)]
        comparable: bool,
    },
    /// There is no verified result to decide on.
    Missing,
    /// There is no readable result from the other server.
    Unavailable {
        gap: MobileResultDecisionGap,
    },
    /// The answers to one task. Untrusted statements of their authors.
    Comparison {
        /// Criteria of the task in its order.
        criteria: Vec<String>,
        /// Positions of the criteria that one answer met and another did not.
        disagreements: Vec<u32>,
        rows: Vec<MobileResultDecisionAnswer>,
        /// More answers exist, or some could not be read.
        partial: bool,
    },
    /// The opened result has no task to compare.
    Incomparable,
    Review {
        decision: MobileResultDecisionKind,
        note: Option<String>,
        #[uniffi(default = None)]
        server: Option<String>,
    },
    Applied {
        record: MobileResultDecisionRecord,
        /// The same decision had already been stored.
        replay: bool,
        #[uniffi(default = None)]
        server: Option<String>,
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
    /// The host knows results from other servers and comparisons.
    all: bool,
    state: Bound,
}

/// One row that can be opened, with its server.
#[cfg(feature = "onion")]
struct Listed {
    target: AssistantResultTarget,
    server: Option<NodeId>,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
enum Bound {
    /// None for a row that cannot be opened, so that every position stays.
    Rows(Vec<Option<Listed>>),
    Opened {
        target: AssistantResultTarget,
        result: AssistantResultReference,
        /// Revision of the newest decision, zero if there is none.
        expected: u64,
        server: Option<NodeId>,
        comparable: bool,
    },
    Reviewed {
        change: AssistantResultDecisionChange,
        review: String,
        review_until: Timestamp,
        server: Option<NodeId>,
    },
}

#[cfg(feature = "onion")]
impl Bound {
    fn rows(listed: Vec<Option<Listed>>) -> Option<Self> {
        listed
            .iter()
            .any(Option::is_some)
            .then_some(Self::Rows(listed))
    }

    /// The next action with the server of its result, if it is another one.
    fn action(
        self,
        command: MobileResultDecisionCommand,
    ) -> Result<(AssistantResultDecisionAction, Option<NodeId>), Status> {
        match (self, command) {
            (Self::Rows(listed), MobileResultDecisionCommand::Open { index }) => {
                let Listed { target, server } = usize::try_from(index)
                    .ok()
                    .and_then(|index| listed.into_iter().nth(index))
                    .flatten()
                    .ok_or(Status::RefreshRequired)?;
                Ok((AssistantResultDecisionAction::Inspect { target }, server))
            }
            (
                Self::Opened {
                    target,
                    result,
                    expected,
                    server,
                    ..
                },
                MobileResultDecisionCommand::Preview { decision, note },
            ) => Ok((
                AssistantResultDecisionAction::Preview {
                    change: AssistantResultDecisionChange {
                        target,
                        result,
                        expected,
                        decision: decision.into(),
                        note,
                    },
                },
                server,
            )),
            (
                Self::Opened {
                    target,
                    server,
                    comparable: true,
                    ..
                },
                MobileResultDecisionCommand::Compare,
            ) => Ok((AssistantResultDecisionAction::Compare { target }, server)),
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                    server,
                },
                MobileResultDecisionCommand::Confirm,
            ) => Ok((
                AssistantResultDecisionAction::Apply {
                    change,
                    review,
                    review_until,
                },
                server,
            )),
            _ => Err(Status::RefreshRequired),
        }
    }
}

/// What the request asked for, as far as its answer does not repeat it.
#[cfg(feature = "onion")]
struct Asked {
    /// The host knows results from other servers and comparisons.
    all: bool,
    /// The other server of the opened result.
    server: Option<NodeId>,
    comparing: bool,
    previewed: Option<AssistantResultDecisionChange>,
}

/// Only an older host refuses the list with other servers, and it answers
/// like a lost connection.
#[cfg(feature = "onion")]
fn only_older(status: Status, loading: bool) -> bool {
    loading && status == Status::Unavailable
}

/// Criteria that one answer met and another did not. An unresolved one and a
/// gap contradict nothing.
#[cfg(feature = "onion")]
fn disagreements(criteria: usize, rows: &[AssistantComparedResult]) -> Vec<u32> {
    (0..criteria)
        .filter(|index| {
            let said = |outcome: AssistantCheckOutcome| {
                rows.iter()
                    .any(|row| row.outcomes.get(*index) == Some(&outcome))
            };
            said(AssistantCheckOutcome::Met) && said(AssistantCheckOutcome::NotMet)
        })
        .filter_map(|index| u32::try_from(index).ok())
        .collect()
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
    asked: Asked,
) -> Result<(MobileResultDecisionResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantResultDecisionResult::List { rows, partial } => {
            // The host names no other server for a read-only device.
            let can_open = |row: &AssistantDecidableResult| writable || row.target.in_first_view();
            let shown = MobileResultDecisionResult::Results {
                rows: rows
                    .iter()
                    .map(|row| MobileResultDecisionRow {
                        can_open: can_open(row),
                        ..row.into()
                    })
                    .collect(),
                partial,
                own_only: !asked.all,
                restricted: asked.all && !writable,
            };
            let listed = rows
                .into_iter()
                .map(|row| {
                    can_open(&row).then_some(Listed {
                        target: row.target,
                        server: row.server,
                    })
                })
                .collect();
            (shown, Bound::rows(listed), expires)
        }
        AssistantResultDecisionResult::View {
            target,
            result,
            current,
            history,
            content,
            ..
        } => {
            // The host leaves out content that does not fit.
            let server = match &content {
                Some(AssistantResultContent::Peer { server, .. }) => Some(server.clone()),
                _ => asked.server,
            };
            let comparable =
                writable && asked.all && !matches!(target, AssistantResultTarget::Cycle { .. });
            let next = writable.then(|| Bound::Opened {
                target,
                result,
                expected: newest(current.as_ref(), &history),
                server: server.clone(),
                comparable,
            });
            let shown = MobileResultDecisionResult::View {
                content: content.map(Into::into),
                current: current.map(Into::into),
                history: history.into_iter().map(Into::into).collect(),
                writable,
                server: server.map(|server| server.0),
                comparable,
            };
            (shown, next, expires)
        }
        AssistantResultDecisionResult::Unavailable { reason, .. } => {
            let shown = match reason {
                Some(gap) => MobileResultDecisionResult::Unavailable { gap: gap.into() },
                None if asked.comparing => MobileResultDecisionResult::Incomparable,
                None => MobileResultDecisionResult::Missing,
            };
            (shown, None, expires)
        }
        AssistantResultDecisionResult::Compared {
            target,
            criteria,
            rows,
            partial,
        } => {
            let disagreements = disagreements(criteria.len(), &rows);
            let mut listed = Vec::with_capacity(rows.len());
            let mut answers = Vec::with_capacity(rows.len());
            for row in rows {
                let can_open = writable && row.gap.is_none();
                answers.push(MobileResultDecisionAnswer {
                    from: row.from.as_str().to_owned(),
                    server: row.server.as_ref().map(|server| server.0.clone()),
                    asked: row.target == target,
                    outcomes: row.outcomes.into_iter().map(Into::into).collect(),
                    output: row.untrusted_output.map(|output| (*output).into()),
                    gap: row.gap.map(Into::into),
                    can_open,
                });
                listed.push(can_open.then_some(Listed {
                    target: row.target,
                    server: row.server,
                }));
            }
            let shown = MobileResultDecisionResult::Comparison {
                criteria,
                disagreements,
                rows: answers,
                partial,
            };
            (shown, Bound::rows(listed), expires)
        }
        AssistantResultDecisionResult::Review {
            review,
            review_until,
        } => {
            let change = asked.previewed.ok_or(Status::Unavailable)?;
            let shown = MobileResultDecisionResult::Review {
                decision: change.decision.into(),
                note: change.note.clone(),
                server: asked.server.as_ref().map(|server| server.0.clone()),
            };
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
                server: asked.server,
            };
            (shown, Some(next), expires.min(review_until))
        }
        AssistantResultDecisionResult::Applied { record, replay, .. } => (
            MobileResultDecisionResult::Applied {
                record: record.into(),
                replay,
                server: asked.server.map(|server| server.0),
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
        // The app counts from here as well, so a second read below adds no time.
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let loading = command == MobileResultDecisionCommand::Load;
        let (grant_revision, sharing_revision, until, all, (action, server)) = match reviewed {
            None if loading => {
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
                    true,
                    (AssistantResultDecisionAction::ListAll {}, None),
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
                let step = saved.state.action(command)?;
                (
                    saved.grant,
                    Some(saved.sharing),
                    saved.until,
                    saved.all,
                    step,
                )
            }
            _ => return Err(Status::RefreshRequired),
        };
        let writing = action.writes();
        let mut asked = Asked {
            all,
            server,
            comparing: matches!(action, AssistantResultDecisionAction::Compare { .. }),
            previewed: match &action {
                AssistantResultDecisionAction::Preview { change } => Some(change.clone()),
                _ => None,
            },
        };
        let request = |action| AssistantResultDecisionRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        let first = request(action);
        first.validate().map_err(|_| Status::Denied)?;
        let operation = (writing, Some(until));
        let answer = match self.exchange_result_decision(first, operation).await {
            // Asked again once. Neither read changes anything there.
            Err(status) if only_older(status, loading) => {
                asked.all = false;
                let older = request(AssistantResultDecisionAction::List {});
                self.exchange_result_decision(older, operation).await
            }
            answer => answer,
        };
        let AssistantResultDecisionReply {
            grant_revision,
            sharing_revision: sharing,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = answer.map_err(|status| refused(status, writing, sharing_revision.is_some()))?;
        let all = asked.all;
        let (result, next, expires) = project(result, expires_at, writable, asked)?;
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
                    all,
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
impl From<AssistantResultGap> for MobileResultDecisionGap {
    fn from(item: AssistantResultGap) -> Self {
        match item {
            AssistantResultGap::Missing => Self::Missing,
            AssistantResultGap::Damaged => Self::Damaged,
            AssistantResultGap::Unconfirmed => Self::Unconfirmed,
            AssistantResultGap::Open => Self::Open,
            AssistantResultGap::Failed => Self::Failed,
            AssistantResultGap::Cancelled => Self::Cancelled,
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
            server: item.server.as_ref().map(|server| server.0.clone()),
            can_open: item.target.in_first_view(),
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
impl From<AssistantContributionResult> for MobileResultDecisionOutput {
    fn from(item: AssistantContributionResult) -> Self {
        Self {
            findings: item.findings,
            limitations: item.limitations,
            open_questions: item.open_questions,
            checks: item
                .checks
                .into_iter()
                .map(|check| MobileResultDecisionCheck {
                    criterion: check.criterion,
                    outcome: check.outcome.into(),
                    note: check.note,
                })
                .collect(),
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
                output: output.map(|output| (*output).into()),
            },
            // The view names the server, also if this content is left out.
            AssistantResultContent::Peer {
                from,
                work_kind,
                state,
                receipt,
                untrusted_output,
                ..
            } => Self::Peer {
                from: from.as_str().to_owned(),
                kind: work_kind.into(),
                state: state.into(),
                receipt: receipt.to_string(),
                output: untrusted_output.map(|output| (*output).into()),
            },
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{AssistantContributionKind, AssistantInstanceId, AssistantWorkState};
    use harw_types::{ContentDigest, WorkId};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn target() -> AssistantResultTarget {
        AssistantResultTarget::Contribution {
            work: WorkId("private-work".into()),
        }
    }

    fn cycle() -> AssistantResultTarget {
        AssistantResultTarget::Cycle {
            trigger: WorkId("daily".into()),
            work: WorkId("work:1".into()),
        }
    }

    fn peer() -> AssistantResultTarget {
        AssistantResultTarget::Peer {
            work: WorkId("work:1".into()),
        }
    }

    fn server() -> Option<NodeId> {
        Some(NodeId("server-b".into()))
    }

    fn row(target: AssistantResultTarget, server: Option<NodeId>) -> AssistantDecidableResult {
        AssistantDecidableResult {
            target,
            title: None,
            from: None,
            server,
            updated_at: Timestamp::UNIX_EPOCH,
            requires_owner_acceptance: true,
        }
    }

    fn view(
        target: AssistantResultTarget,
        content: Option<AssistantResultContent>,
    ) -> AssistantResultDecisionResult {
        AssistantResultDecisionResult::View {
            target,
            result: result(),
            requires_owner_acceptance: true,
            current: None,
            history: Vec::new(),
            content,
        }
    }

    fn asked() -> Asked {
        Asked {
            all: true,
            server: None,
            comparing: false,
            previewed: None,
        }
    }

    fn show(
        result: AssistantResultDecisionResult,
        writable: bool,
        asked: Asked,
    ) -> Result<(MobileResultDecisionResult, Option<Bound>), String> {
        project(result, Timestamp::MAX, writable, asked)
            .map(|(shown, next, _)| (shown, next))
            .map_err(|status| format!("{status:?}"))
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
        let rows = || {
            Bound::Rows(vec![Some(Listed {
                target: target(),
                server: None,
            })])
        };
        assert!(matches!(
            rows().action(open(0)),
            Ok((AssistantResultDecisionAction::Inspect { .. }, None))
        ));
        for command in [
            open(1),
            open(u32::MAX),
            preview(),
            MobileResultDecisionCommand::Load,
            MobileResultDecisionCommand::Confirm,
            MobileResultDecisionCommand::Compare,
        ] {
            assert!(matches!(
                rows().action(command),
                Err(Status::RefreshRequired)
            ));
        }
        let opened = || Bound::Opened {
            target: target(),
            result: result(),
            expected: 3,
            server: None,
            comparable: false,
        };
        assert!(matches!(
            opened().action(preview()),
            Ok((AssistantResultDecisionAction::Preview { change }, None))
                if change.expected == 3 && change.note.as_deref() == Some("Too short")
        ));
        for command in [
            MobileResultDecisionCommand::Confirm,
            MobileResultDecisionCommand::Compare,
        ] {
            assert!(matches!(
                opened().action(command),
                Err(Status::RefreshRequired)
            ));
        }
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
        let previewed = Asked {
            previewed: Some(change.clone()),
            ..asked()
        };
        let (shown, next, until) = project(review.clone(), Timestamp::MAX, true, previewed)
            .map_err(|status| format!("{status:?}"))?;
        assert_eq!(until, Timestamp::UNIX_EPOCH);
        assert_eq!(
            shown,
            MobileResultDecisionResult::Review {
                decision: MobileResultDecisionKind::Accepted,
                note: None,
                server: None,
            }
        );
        let next = next.ok_or("no review")?;
        assert!(matches!(
            next.action(MobileResultDecisionCommand::Confirm),
            Ok((AssistantResultDecisionAction::Apply { change: sent, .. }, None)) if sent == change
        ));
        assert!(project(review, Timestamp::MAX, true, asked()).is_err());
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
        let next = |result, writable| show(result, writable, asked()).map(|(_, next)| next);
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
        let missing = AssistantResultDecisionResult::Unavailable {
            target: target(),
            reason: None,
        };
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

    #[test]
    fn a_result_from_another_server_keeps_its_server() -> TestResult {
        let list = AssistantResultDecisionResult::List {
            rows: vec![row(target(), None), row(peer(), server())],
            partial: false,
        };
        let (shown, next) = show(list, true, asked())?;
        let MobileResultDecisionResult::Results {
            rows,
            own_only: false,
            restricted: false,
            ..
        } = shown
        else {
            return Err("list".into());
        };
        assert_eq!(rows[0].server, None);
        assert_eq!(rows[1].server.as_deref(), Some("server-b"));
        assert!(rows.iter().all(|row| row.can_open));
        let (action, found) = next
            .ok_or("rows")?
            .action(MobileResultDecisionCommand::Open { index: 1 })
            .map_err(|status| format!("{status:?}"))?;
        assert!(matches!(
            action,
            AssistantResultDecisionAction::Inspect { target } if target == peer()
        ));
        assert!(found == server());

        let content = AssistantResultContent::Peer {
            from: AssistantInstanceId::parse("two")?,
            server: NodeId("server-b".into()),
            work_kind: AssistantContributionKind::Review,
            state: AssistantWorkState::Completed,
            receipt: ContentDigest::of(b"receipt"),
            untrusted_output: None,
        };
        let expected = MobileResultDecisionContent::Peer {
            from: "two".into(),
            kind: MobileContributionKind::Review,
            state: MobilePersonalUiaWorkState::Completed,
            receipt: ContentDigest::of(b"receipt").to_string(),
            output: None,
        };
        // The host can leave the content out, but not the server.
        for (content, expected) in [(Some(content), Some(expected)), (None, None)] {
            let opened = Asked {
                server: found.clone(),
                ..asked()
            };
            let (shown, next) = show(view(peer(), content), true, opened)?;
            let MobileResultDecisionResult::View {
                content: shown,
                server: named,
                comparable: true,
                ..
            } = shown
            else {
                return Err("view".into());
            };
            assert_eq!(shown, expected);
            assert_eq!(named.as_deref(), Some("server-b"));
            let (action, found) = next
                .ok_or("opened")?
                .action(preview())
                .map_err(|status| format!("{status:?}"))?;
            assert!(found == server());
            let AssistantResultDecisionAction::Preview { change } = action else {
                return Err("preview".into());
            };
            let review = AssistantResultDecisionResult::Review {
                review: "token".into(),
                review_until: Timestamp::UNIX_EPOCH,
            };
            let previewed = Asked {
                server: found,
                previewed: Some(change),
                ..asked()
            };
            let (shown, next) = show(review, true, previewed)?;
            assert!(matches!(
                shown,
                MobileResultDecisionResult::Review { server: Some(named), .. }
                    if named == "server-b"
            ));
            let (_, found) = next
                .ok_or("reviewed")?
                .action(MobileResultDecisionCommand::Confirm)
                .map_err(|status| format!("{status:?}"))?;
            assert!(found == server());
            let applied = AssistantResultDecisionResult::Applied {
                record: record(1)?,
                current_revision: NonZeroU64::MIN,
                replay: false,
            };
            let confirmed = Asked {
                server: found,
                ..asked()
            };
            let (shown, next) = show(applied, true, confirmed)?;
            assert!(matches!(
                shown,
                MobileResultDecisionResult::Applied { server: Some(named), .. }
                    if named == "server-b"
            ));
            assert!(next.is_none());
        }
        Ok(())
    }

    #[test]
    fn a_read_only_device_opens_only_local_results() -> TestResult {
        let list = || AssistantResultDecisionResult::List {
            rows: vec![row(peer(), server()), row(cycle(), None)],
            partial: true,
        };
        let bound = || -> Result<Bound, String> {
            show(list(), false, asked())?
                .1
                .ok_or_else(|| "rows".to_owned())
        };
        let (shown, _) = show(list(), false, asked())?;
        let MobileResultDecisionResult::Results {
            rows,
            partial: true,
            own_only: false,
            restricted: true,
        } = shown
        else {
            return Err("list".into());
        };
        assert!(!rows[0].can_open && rows[1].can_open);
        assert!(matches!(
            bound()?.action(MobileResultDecisionCommand::Open { index: 0 }),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            bound()?.action(MobileResultDecisionCommand::Open { index: 1 }),
            Ok((AssistantResultDecisionAction::Inspect { target }, None)) if target == cycle()
        ));
        let peers = AssistantResultDecisionResult::List {
            rows: vec![row(peer(), server())],
            partial: true,
        };
        assert!(show(peers, false, asked())?.1.is_none());
        Ok(())
    }

    #[test]
    fn an_older_host_names_no_other_server_and_compares_nothing() -> TestResult {
        let older = || Asked {
            all: false,
            ..asked()
        };
        let list = AssistantResultDecisionResult::List {
            rows: Vec::new(),
            partial: false,
        };
        for writable in [true, false] {
            assert_eq!(
                show(list.clone(), writable, older())?.0,
                MobileResultDecisionResult::Results {
                    rows: Vec::new(),
                    partial: false,
                    own_only: true,
                    restricted: false,
                }
            );
        }
        let (shown, next) = show(view(target(), None), true, older())?;
        assert!(matches!(
            shown,
            MobileResultDecisionResult::View {
                comparable: false,
                ..
            }
        ));
        assert!(matches!(
            next.ok_or("opened")?
                .action(MobileResultDecisionCommand::Compare),
            Err(Status::RefreshRequired)
        ));
        Ok(())
    }

    #[test]
    fn only_an_opened_contribution_can_be_compared() -> TestResult {
        for (target, writable, comparable) in [
            (target(), true, true),
            (peer(), true, true),
            (cycle(), true, false),
            (target(), false, false),
            (peer(), false, false),
        ] {
            let (shown, next) = show(view(target.clone(), None), writable, asked())?;
            assert!(matches!(
                shown,
                MobileResultDecisionResult::View { comparable: found, .. } if found == comparable
            ));
            assert_eq!(next.is_some(), writable);
            let Some(next) = next else { continue };
            let action = next.action(MobileResultDecisionCommand::Compare);
            if comparable {
                assert!(matches!(
                    action,
                    Ok((AssistantResultDecisionAction::Compare { target: sent }, _))
                        if sent == target
                ));
            } else {
                assert!(matches!(action, Err(Status::RefreshRequired)));
            }
        }
        Ok(())
    }

    #[test]
    fn every_gap_stays_distinct_and_permits_no_next_step() -> TestResult {
        use AssistantResultGap as Gap;
        use MobileResultDecisionGap as Shown;
        for comparing in [false, true] {
            let answer = |reason| {
                show(
                    AssistantResultDecisionResult::Unavailable {
                        target: peer(),
                        reason,
                    },
                    true,
                    Asked {
                        comparing,
                        ..asked()
                    },
                )
            };
            for (reason, gap) in [
                (Gap::Missing, Shown::Missing),
                (Gap::Damaged, Shown::Damaged),
                (Gap::Unconfirmed, Shown::Unconfirmed),
                (Gap::Open, Shown::Open),
                (Gap::Failed, Shown::Failed),
                (Gap::Cancelled, Shown::Cancelled),
            ] {
                let (shown, next) = answer(Some(reason))?;
                assert_eq!(shown, MobileResultDecisionResult::Unavailable { gap });
                assert!(next.is_none());
            }
            let (shown, next) = answer(None)?;
            assert_eq!(
                shown,
                if comparing {
                    MobileResultDecisionResult::Incomparable
                } else {
                    MobileResultDecisionResult::Missing
                }
            );
            assert!(next.is_none());
        }
        Ok(())
    }

    #[test]
    fn a_comparison_keeps_differences_gaps_and_positions() -> TestResult {
        use AssistantCheckOutcome::{Met, NotMet, Unresolved};
        let from = AssistantInstanceId::parse("two")?;
        let answer = |target, server, outcomes, gap| AssistantComparedResult {
            target,
            from: from.clone(),
            server,
            outcomes,
            untrusted_output: None,
            gap,
        };
        let other = AssistantResultTarget::Contribution {
            work: WorkId("work:2".into()),
        };
        let compared = |writable| {
            show(
                AssistantResultDecisionResult::Compared {
                    target: target(),
                    criteria: vec!["One".into(), "Two".into(), "Three".into()],
                    rows: vec![
                        answer(
                            peer(),
                            server(),
                            Vec::new(),
                            Some(AssistantResultGap::Failed),
                        ),
                        answer(target(), None, vec![Met, Met, Met], None),
                        answer(other.clone(), None, vec![Met, NotMet, Unresolved], None),
                    ],
                    partial: true,
                },
                writable,
                Asked {
                    comparing: true,
                    ..asked()
                },
            )
        };
        let (shown, _) = compared(true)?;
        let MobileResultDecisionResult::Comparison {
            criteria,
            disagreements,
            rows,
            partial: true,
        } = shown
        else {
            return Err("comparison".into());
        };
        assert_eq!(criteria.len(), 3);
        assert_eq!(disagreements, [1]);
        assert_eq!(rows[0].gap, Some(MobileResultDecisionGap::Failed));
        assert_eq!(rows[0].server.as_deref(), Some("server-b"));
        assert!(rows[0].outcomes.is_empty() && !rows[0].can_open && !rows[0].asked);
        // Neither text nor a gap is still a result.
        assert!(rows[1].asked && rows[1].can_open && rows[1].gap.is_none());
        assert!(!rows[2].asked && rows[2].can_open && rows[2].output.is_none());
        assert_eq!(rows[2].outcomes.len(), 3);
        let open = |index| -> Result<_, String> {
            let next = compared(true)?.1.ok_or("rows")?;
            Ok(next.action(MobileResultDecisionCommand::Open { index }))
        };
        for index in [0, 3] {
            assert!(matches!(open(index)?, Err(Status::RefreshRequired)));
        }
        assert!(matches!(
            open(1)?,
            Ok((AssistantResultDecisionAction::Inspect { target: sent }, None)) if sent == target()
        ));
        assert!(matches!(
            open(2)?,
            Ok((AssistantResultDecisionAction::Inspect { target: sent }, None)) if sent == other
        ));
        assert!(compared(false)?.1.is_none());
        Ok(())
    }

    #[test]
    fn only_a_refused_first_list_is_asked_again() {
        assert!(only_older(Status::Unavailable, true));
        assert!(!only_older(Status::Unavailable, false));
        for status in [
            Status::Denied,
            Status::Unsupported,
            Status::Revoked,
            Status::Busy,
            Status::RefreshRequired,
            Status::Unconfirmed,
        ] {
            assert!(!only_older(status, true), "{status:?}");
            assert!(!only_older(status, false), "{status:?}");
        }
    }
}
