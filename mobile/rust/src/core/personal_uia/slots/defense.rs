//! Protection state of the server: which security findings the selected
//! assistant accompanies and with which duties. New terms and new duties are
//! two separate changes, each with its own host preview and confirmation. The
//! app names rows by position on one page. It never supplies a stored id, a
//! revision or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantDefenseAction, AssistantDefenseAssignment, AssistantDefenseChange,
        AssistantDefenseChoices, AssistantDefenseContact, AssistantDefenseDuty,
        AssistantDefensePolicy, AssistantDefenseProcessor, AssistantDefenseReply,
        AssistantDefenseRequest, AssistantDefenseResult, AssistantDefenseScope,
        AssistantDefenseView, AssistantHumanAction, AssistantPermissionsRequest,
        AssistantQuietHours,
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
    /// Sends exactly the previewed change once.
    Confirm,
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
    /// Absent if nothing can follow, for example on a read-only page.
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
    /// Only `Inspect` starts without a review. Any other command consumes the
    /// review of the page before, even if it fails.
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

#[cfg(feature = "onion")]
type Preview = (AssistantDefenseChange, MobileDefenseChange);

#[cfg(feature = "onion")]
impl Bound {
    /// The next host action, with the display of a preview.
    fn action(
        self,
        command: MobileDefenseCommand,
    ) -> Result<(AssistantDefenseAction, Option<Preview>), Status> {
        match self {
            Self::View(shown) => {
                let preview = shown.change(command)?;
                let change = preview.0.clone();
                Ok((AssistantDefenseAction::Preview { change }, Some(preview)))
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
            MobileDefenseCommand::Inspect | MobileDefenseCommand::Confirm => {
                Err(Status::RefreshRequired)
            }
        }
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
    preview: Option<Preview>,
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
            let (change, shown) = preview.ok_or(Status::Unavailable)?;
            let next = Bound::Reviewed(Box::new(Reviewed {
                change,
                review,
                review_until,
            }));
            (
                MobileDefenseResult::Review { change: shown },
                Some(next),
                expires.min(review_until),
            )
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
        // The page never asks for work, so this answer cannot belong to it.
        AssistantDefenseResult::Work { .. } => return Err(Status::Unavailable),
    })
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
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
        let request = AssistantDefenseRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let AssistantDefenseReply {
            grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = self
            .exchange_defense(request, (writing, Some(until)))
            .await
            .map_err(|status| {
                // The host can still answer these after it stored the change.
                match status {
                    Status::Revoked | Status::Denied | Status::Busy if writing => {
                        Status::Unconfirmed
                    }
                    status => status,
                }
            })?;
        let (result, next, expires) = project(result, checked_at, expires_at, writable, preview)?;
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
            Arc::new(MobileDefenseReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant: grant_revision,
                    sharing: sharing_revision,
                    until,
                    state,
                })),
            })
        });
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
    }
}
