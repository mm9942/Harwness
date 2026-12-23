//! Protection state of the server: which security findings the selected
//! assistant accompanies and with which duties. New terms and new duties are
//! two separate changes, each with its own host preview and confirmation. The
//! app names rows by position on one page. It never supplies a stored id, a
//! revision or a review token.
//!
//! The owner can also ask for work on one finding of an assignment. That has
//! its own preview and confirmation. After a lost answer only the owner asks
//! again, with exactly the confirmed values, which never begins the work twice.
//! Nothing here isolates, freezes, answers or signs.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantDefenseAction, AssistantDefenseAssignment, AssistantDefenseChange,
        AssistantDefenseChoices, AssistantDefenseContact, AssistantDefenseDuty,
        AssistantDefenseEvidence, AssistantDefensePolicy, AssistantDefenseProcessor,
        AssistantDefenseReply, AssistantDefenseRequest, AssistantDefenseResult,
        AssistantDefenseScope, AssistantDefenseView, AssistantDefenseWork,
        AssistantDefenseWorkKind, AssistantDefenseWorkState, AssistantHumanAction,
        AssistantInstanceId, AssistantPermissionsRequest, AssistantQuietHours,
    },
    harw_types::ImpactSeverity,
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
/// How long the state of confirmed work can be asked for, like the host's wait
/// for the limits of the assignment.
#[cfg(feature = "onion")]
const WORK_CHECK_MILLIS: u64 = 15 * 60 * 1_000;

/// Always false. This page lives under Settings and DoD, opens its own visit
/// and has to explain a missing function. The visit holds no local proof that
/// the host offers it, so the conversation never lists it.
pub(super) fn available(_: &MobilePersonalUiaVisit) -> bool {
    false
}

/// Separately granted assistance. Observation needs no duty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseDuty {
    Orient,
    Recommend,
    Analyze,
    Recover,
    Learn,
    Notify,
    Correlate,
    Diagnose,
    ChatEvidence,
    Custody,
}

/// Actions that always stay with a human. Display only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseHumanAction {
    AnswerTickets,
    Enforce,
    Sign,
}

/// Lowest severity of an optional message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseSeverity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

/// What a preserved snapshot may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseEvidence {
    FindingRecord,
    DefenseAudit,
}

/// How far requested work is. It never tells what came out of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseWorkState {
    /// Waits for the limits of the assignment, at most for a short time.
    Queued,
    Running,
    /// Ended. The result is part of the finding.
    Done,
    /// It certainly did not begin.
    NotStarted,
    /// The assignment, its duty or the finding does not allow it any more.
    Refused,
    /// Begun without a known end. It is never repeated by itself.
    Unknown,
}

/// Work that the owner can ask for. None of it changes a target.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseWorkKind {
    Assess,
    Recommend,
    Analyze,
    Collect {
        evidence: MobileDefenseEvidence,
    },
    /// By another assistant of the owner, without the first opinion.
    SecondReview {
        /// Instance of the other assistant.
        reviewer: String,
        max_tokens: u32,
        wall_secs: u32,
    },
}

/// One finding exactly as the security page shows it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseFinding {
    pub finding_id: String,
    pub sentinel: String,
    pub sequence: u64,
    pub record_digest: String,
    pub rule: String,
    /// Grant under which the page showed it as assigned.
    pub grant_revision: u64,
}

/// Requested work for display.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseWork {
    /// Start of the id of the assignment.
    pub reference: String,
    pub finding: MobileDefenseFinding,
    pub kind: MobileDefenseWorkKind,
}

/// Local minutes after midnight. The window may span midnight.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseQuiet {
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
}

/// Limits of an assignment. Mandatory alerts do not depend on them.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseLimits {
    pub cadence_secs: u32,
    pub max_runs: u16,
    /// Zero permits no model call at all.
    pub max_tokens: u32,
    pub concurrency: u8,
    pub quiet: Option<MobileDefenseQuiet>,
    pub min_interval_secs: u32,
    pub severity_floor: MobileDefenseSeverity,
    /// None keeps the retention of the host.
    pub retain_secs: Option<u32>,
}

/// Names offered by the host. An empty source list means every source.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseScope {
    pub rules: Vec<String>,
    pub classes: Vec<String>,
    pub sources: Vec<String>,
}

/// An approved model route and the place where the redacted summary goes.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseProcessor {
    pub route: String,
    pub model: String,
    pub destination: String,
}

/// Requested terms of a new or replaced assignment.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseTerms {
    pub scope: MobileDefenseScope,
    pub limits: MobileDefenseLimits,
    /// Position in the shown processors. None is local handling without any
    /// model.
    pub processor: Option<u32>,
    /// None is until revoked.
    pub lifetime_secs: Option<u32>,
}

/// The duties that are effective on the host.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseGrant {
    /// An empty list is pure observation.
    pub duties: Vec<MobileDefenseDuty>,
    /// None is until revoked.
    pub expires_at: Option<String>,
    /// For matching a finding only.
    #[uniffi(default = None)]
    pub revision: Option<u64>,
}

/// One current assignment of the selected assistant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseAssignment {
    /// Start of the id, for comparison and display only.
    pub reference: String,
    pub revision: u64,
    pub scope: MobileDefenseScope,
    /// None for an older assignment without stored limits.
    pub limits: Option<MobileDefenseLimits>,
    /// None is local handling without any model.
    pub processor: Option<MobileDefenseProcessor>,
    /// None is until revoked.
    pub expires_at: Option<String>,
    /// None gives the assistant no right on these findings.
    pub grant: Option<MobileDefenseGrant>,
}

/// Every position refers to the page of the passed review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseCommand {
    Inspect,
    /// New terms, which grant nothing and end all earlier duties.
    PreviewAssign {
        replace: Option<u32>,
        terms: MobileDefenseTerms,
    },
    /// Replaces all duties of one assignment.
    PreviewGrant {
        index: u32,
        duties: Vec<MobileDefenseDuty>,
        /// None is as long as the assignment.
        lifetime_secs: Option<u32>,
    },
    PreviewRevoke {
        index: u32,
    },
    PreviewUnassign {
        index: u32,
    },
    /// Prepares one kind of work on one finding of an assignment.
    PreviewWork {
        index: u32,
        finding: MobileDefenseFinding,
        kind: MobileDefenseWorkKind,
    },
    /// Sends exactly the previewed change or work once.
    Confirm,
    /// Asks for the state of work that was already confirmed. It repeats the
    /// exact confirmation, which can never begin the work a second time.
    CheckWork,
}

/// Exactly what the host has reviewed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseChange {
    Assign {
        replaces: Option<String>,
        scope: MobileDefenseScope,
        limits: MobileDefenseLimits,
        processor: Option<MobileDefenseProcessor>,
        /// None is until revoked.
        expires_at: Option<String>,
    },
    Grant {
        reference: String,
        duties: Vec<MobileDefenseDuty>,
        /// None is until revoked.
        expires_at: Option<String>,
    },
    Revoke {
        reference: String,
    },
    Unassign {
        reference: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseResult {
    View {
        assignments: Vec<MobileDefenseAssignment>,
        rules: Vec<String>,
        classes: Vec<String>,
        sources: Vec<String>,
        /// Empty if only local handling is available.
        processors: Vec<MobileDefenseProcessor>,
        human_only: Vec<MobileDefenseHumanAction>,
        /// False if this device may only view the assignments.
        writable: bool,
    },
    Review {
        change: MobileDefenseChange,
    },
    Applied {
        /// None after the end of an assignment.
        assignment: Option<MobileDefenseAssignment>,
        /// The same confirmation had already been stored.
        replay: bool,
    },
    /// Another assistant of this owner already covers part of the findings.
    Overlap {
        display_name: String,
    },
    /// The work exactly as it would be confirmed.
    WorkReview {
        work: MobileDefenseWork,
    },
    /// Confirmed work, or the same work that was already open.
    Work {
        work: MobileDefenseWork,
        state: MobileDefenseWorkState,
    },
    Conflict,
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileDefenseReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileDefensePage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileDefenseResult>,
    /// Absent if nothing can follow, for example on a read-only page. Without a
    /// result the answer to confirmed work was lost, and only `CheckWork` can
    /// follow.
    pub review: Option<Arc<MobileDefenseReview>>,
    /// Device grant behind this answer. For comparison only, never for display.
    #[uniffi(default = None)]
    pub grant_revision: Option<u64>,
    /// Sharing behind this answer. A draft ends if either revision changed.
    #[uniffi(default = None)]
    pub sharing_revision: Option<u64>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Only `Inspect` starts without a review. Any other command, `CheckWork`
    /// included, consumes the review of the page before, even if it fails.
    pub async fn defense_assignment(
        &self,
        command: MobileDefenseCommand,
        reviewed: Option<Arc<MobileDefenseReview>>,
    ) -> MobileDefensePage {
        #[cfg(feature = "onion")]
        let status = match self.review_defense(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileDefensePage {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
            grant_revision: None,
            sharing_revision: None,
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
enum Bound {
    View(Box<Shown>),
    Reviewed(Box<Reviewed>),
    Work(Box<Order>),
}

#[cfg(feature = "onion")]
struct Shown {
    checked: Timestamp,
    assignments: Vec<AssistantDefenseAssignment>,
    choices: AssistantDefenseChoices,
}

#[cfg(feature = "onion")]
struct Reviewed {
    change: AssistantDefenseChange,
    review: String,
    review_until: Timestamp,
}

/// Reviewed work. Everything sent for it repeats these exact values.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Order {
    work: AssistantDefenseWork,
    shown: MobileDefenseWork,
    review: String,
    review_until: Timestamp,
    /// Confirmed at least once, whatever became of the answer.
    sent: bool,
}

#[cfg(feature = "onion")]
type Preview = (AssistantDefenseChange, MobileDefenseChange);

/// What an answer belongs to.
#[cfg(feature = "onion")]
enum Prepared {
    Change(Box<Preview>),
    Work(Box<(AssistantDefenseWork, MobileDefenseWork)>),
    Order {
        order: Box<Order>,
        /// It was already sent before.
        again: bool,
    },
}

#[cfg(feature = "onion")]
impl Bound {
    /// The next host action, with what its answer belongs to.
    fn action(
        self,
        command: MobileDefenseCommand,
    ) -> Result<(AssistantDefenseAction, Option<Prepared>), Status> {
        match self {
            Self::View(shown) => {
                if let MobileDefenseCommand::PreviewWork {
                    index,
                    finding,
                    kind,
                } = command
                {
                    let prepared = shown.work(index, finding, kind)?;
                    let work = prepared.0.clone();
                    return Ok((
                        AssistantDefenseAction::Ask { work },
                        Some(Prepared::Work(Box::new(prepared))),
                    ));
                }
                let preview = shown.change(command)?;
                let change = preview.0.clone();
                Ok((
                    AssistantDefenseAction::Preview { change },
                    Some(Prepared::Change(Box::new(preview))),
                ))
            }
            Self::Reviewed(reviewed) if command == MobileDefenseCommand::Confirm => {
                let Reviewed {
                    change,
                    review,
                    review_until,
                } = *reviewed;
                let action = AssistantDefenseAction::Apply {
                    change,
                    review,
                    review_until,
                };
                Ok((action, None))
            }
            Self::Reviewed(_) => Err(Status::RefreshRequired),
            Self::Work(mut order) => {
                let again = order.sent;
                let expected = if again {
                    MobileDefenseCommand::CheckWork
                } else {
                    MobileDefenseCommand::Confirm
                };
                if command != expected {
                    return Err(Status::RefreshRequired);
                }
                order.sent = true;
                let action = AssistantDefenseAction::Start {
                    work: order.work.clone(),
                    review: order.review.clone(),
                    review_until: order.review_until,
                };
                Ok((action, Some(Prepared::Order { order, again })))
            }
        }
    }
}

/// Whole seconds after the host's own check. The host refuses any other end.
#[cfg(feature = "onion")]
fn end(checked: Timestamp, lifetime_secs: u32) -> Result<Timestamp, Status> {
    if lifetime_secs == 0 {
        return Err(Status::Denied);
    }
    checked
        .as_second()
        .checked_add(i64::from(lifetime_secs))
        .and_then(|second| Timestamp::from_second(second).ok())
        .ok_or(Status::Denied)
}

/// `Timestamp::MAX` is reserved for an end by revocation only.
#[cfg(feature = "onion")]
fn shown_end(end: Timestamp) -> Option<String> {
    (end != Timestamp::MAX).then(|| end.to_string())
}

#[cfg(feature = "onion")]
fn reference(id: &str) -> String {
    id.chars().take(12).collect()
}

/// These duties need stored limits, which an older assignment lacks.
#[cfg(feature = "onion")]
fn needs_limits(duty: MobileDefenseDuty) -> bool {
    match duty {
        MobileDefenseDuty::Notify
        | MobileDefenseDuty::Correlate
        | MobileDefenseDuty::Diagnose
        | MobileDefenseDuty::ChatEvidence
        | MobileDefenseDuty::Custody => true,
        MobileDefenseDuty::Orient
        | MobileDefenseDuty::Recommend
        | MobileDefenseDuty::Analyze
        | MobileDefenseDuty::Recover
        | MobileDefenseDuty::Learn => false,
    }
}

#[cfg(feature = "onion")]
impl Shown {
    fn row(&self, index: u32) -> Result<&AssistantDefenseAssignment, Status> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.assignments.get(index))
            .ok_or(Status::RefreshRequired)
    }

    /// A name counts if the host offers it now or the replaced row has it.
    fn offers(&self, scope: &AssistantDefenseScope, old: Option<&AssistantDefenseScope>) -> bool {
        let known = |rows: &[String], offered: &[String], kept: Option<&Vec<String>>| {
            rows.iter()
                .all(|row| offered.contains(row) || kept.is_some_and(|kept| kept.contains(row)))
        };
        scope.valid()
            && known(&scope.rules, &self.choices.rules, old.map(|old| &old.rules))
            && known(
                &scope.classes,
                &self.choices.classes,
                old.map(|old| &old.classes),
            )
            && known(
                &scope.sources,
                &self.choices.sources,
                old.map(|old| &old.sources),
            )
    }

    fn change(&self, command: MobileDefenseCommand) -> Result<Preview, Status> {
        match command {
            MobileDefenseCommand::PreviewAssign { replace, terms } => {
                let row = replace.map(|index| self.row(index)).transpose()?;
                self.assign(row, terms)
            }
            MobileDefenseCommand::PreviewGrant {
                index,
                duties,
                lifetime_secs,
            } => self.grant(self.row(index)?, duties, lifetime_secs),
            MobileDefenseCommand::PreviewRevoke { index } => {
                let row = self.row(index)?;
                if row.grant.is_none() {
                    return Err(Status::Denied);
                }
                Ok((
                    AssistantDefenseChange::Revoke {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                    },
                    MobileDefenseChange::Revoke {
                        reference: reference(&row.id),
                    },
                ))
            }
            MobileDefenseCommand::PreviewUnassign { index } => {
                let row = self.row(index)?;
                Ok((
                    AssistantDefenseChange::Unassign {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                    },
                    MobileDefenseChange::Unassign {
                        reference: reference(&row.id),
                    },
                ))
            }
            MobileDefenseCommand::Inspect
            | MobileDefenseCommand::PreviewWork { .. }
            | MobileDefenseCommand::Confirm
            | MobileDefenseCommand::CheckWork => Err(Status::RefreshRequired),
        }
    }

    /// One kind of work under the grant that the finding was shown with. The
    /// host checks all of this again and decides.
    fn work(
        &self,
        index: u32,
        finding: MobileDefenseFinding,
        kind: MobileDefenseWorkKind,
    ) -> Result<(AssistantDefenseWork, MobileDefenseWork), Status> {
        let row = self.row(index)?;
        let grant = row
            .grant
            .as_ref()
            .filter(|grant| grant.revision.get() == finding.grant_revision)
            .ok_or(Status::RefreshRequired)?;
        let duty = |duty| grant.duties.contains(&duty);
        let (allowed, wanted) = match &kind {
            // Without a processor there is nobody to assess it.
            MobileDefenseWorkKind::Assess => (
                duty(AssistantDefenseDuty::Orient) && row.processor.is_some(),
                AssistantDefenseWorkKind::Assess {},
            ),
            MobileDefenseWorkKind::Recommend => (
                duty(AssistantDefenseDuty::Recommend),
                AssistantDefenseWorkKind::Recommend {},
            ),
            MobileDefenseWorkKind::Analyze => (
                duty(AssistantDefenseDuty::Analyze),
                AssistantDefenseWorkKind::Analyze {},
            ),
            MobileDefenseWorkKind::Collect { evidence } => (
                duty(AssistantDefenseDuty::Custody),
                AssistantDefenseWorkKind::Collect {
                    evidence: (*evidence).into(),
                },
            ),
            MobileDefenseWorkKind::SecondReview {
                reviewer,
                max_tokens,
                wall_secs,
            } => (
                duty(AssistantDefenseDuty::Orient) || duty(AssistantDefenseDuty::Recommend),
                AssistantDefenseWorkKind::SecondReview {
                    reviewer: AssistantInstanceId::parse(reviewer).map_err(|_| Status::Denied)?,
                    max_tokens: *max_tokens,
                    wall_secs: *wall_secs,
                },
            ),
        };
        // Only the host knows which rules a class covers.
        let covered = row.scope.rules.contains(&finding.rule) || !row.scope.classes.is_empty();
        let work = AssistantDefenseWork {
            id: row.id.clone(),
            expected: row.revision,
            finding_id: finding.finding_id.clone(),
            sentinel: finding.sentinel.clone(),
            sequence: finding.sequence,
            record_digest: finding.record_digest.clone(),
            kind: wanted,
        };
        if !allowed || !covered || !work.valid() {
            return Err(Status::Denied);
        }
        let shown = MobileDefenseWork {
            reference: reference(&row.id),
            finding,
            kind,
        };
        Ok((work, shown))
    }

    fn assign(
        &self,
        row: Option<&AssistantDefenseAssignment>,
        terms: MobileDefenseTerms,
    ) -> Result<Preview, Status> {
        let scope = AssistantDefenseScope::from(terms.scope);
        let policy = AssistantDefensePolicy::from(terms.limits);
        if !self.offers(&scope, row.map(|row| &row.scope))
            || !policy.valid()
            || policy.retain_secs == Some(0)
        {
            return Err(Status::Denied);
        }
        let processor = terms
            .processor
            .map(|index| {
                usize::try_from(index)
                    .ok()
                    .filter(|_| policy.max_tokens > 0)
                    .and_then(|index| self.choices.processors.get(index))
                    .cloned()
                    .ok_or(Status::Denied)
            })
            .transpose()?;
        let expires_at = terms
            .lifetime_secs
            .map_or(Ok(Timestamp::MAX), |secs| end(self.checked, secs))?;
        let shown = MobileDefenseChange::Assign {
            replaces: row.map(|row| reference(&row.id)),
            scope: (&scope).into(),
            limits: (&policy).into(),
            processor: processor.as_ref().map(Into::into),
            expires_at: shown_end(expires_at),
        };
        let change = AssistantDefenseChange::Assign {
            id: row.map(|row| row.id.clone()),
            expected: row.map_or(0, |row| row.revision.get()),
            scope,
            policy,
            processor,
            expires_at,
        };
        Ok((change, shown))
    }

    fn grant(
        &self,
        row: &AssistantDefenseAssignment,
        duties: Vec<MobileDefenseDuty>,
        lifetime_secs: Option<u32>,
    ) -> Result<Preview, Status> {
        if row.policy.is_none() && duties.iter().any(|duty| needs_limits(*duty)) {
            return Err(Status::Denied);
        }
        // A right never outlives its assignment.
        let expires_at = match lifetime_secs {
            Some(secs) => end(self.checked, secs)?.min(row.expires_at),
            None => row.expires_at,
        };
        let retained = row
            .policy
            .as_ref()
            .filter(|_| duties.contains(&MobileDefenseDuty::Learn))
            .and_then(|policy| policy.retain_secs);
        if let Some(keep) = retained
            && expires_at > end(self.checked, keep)?
        {
            return Err(Status::Denied);
        }
        let change = AssistantDefenseChange::Grant {
            id: row.id.clone(),
            expected: row.revision.get(),
            duties: duties.iter().copied().map(Into::into).collect(),
            expires_at,
        };
        let shown = MobileDefenseChange::Grant {
            reference: reference(&row.id),
            duties,
            expires_at: shown_end(expires_at),
        };
        Ok((change, shown))
    }
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantDefenseResult,
    checked: Timestamp,
    expires: Timestamp,
    writable: bool,
    preview: Option<Prepared>,
) -> Result<(MobileDefenseResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantDefenseResult::View { view } => {
            let AssistantDefenseView {
                assignments,
                choices,
                human_only,
            } = *view;
            let shown = MobileDefenseResult::View {
                assignments: assignments.iter().map(Into::into).collect(),
                rules: choices.rules.clone(),
                classes: choices.classes.clone(),
                sources: choices.sources.clone(),
                processors: choices.processors.iter().map(Into::into).collect(),
                human_only: human_only.into_iter().map(Into::into).collect(),
                writable,
            };
            let next = writable.then(|| {
                Bound::View(Box::new(Shown {
                    checked,
                    assignments,
                    choices,
                }))
            });
            (shown, next, expires)
        }
        AssistantDefenseResult::Review {
            review,
            review_until,
        } => {
            let (shown, next) = match preview {
                Some(Prepared::Change(preview)) => {
                    let (change, shown) = *preview;
                    let next = Bound::Reviewed(Box::new(Reviewed {
                        change,
                        review,
                        review_until,
                    }));
                    (MobileDefenseResult::Review { change: shown }, next)
                }
                Some(Prepared::Work(prepared)) => {
                    let (work, shown) = *prepared;
                    let next = Bound::Work(Box::new(Order {
                        work,
                        shown: shown.clone(),
                        review,
                        review_until,
                        sent: false,
                    }));
                    (MobileDefenseResult::WorkReview { work: shown }, next)
                }
                Some(Prepared::Order { .. }) | None => return Err(Status::Unavailable),
            };
            (shown, Some(next), expires.min(review_until))
        }
        AssistantDefenseResult::Applied { assignment, replay } => (
            MobileDefenseResult::Applied {
                assignment: assignment.as_deref().map(Into::into),
                replay,
            },
            None,
            expires,
        ),
        AssistantDefenseResult::Overlap { display_name, .. } => {
            (MobileDefenseResult::Overlap { display_name }, None, expires)
        }
        AssistantDefenseResult::Conflict {} => (MobileDefenseResult::Conflict, None, expires),
        AssistantDefenseResult::Protected {} => (MobileDefenseResult::Protected, None, expires),
        AssistantDefenseResult::Work { state } => {
            let (work, next) = match preview {
                // The same work was already open. Its confirmation is not here.
                Some(Prepared::Work(prepared)) => {
                    let (_, shown) = *prepared;
                    (shown, None)
                }
                Some(Prepared::Order { order, .. }) => {
                    let open = matches!(
                        state,
                        AssistantDefenseWorkState::Queued | AssistantDefenseWorkState::Running
                    );
                    let shown = order.shown.clone();
                    (shown, open.then(|| Bound::Work(order)))
                }
                Some(Prepared::Change(_)) | None => return Err(Status::Unavailable),
            };
            let shown = MobileDefenseResult::Work {
                work,
                state: state.into(),
            };
            (shown, next, expires)
        }
        // This page never asks for these, so such an answer belongs to nothing.
        AssistantDefenseResult::Checks { .. }
        | AssistantDefenseResult::Learning { .. }
        | AssistantDefenseResult::Proposed { .. }
        | AssistantDefenseResult::Settled { .. }
        | AssistantDefenseResult::Missing { .. } => return Err(Status::Unavailable),
    })
}

/// Whether the answer to confirmed work may be lost, so that its state can be
/// asked for. A first confirmation that certainly was not sent leaves nothing.
#[cfg(feature = "onion")]
fn may_have_started(status: Status, again: bool) -> bool {
    again || status == Status::Unconfirmed
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The handle for the next step of one page.
    fn defense_review(
        &self,
        grant: NonZeroU64,
        sharing: NonZeroU64,
        until: Instant,
        state: Bound,
    ) -> Arc<MobileDefenseReview> {
        Arc::new(MobileDefenseReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(Authority {
                grant,
                sharing,
                until,
                state,
            })),
        })
    }

    async fn review_defense(
        &self,
        command: MobileDefenseCommand,
        reviewed: Option<Arc<MobileDefenseReview>>,
    ) -> Result<MobileDefensePage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, until, action, preview) = match reviewed {
            None if command == MobileDefenseCommand::Inspect => {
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
                    AssistantDefenseAction::Inspect {},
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
                let (action, preview) = saved.state.action(command)?;
                (
                    saved.grant,
                    Some(saved.sharing),
                    saved.until,
                    action,
                    preview,
                )
            }
            _ => return Err(Status::RefreshRequired),
        };
        let writing = action.writes();
        let asking = matches!(action, AssistantDefenseAction::Ask { .. });
        // A lost answer to confirmed work keeps its handle for the next
        // question of the owner. Nothing is repeated here.
        let sent = match &preview {
            Some(Prepared::Order { order, again }) => Some((order.clone(), *again)),
            _ => None,
        };
        let lost = |status: Status| {
            let (order, again) = sent?;
            let sharing = sharing_revision?;
            if !may_have_started(status, again) || !self.reader.current() {
                return None;
            }
            let until = started + Duration::from_millis(WORK_CHECK_MILLIS);
            let review = self.defense_review(grant_revision, sharing, until, Bound::Work(order));
            Some(MobileDefensePage {
                status,
                valid_for_millis: WORK_CHECK_MILLIS,
                result: None,
                review: Some(review),
                grant_revision: Some(grant_revision.get()),
                sharing_revision: Some(sharing.get()),
            })
        };
        let request = AssistantDefenseRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let read = asking.then(|| AssistantDefenseRequest {
            action: AssistantDefenseAction::Inspect {},
            ..request.clone()
        });
        let reply = match self.exchange_defense(request, (writing, Some(until))).await {
            Ok(reply) => reply,
            Err(status) => {
                // An older host refuses to prepare work, which is visible here
                // only as unavailable. One more read tells it from a lost
                // connection. Neither of the two stores anything.
                if status == Status::Unavailable
                    && let Some(read) = read
                    && self
                        .exchange_defense(read, (false, Some(until)))
                        .await
                        .is_ok()
                {
                    return Err(Status::Unsupported);
                }
                // The host can still answer these after it stored the change.
                let status = match status {
                    Status::Revoked | Status::Denied | Status::Busy if writing => {
                        Status::Unconfirmed
                    }
                    status => status,
                };
                return lost(status).ok_or(status);
            }
        };
        let AssistantDefenseReply {
            grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let (result, next, expires) = project(result, checked_at, expires_at, writable, preview)?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            let status = if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            };
            return lost(status).ok_or(status);
        }
        // The state of confirmed work can be asked for longer than one answer
        // lasts.
        let valid_for_millis = match &next {
            Some(Bound::Work(order)) if order.sent => WORK_CHECK_MILLIS,
            _ => valid_for_millis,
        };
        let until = started + Duration::from_millis(valid_for_millis);
        let review =
            next.map(|state| self.defense_review(grant_revision, sharing_revision, until, state));
        Ok(MobileDefensePage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
            grant_revision: Some(grant_revision.get()),
            sharing_revision: Some(sharing_revision.get()),
        })
    }
}

#[cfg(feature = "onion")]
macro_rules! mirrored {
    ($host:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$host> for $mobile {
            fn from(item: $host) -> Self {
                match item { $($host::$variant => Self::$variant),+ }
            }
        }

        impl From<$mobile> for $host {
            fn from(item: $mobile) -> Self {
                match item { $($mobile::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseDuty,
    MobileDefenseDuty,
    Orient,
    Recommend,
    Analyze,
    Recover,
    Learn,
    Notify,
    Correlate,
    Diagnose,
    ChatEvidence,
    Custody
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseEvidence,
    MobileDefenseEvidence,
    FindingRecord,
    DefenseAudit
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseWorkState,
    MobileDefenseWorkState,
    Queued,
    Running,
    Done,
    NotStarted,
    Refused,
    Unknown
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantHumanAction,
    MobileDefenseHumanAction,
    AnswerTickets,
    Enforce,
    Sign
);
#[cfg(feature = "onion")]
mirrored!(
    ImpactSeverity,
    MobileDefenseSeverity,
    Info,
    Low,
    Medium,
    High,
    Critical
);

#[cfg(feature = "onion")]
impl From<&AssistantDefenseScope> for MobileDefenseScope {
    fn from(item: &AssistantDefenseScope) -> Self {
        Self {
            rules: item.rules.clone(),
            classes: item.classes.clone(),
            sources: item.sources.clone(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileDefenseScope> for AssistantDefenseScope {
    fn from(item: MobileDefenseScope) -> Self {
        Self {
            rules: item.rules,
            classes: item.classes,
            sources: item.sources,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefensePolicy> for MobileDefenseLimits {
    fn from(item: &AssistantDefensePolicy) -> Self {
        Self {
            cadence_secs: item.cadence_secs,
            max_runs: item.max_runs,
            max_tokens: item.max_tokens,
            concurrency: item.concurrency,
            quiet: item.contact.quiet.as_ref().map(|quiet| MobileDefenseQuiet {
                time_zone: quiet.time_zone.clone(),
                from_minute: quiet.from_minute,
                until_minute: quiet.until_minute,
            }),
            min_interval_secs: item.contact.min_interval_secs,
            severity_floor: item.contact.severity_floor.into(),
            retain_secs: item.retain_secs,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileDefenseLimits> for AssistantDefensePolicy {
    fn from(item: MobileDefenseLimits) -> Self {
        Self {
            cadence_secs: item.cadence_secs,
            max_runs: item.max_runs,
            max_tokens: item.max_tokens,
            concurrency: item.concurrency,
            contact: AssistantDefenseContact {
                quiet: item.quiet.map(|quiet| AssistantQuietHours {
                    time_zone: quiet.time_zone,
                    from_minute: quiet.from_minute,
                    until_minute: quiet.until_minute,
                }),
                min_interval_secs: item.min_interval_secs,
                severity_floor: item.severity_floor.into(),
            },
            retain_secs: item.retain_secs,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseProcessor> for MobileDefenseProcessor {
    fn from(item: &AssistantDefenseProcessor) -> Self {
        Self {
            route: item.route.clone(),
            model: item.model.clone(),
            destination: item.destination.clone(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseAssignment> for MobileDefenseAssignment {
    fn from(item: &AssistantDefenseAssignment) -> Self {
        Self {
            reference: reference(&item.id),
            revision: item.revision.get(),
            scope: (&item.scope).into(),
            limits: item.policy.as_ref().map(Into::into),
            processor: item.processor.as_ref().map(Into::into),
            expires_at: shown_end(item.expires_at),
            grant: item.grant.as_ref().map(|grant| MobileDefenseGrant {
                duties: grant.duties.iter().copied().map(Into::into).collect(),
                expires_at: shown_end(grant.expires_at),
                revision: Some(grant.revision.get()),
            }),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantDefenseGrant;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const DAY: u32 = 86_400;

    fn limits() -> MobileDefenseLimits {
        MobileDefenseLimits {
            cadence_secs: 3_600,
            max_runs: 24,
            max_tokens: 0,
            concurrency: 1,
            quiet: None,
            min_interval_secs: 3_600,
            severity_floor: MobileDefenseSeverity::Medium,
            retain_secs: None,
        }
    }

    fn terms(rules: &[&str]) -> MobileDefenseTerms {
        MobileDefenseTerms {
            scope: MobileDefenseScope {
                rules: rules.iter().map(|rule| (*rule).to_owned()).collect(),
                classes: Vec::new(),
                sources: Vec::new(),
            },
            limits: limits(),
            processor: None,
            lifetime_secs: None,
        }
    }

    fn assignment(
        end: Timestamp,
        limits: Option<MobileDefenseLimits>,
    ) -> AssistantDefenseAssignment {
        AssistantDefenseAssignment {
            id: "ef".repeat(32),
            revision: NonZeroU64::MIN.saturating_add(6),
            scope: terms(&["earlier.rule"]).scope.into(),
            policy: limits.map(Into::into),
            processor: None,
            expires_at: end,
            grant: None,
        }
    }

    /// The host clock is deliberately not on a whole second.
    fn shown(rows: Vec<AssistantDefenseAssignment>) -> Result<Shown, Box<dyn std::error::Error>> {
        Ok(Shown {
            checked: Timestamp::from_millisecond(1_000_500)?,
            assignments: rows,
            choices: AssistantDefenseChoices {
                rules: (0..20).map(|index| format!("rule.{index}")).collect(),
                classes: vec!["egress".into()],
                sources: Vec::new(),
                processors: vec![AssistantDefenseProcessor {
                    route: "security".into(),
                    model: "small".into(),
                    destination: "this host".into(),
                    revision: NonZeroU64::MIN,
                }],
            },
        })
    }

    fn assign(terms: MobileDefenseTerms) -> MobileDefenseCommand {
        MobileDefenseCommand::PreviewAssign {
            replace: None,
            terms,
        }
    }

    fn grant(duties: &[MobileDefenseDuty], lifetime_secs: Option<u32>) -> MobileDefenseCommand {
        MobileDefenseCommand::PreviewGrant {
            index: 0,
            duties: duties.to_vec(),
            lifetime_secs,
        }
    }

    /// The shown finding belongs to a grant with this revision.
    const GRANT: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);

    fn granted(duties: &[AssistantDefenseDuty]) -> AssistantDefenseAssignment {
        AssistantDefenseAssignment {
            grant: Some(AssistantDefenseGrant {
                revision: GRANT,
                duties: duties.to_vec(),
                expires_at: Timestamp::MAX,
            }),
            ..assignment(Timestamp::MAX, Some(limits()))
        }
    }

    fn finding() -> MobileDefenseFinding {
        MobileDefenseFinding {
            finding_id: "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".into(),
            sentinel: "7a2b8c1e-9d4a-4b7e-9a6f-1c2d3e4f5a6b".into(),
            sequence: 9,
            record_digest: "cd".repeat(32),
            rule: "earlier.rule".into(),
            grant_revision: GRANT.get(),
        }
    }

    fn second(max_tokens: u32, wall_secs: u32) -> MobileDefenseWorkKind {
        MobileDefenseWorkKind::SecondReview {
            reviewer: "second".into(),
            max_tokens,
            wall_secs,
        }
    }

    /// The reviewed work on [`finding`], as the page keeps it.
    fn ordered() -> Result<Bound, Box<dyn std::error::Error>> {
        let page = shown(vec![granted(&[AssistantDefenseDuty::Recommend])])?;
        let (_, prepared) = Bound::View(Box::new(page))
            .action(MobileDefenseCommand::PreviewWork {
                index: 0,
                finding: finding(),
                kind: MobileDefenseWorkKind::Recommend,
            })
            .map_err(|_| "ask")?;
        let result = AssistantDefenseResult::Review {
            review: "ab".repeat(32),
            review_until: Timestamp::from_second(1_050)?,
        };
        let (shown, next, until) = project(
            result,
            Timestamp::from_second(1_000)?,
            Timestamp::from_second(1_060)?,
            true,
            prepared,
        )
        .map_err(|_| "review")?;
        assert!(matches!(
            shown,
            MobileDefenseResult::WorkReview { work }
                if work.finding == finding() && work.kind == MobileDefenseWorkKind::Recommend
        ));
        assert_eq!(until, Timestamp::from_second(1_050)?);
        next.ok_or_else(|| "nothing to confirm".into())
    }

    #[test]
    fn a_new_assignment_lasts_until_revoked_unless_an_end_was_chosen() -> TestResult {
        let shown = shown(Vec::new())?;
        let (change, display) = shown
            .change(assign(terms(&["rule.0"])))
            .map_err(|_| "assign")?;
        assert!(matches!(
            change,
            AssistantDefenseChange::Assign { id: None, expected: 0, expires_at, .. }
                if expires_at == Timestamp::MAX
        ));
        assert!(matches!(
            display,
            MobileDefenseChange::Assign {
                replaces: None,
                expires_at: None,
                ..
            }
        ));
        let mut limited = terms(&["rule.0"]);
        limited.lifetime_secs = Some(DAY);
        let (change, _) = shown.change(assign(limited)).map_err(|_| "assign")?;
        assert!(matches!(
            change,
            AssistantDefenseChange::Assign { expires_at, .. }
                if expires_at.as_second() == 1_000 + i64::from(DAY)
                    && expires_at.subsec_nanosecond() == 0
        ));
        Ok(())
    }

    #[test]
    fn only_offered_or_already_assigned_names_are_accepted() -> TestResult {
        let shown = shown(vec![assignment(Timestamp::MAX, Some(limits()))])?;
        let many: Vec<_> = (0..17).map(|index| format!("rule.{index}")).collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        for refused in [
            &["foreign"][..],
            &["earlier.rule"],
            &[],
            &["rule.0", "rule.0"],
            &many,
        ] {
            assert!(shown.change(assign(terms(refused))).is_err(), "{refused:?}");
        }
        assert!(shown.change(assign(terms(&many[..16]))).is_ok());
        let replaced = MobileDefenseCommand::PreviewAssign {
            replace: Some(0),
            terms: terms(&["earlier.rule"]),
        };
        let (change, _) = shown.change(replaced).map_err(|_| "replace")?;
        assert!(matches!(
            change,
            AssistantDefenseChange::Assign { id: Some(id), expected: 7, .. }
                if id == "ef".repeat(32)
        ));
        Ok(())
    }

    #[test]
    fn a_processor_needs_a_token_budget_and_a_shown_position() -> TestResult {
        let shown = shown(Vec::new())?;
        for (tokens, processor, accepted) in [(0, 0, false), (20_000, 0, true), (20_000, 1, false)]
        {
            let mut terms = terms(&["rule.0"]);
            terms.limits.max_tokens = tokens;
            terms.processor = Some(processor);
            assert_eq!(shown.change(assign(terms)).is_ok(), accepted);
        }
        Ok(())
    }

    #[test]
    fn duties_never_outlive_their_assignment() -> TestResult {
        let last = Timestamp::from_second(1_000 + 2 * i64::from(DAY))?;
        let shown = shown(vec![assignment(last, Some(limits()))])?;
        for (lifetime, expected) in [
            (None, last),
            (Some(DAY), Timestamp::from_second(1_000 + i64::from(DAY))?),
            (Some(9 * DAY), last),
        ] {
            let (change, _) = shown
                .change(grant(&[MobileDefenseDuty::Orient], lifetime))
                .map_err(|_| "grant")?;
            assert!(matches!(
                change,
                AssistantDefenseChange::Grant { expires_at, expected: 7, .. }
                    if expires_at == expected
            ));
        }
        assert!(shown.change(grant(&[], Some(0))).is_err());
        assert!(shown.change(grant(&[], None)).is_ok());
        Ok(())
    }

    #[test]
    fn an_older_assignment_refuses_duties_that_need_limits() -> TestResult {
        let shown = shown(vec![assignment(Timestamp::MAX, None)])?;
        assert!(
            shown
                .change(grant(&[MobileDefenseDuty::Notify], None))
                .is_err()
        );
        assert!(
            shown
                .change(grant(&[MobileDefenseDuty::Learn], None))
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn learning_ends_within_the_agreed_retention() -> TestResult {
        let limits = MobileDefenseLimits {
            retain_secs: Some(DAY),
            ..limits()
        };
        let shown = shown(vec![assignment(Timestamp::MAX, Some(limits))])?;
        let learn = [MobileDefenseDuty::Learn];
        assert!(shown.change(grant(&learn, None)).is_err());
        assert!(shown.change(grant(&learn, Some(DAY + 1))).is_err());
        assert!(shown.change(grant(&learn, Some(DAY))).is_ok());
        assert!(
            shown
                .change(grant(&[MobileDefenseDuty::Orient], None))
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn nothing_is_confirmed_without_its_preview_or_beyond_the_page() -> TestResult {
        let mut row = assignment(Timestamp::MAX, Some(limits()));
        let revoke = |index| MobileDefenseCommand::PreviewRevoke { index };
        let page = shown(vec![row.clone()])?;
        // Nothing has been granted yet.
        assert!(page.change(revoke(0)).is_err());
        row.grant = Some(AssistantDefenseGrant {
            revision: NonZeroU64::MIN,
            duties: vec![AssistantDefenseDuty::Orient],
            expires_at: Timestamp::MAX,
        });
        let page = shown(vec![row])?;
        assert!(page.change(revoke(0)).is_ok());
        assert!(page.change(revoke(1)).is_err());
        assert!(
            page.change(MobileDefenseCommand::PreviewUnassign { index: u32::MAX })
                .is_err()
        );
        let (change, _) = page.change(revoke(0)).map_err(|_| "revoke")?;
        assert!(
            Bound::View(Box::new(page))
                .action(MobileDefenseCommand::Confirm)
                .is_err()
        );
        let reviewed = || {
            Bound::Reviewed(Box::new(Reviewed {
                change: change.clone(),
                review: "ab".repeat(32),
                review_until: Timestamp::MAX,
            }))
        };
        assert!(reviewed().action(revoke(0)).is_err());
        assert!(matches!(
            reviewed().action(MobileDefenseCommand::Confirm),
            Ok((AssistantDefenseAction::Apply { change: sent, .. }, None)) if sent == change
        ));
        Ok(())
    }

    #[test]
    fn work_needs_its_duty_the_shown_grant_and_a_covered_rule() -> TestResult {
        use AssistantDefenseDuty as Duty;
        use MobileDefenseWorkKind as Kind;
        let collect = Kind::Collect {
            evidence: MobileDefenseEvidence::DefenseAudit,
        };
        for (kind, allowing) in [
            (Kind::Assess, &[Duty::Orient][..]),
            (Kind::Recommend, &[Duty::Recommend][..]),
            (Kind::Analyze, &[Duty::Analyze][..]),
            (collect, &[Duty::Custody][..]),
            (second(2_048, 10), &[Duty::Orient, Duty::Recommend][..]),
        ] {
            for duty in [
                Duty::Orient,
                Duty::Recommend,
                Duty::Analyze,
                Duty::Recover,
                Duty::Learn,
                Duty::Notify,
                Duty::Correlate,
                Duty::Diagnose,
                Duty::ChatEvidence,
                Duty::Custody,
            ] {
                let mut row = granted(&[duty]);
                row.processor = shown(Vec::new())?.choices.processors.pop();
                let page = shown(vec![row])?;
                assert_eq!(
                    page.work(0, finding(), kind.clone()).is_ok(),
                    allowing.contains(&duty),
                    "{kind:?} {duty:?}"
                );
            }
        }

        // Nobody could assess it without a processor.
        let page = shown(vec![granted(&[Duty::Orient])])?;
        assert!(matches!(
            page.work(0, finding(), Kind::Assess),
            Err(Status::Denied)
        ));
        let other_grant = MobileDefenseFinding {
            grant_revision: GRANT.get() + 1,
            ..finding()
        };
        assert!(matches!(
            page.work(0, other_grant, second(2_048, 10)),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            page.work(1, finding(), second(2_048, 10)),
            Err(Status::RefreshRequired)
        ));
        let other_rule = || MobileDefenseFinding {
            rule: "egress-flow".into(),
            ..finding()
        };
        assert!(matches!(
            page.work(0, other_rule(), second(2_048, 10)),
            Err(Status::Denied)
        ));
        let mut row = granted(&[Duty::Orient]);
        row.scope.classes = vec!["egress".into()];
        let page = shown(vec![row])?;
        assert!(page.work(0, other_rule(), second(2_048, 10)).is_ok());

        assert!(page.work(0, finding(), second(100_000, 3_600)).is_ok());
        for (tokens, secs) in [(2_047, 10), (100_001, 10), (2_048, 9), (2_048, 3_601)] {
            assert!(matches!(
                page.work(0, finding(), second(tokens, secs)),
                Err(Status::Denied)
            ));
        }
        let nobody = Kind::SecondReview {
            reviewer: String::new(),
            max_tokens: 2_048,
            wall_secs: 10,
        };
        assert!(matches!(
            page.work(0, finding(), nobody),
            Err(Status::Denied)
        ));
        let mut malformed = finding();
        malformed.record_digest.truncate(12);
        assert!(matches!(
            page.work(0, malformed, second(2_048, 10)),
            Err(Status::Denied)
        ));
        Ok(())
    }

    #[test]
    fn a_question_names_the_exact_assignment_and_finding() -> TestResult {
        let page = shown(vec![granted(&[AssistantDefenseDuty::Custody])])?;
        let kind = MobileDefenseWorkKind::Collect {
            evidence: MobileDefenseEvidence::FindingRecord,
        };
        let (action, prepared) = Bound::View(Box::new(page))
            .action(MobileDefenseCommand::PreviewWork {
                index: 0,
                finding: finding(),
                kind,
            })
            .map_err(|_| "ask")?;
        assert!(!action.writes());
        let expected = AssistantDefenseWork {
            id: "ef".repeat(32),
            expected: NonZeroU64::MIN.saturating_add(6),
            finding_id: finding().finding_id,
            sentinel: finding().sentinel,
            sequence: 9,
            record_digest: finding().record_digest,
            kind: AssistantDefenseWorkKind::Collect {
                evidence: AssistantDefenseEvidence::FindingRecord,
            },
        };
        assert!(matches!(
            action,
            AssistantDefenseAction::Ask { work } if work == expected
        ));
        assert!(matches!(
            prepared,
            Some(Prepared::Work(prepared)) if prepared.0 == expected
        ));
        Ok(())
    }

    #[test]
    fn confirmed_work_is_only_ever_repeated_exactly() -> TestResult {
        assert!(ordered()?.action(MobileDefenseCommand::CheckWork).is_err());
        assert!(ordered()?.action(MobileDefenseCommand::Inspect).is_err());
        let (first, prepared) = ordered()?
            .action(MobileDefenseCommand::Confirm)
            .map_err(|_| "confirm")?;
        assert!(matches!(
            &first,
            AssistantDefenseAction::Start { work, review, review_until }
                if work.finding_id == finding().finding_id
                    && work.kind == AssistantDefenseWorkKind::Recommend {}
                    && *review == "ab".repeat(32)
                    && review_until.as_second() == 1_050
        ));
        let Some(Prepared::Order { order, again }) = prepared else {
            return Err("no order".into());
        };
        assert!(!again && order.sent);
        assert!(
            Bound::Work(order.clone())
                .action(MobileDefenseCommand::Confirm)
                .is_err()
        );
        let (repeated, prepared) = Bound::Work(order)
            .action(MobileDefenseCommand::CheckWork)
            .map_err(|_| "check")?;
        assert!(repeated == first);
        assert!(matches!(
            prepared,
            Some(Prepared::Order { again: true, .. })
        ));
        Ok(())
    }

    #[test]
    fn only_open_work_can_be_asked_about_again() -> TestResult {
        use AssistantDefenseWorkState as State;
        for (state, open) in [
            (State::Queued, true),
            (State::Running, true),
            (State::Done, false),
            (State::NotStarted, false),
            (State::Refused, false),
            (State::Unknown, false),
        ] {
            let (_, prepared) = ordered()?
                .action(MobileDefenseCommand::Confirm)
                .map_err(|_| "confirm")?;
            let (shown, next, _) = project(
                AssistantDefenseResult::Work { state },
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                true,
                prepared,
            )
            .map_err(|_| "work")?;
            assert!(matches!(
                shown,
                MobileDefenseResult::Work { work, state: told }
                    if work.finding == finding()
                        && told == MobileDefenseWorkState::from(state)
            ));
            assert_eq!(
                matches!(next, Some(Bound::Work(order)) if order.sent),
                open,
                "{state:?}"
            );
        }
        // Only a confirmation that certainly was not sent leaves no question.
        assert!(!may_have_started(Status::Unavailable, false));
        assert!(may_have_started(Status::Unconfirmed, false));
        assert!(may_have_started(Status::Unavailable, true));
        Ok(())
    }

    #[test]
    fn an_answer_without_its_question_is_refused() -> TestResult {
        let state = AssistantDefenseWorkState::Done;
        let answer = |result, prepared| {
            project(
                result,
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                true,
                prepared,
            )
        };
        assert!(answer(AssistantDefenseResult::Work { state }, None).is_err());
        let page = shown(vec![granted(&[])])?;
        let change = page
            .change(MobileDefenseCommand::PreviewRevoke { index: 0 })
            .map_err(|_| "revoke")?;
        let change = Some(Prepared::Change(Box::new(change)));
        assert!(answer(AssistantDefenseResult::Work { state }, change).is_err());

        // The same work was already open under another confirmation.
        let asked = shown(vec![granted(&[AssistantDefenseDuty::Recommend])])?
            .work(0, finding(), MobileDefenseWorkKind::Recommend)
            .map_err(|_| "work")?;
        let asked = Some(Prepared::Work(Box::new(asked)));
        let (_, next, _) =
            answer(AssistantDefenseResult::Work { state }, asked).map_err(|_| "open")?;
        assert!(next.is_none());

        // A confirmation is never answered with a new review.
        let (_, prepared) = ordered()?
            .action(MobileDefenseCommand::Confirm)
            .map_err(|_| "confirm")?;
        let review = AssistantDefenseResult::Review {
            review: "ab".repeat(32),
            review_until: Timestamp::MAX,
        };
        assert!(answer(review, prepared).is_err());
        Ok(())
    }

    #[test]
    fn a_read_only_page_allows_no_next_step() -> TestResult {
        for writable in [false, true] {
            let view = AssistantDefenseView {
                assignments: Vec::new(),
                choices: shown(Vec::new())?.choices,
                human_only: AssistantHumanAction::ALL.to_vec(),
            };
            let result = AssistantDefenseResult::View {
                view: Box::new(view),
            };
            let (shown, next, _) = project(
                result,
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                writable,
                None,
            )
            .map_err(|_| "view")?;
            assert_eq!(next.is_some(), writable);
            assert!(matches!(
                shown,
                MobileDefenseResult::View { human_only, .. } if human_only.len() == 3
            ));
        }
        Ok(())
    }

    #[test]
    fn every_duty_and_severity_keeps_its_meaning_both_ways() {
        for duty in [
            AssistantDefenseDuty::Orient,
            AssistantDefenseDuty::Recommend,
            AssistantDefenseDuty::Analyze,
            AssistantDefenseDuty::Recover,
            AssistantDefenseDuty::Learn,
            AssistantDefenseDuty::Notify,
            AssistantDefenseDuty::Correlate,
            AssistantDefenseDuty::Diagnose,
            AssistantDefenseDuty::ChatEvidence,
            AssistantDefenseDuty::Custody,
        ] {
            let mobile = MobileDefenseDuty::from(duty);
            assert_eq!(format!("{mobile:?}"), format!("{duty:?}"));
            assert_eq!(AssistantDefenseDuty::from(mobile), duty);
        }
        for severity in [
            ImpactSeverity::Info,
            ImpactSeverity::Low,
            ImpactSeverity::Medium,
            ImpactSeverity::High,
            ImpactSeverity::Critical,
        ] {
            let mobile = MobileDefenseSeverity::from(severity);
            assert_eq!(ImpactSeverity::from(mobile), severity);
        }
        for evidence in [
            AssistantDefenseEvidence::FindingRecord,
            AssistantDefenseEvidence::DefenseAudit,
        ] {
            let mobile = MobileDefenseEvidence::from(evidence);
            assert_eq!(format!("{mobile:?}"), format!("{evidence:?}"));
            assert_eq!(AssistantDefenseEvidence::from(mobile), evidence);
        }
        for state in [
            AssistantDefenseWorkState::Queued,
            AssistantDefenseWorkState::Running,
            AssistantDefenseWorkState::Done,
            AssistantDefenseWorkState::NotStarted,
            AssistantDefenseWorkState::Refused,
            AssistantDefenseWorkState::Unknown,
        ] {
            let mobile = MobileDefenseWorkState::from(state);
            assert_eq!(format!("{mobile:?}"), format!("{state:?}"));
            assert_eq!(AssistantDefenseWorkState::from(mobile), state);
        }
    }
}
