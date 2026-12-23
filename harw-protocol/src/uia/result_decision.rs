//! The owner's decision on one exact verified result. No result text, path,
//! follow-up task, actor, owner or tenant can enter a request, while a reply
//! can show the bounded content that the owner decides on. A decision merges,
//! publishes, reruns and grants nothing, and asking for clarification sends no
//! message. A changed result never inherits an earlier decision.

use std::num::{NonZeroU32, NonZeroU64};

use harw_types::{ContentDigest, NodeId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    ASSISTANT_CONTRIBUTION_CRITERIA, ASSISTANT_TASK_RECIPIENTS, AssistantCheckOutcome,
    AssistantContributionKind, AssistantContributionResult, AssistantInstanceId,
    AssistantInstanceRef, AssistantWorkState, DefinitionRef, UiaProtocolError, activity_work_id,
    notebook2::{digest_set, distinct, filled, fresh, token},
    scope_id,
};

pub const ASSISTANT_DECISION_NOTE_BYTES: usize = 1024;
pub const ASSISTANT_DECISION_HISTORY: usize = 8;
/// Most results that one list can name.
pub const ASSISTANT_DECISION_PAGE: usize = 20;
const TITLE_BYTES: usize = 256;
const OBJECTIVE_BYTES: usize = 8192;
const CRITERIA: usize = 32;
const CRITERION_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantResultDecision {
    Accepted,
    Rejected,
    /// Needs a note. The owner sends any follow-up message separately.
    ClarificationRequested,
}

fn note_valid(decision: AssistantResultDecision, note: Option<&str>) -> bool {
    match note {
        Some(text) => filled(text, ASSISTANT_DECISION_NOTE_BYTES, true),
        None => decision != AssistantResultDecision::ClarificationRequested,
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantResultTarget {
    /// One occurrence of a personal read-only cycle.
    Cycle { trigger: WorkId, work: WorkId },
    /// One contribution received from another assistant of the same owner.
    Contribution { work: WorkId },
    /// One analysis or review that an assistant on another server did for
    /// this one.
    Peer { work: WorkId },
}

impl AssistantResultTarget {
    /// Whether an older client can read this target. A list names any other
    /// one only for a client that asks for it.
    #[must_use]
    pub const fn in_first_view(&self) -> bool {
        !matches!(self, Self::Peer { .. })
    }

    fn valid(&self) -> bool {
        match self {
            Self::Cycle { trigger, work } => {
                scope_id(trigger.as_str()) && activity_work_id(work.as_str())
            }
            Self::Contribution { work } | Self::Peer { work } => activity_work_id(work.as_str()),
        }
    }

    /// The server is named exactly for a result from another one.
    fn server_valid(&self, server: Option<&NodeId>) -> bool {
        server.is_some() == matches!(self, Self::Peer { .. })
            && server.is_none_or(|server| scope_id(server.as_str()))
    }
}

/// Why work has no readable result. None of these is an empty result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantResultGap {
    /// This host has no such request, or no text for its confirmed result.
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

/// The verified result as the host stored it, not a claim about its content.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResultReference {
    pub digest: ContentDigest,
    pub revision: NonZeroU64,
}

impl AssistantResultReference {
    fn valid(&self) -> bool {
        digest_set(&self.digest)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResultDecisionChange {
    pub target: AssistantResultTarget,
    pub result: AssistantResultReference,
    /// Revision of the current decision. Zero means that none exists yet.
    pub expected: u64,
    pub decision: AssistantResultDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl AssistantResultDecisionChange {
    /// The same limits for a change that reaches no request, as on the host.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.valid()
            .then_some(())
            .ok_or(UiaProtocolError::Capabilities)
    }

    fn valid(&self) -> bool {
        self.target.valid()
            && self.result.valid()
            && self.expected != u64::MAX
            && note_valid(self.decision, self.note.as_deref())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantResultDecisionAction {
    /// The newest verified results, those without a decision first.
    List {},
    /// Like `list`, and also with results from other servers, which an older
    /// client cannot read. An older host refuses it.
    ListAll {},
    Inspect {
        target: AssistantResultTarget,
    },
    /// The answers to the task of this contribution, next to each other. An
    /// older host refuses it.
    Compare {
        target: AssistantResultTarget,
    },
    Preview {
        change: AssistantResultDecisionChange,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantResultDecisionChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantResultDecisionAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResultDecisionRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained by a list, Inspect or Compare, then bound to every other
    /// action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantResultDecisionAction,
}

impl AssistantResultDecisionRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantResultDecisionAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = match &self.action {
            A::List {} | A::ListAll {} => true,
            A::Inspect { target } => target.valid(),
            A::Compare { target } => {
                target.valid() && !matches!(target, AssistantResultTarget::Cycle { .. })
            }
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Stored decision with its receipt. A later one supersedes it and keeps it.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDecisionRecord {
    pub revision: NonZeroU64,
    pub result: AssistantResultReference,
    pub decision: AssistantResultDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub decided_at: Timestamp,
    pub receipt: ContentDigest,
}

impl AssistantDecisionRecord {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.result.valid()
            && note_valid(self.decision, self.note.as_deref())
            && self.decided_at <= checked_at
            && digest_set(&self.receipt)
    }
}

/// One verified result that the owner can decide on.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDecidableResult {
    pub target: AssistantResultTarget,
    /// First line of the objective. None for a contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The other assistant that made the contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<AssistantInstanceId>,
    /// The other server that did the work, exactly for a result from one.
    /// Assistants on two servers can have the same ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<NodeId>,
    pub updated_at: Timestamp,
    pub requires_owner_acceptance: bool,
}

impl AssistantDecidableResult {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.target.valid()
            && self
                .title
                .as_deref()
                .is_none_or(|title| filled(title, TITLE_BYTES, false))
            && self.target.server_valid(self.server.as_ref())
            && self.updated_at <= checked_at
    }
}

/// What the owner decides on, without any path, claim or other job input.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantResultContent {
    Cycle {
        objective: String,
        /// Names of the acceptance criteria, not their expected values.
        criteria: Vec<String>,
        attempt_epoch: NonZeroU64,
        sequence: NonZeroU64,
        verified_criteria: NonZeroU32,
    },
    Contribution {
        from: AssistantInstanceId,
        /// Untrusted text of the other assistant. None if only an artifact
        /// was verified.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Box<AssistantContributionResult>>,
    },
    Peer {
        from: AssistantInstanceId,
        server: NodeId,
        work_kind: AssistantContributionKind,
        state: AssistantWorkState,
        /// The receipt of the other server that this text belongs to.
        receipt: ContentDigest,
        /// Untrusted text of the other assistant. None if the host could not
        /// show the text. Never empty text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        untrusted_output: Option<Box<AssistantContributionResult>>,
    },
}

impl AssistantResultContent {
    fn valid_for(&self, target: &AssistantResultTarget) -> bool {
        match (self, target) {
            (
                Self::Cycle {
                    objective,
                    criteria,
                    ..
                },
                AssistantResultTarget::Cycle { .. },
            ) => {
                filled(objective, OBJECTIVE_BYTES, true)
                    && criteria.len() <= CRITERIA
                    && criteria
                        .iter()
                        .all(|name| filled(name, CRITERION_BYTES, false))
                    && distinct(criteria)
            }
            (Self::Contribution { output, .. }, AssistantResultTarget::Contribution { .. }) => {
                output.as_ref().is_none_or(|output| output.valid())
            }
            (
                Self::Peer {
                    server,
                    work_kind,
                    state,
                    receipt,
                    untrusted_output,
                    ..
                },
                AssistantResultTarget::Peer { .. },
            ) => {
                *work_kind != AssistantContributionKind::VerifyArtifact
                    && *state == AssistantWorkState::Completed
                    && digest_set(receipt)
                    && scope_id(server.as_str())
                    && untrusted_output
                        .as_ref()
                        .is_none_or(|output| output.valid())
            }
            _ => false,
        }
    }
}

/// One answer to a task, also if there is no result.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantComparedResult {
    pub target: AssistantResultTarget,
    pub from: AssistantInstanceId,
    /// The other server that did the work, exactly for a result from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<NodeId>,
    /// One entry for each criterion in the order of the task, exactly if
    /// there is a result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<AssistantCheckOutcome>,
    /// None without a gap means that the text did not fit here. Inspect
    /// shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untrusted_output: Option<Box<AssistantContributionResult>>,
    /// Present exactly if there is no result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<AssistantResultGap>,
}

impl AssistantComparedResult {
    fn valid(&self, criteria: &[String]) -> bool {
        let answers = if self.gap.is_none() {
            criteria.len()
        } else {
            0
        };
        self.target.valid()
            && !matches!(self.target, AssistantResultTarget::Cycle { .. })
            && self.target.server_valid(self.server.as_ref())
            && self.outcomes.len() == answers
            && self.untrusted_output.as_ref().is_none_or(|output| {
                self.gap.is_none()
                    && output.valid()
                    && output.checks.len() == criteria.len()
                    && criteria
                        .iter()
                        .zip(&self.outcomes)
                        .all(|(criterion, outcome)| {
                            output.checks.iter().any(|check| {
                                check.criterion == *criterion && check.outcome == *outcome
                            })
                        })
            })
    }
}

fn comparison_valid(
    asked: &AssistantResultTarget,
    criteria: &[String],
    rows: &[AssistantComparedResult],
) -> bool {
    criteria.len() <= ASSISTANT_CONTRIBUTION_CRITERIA
        && criteria
            .iter()
            .all(|text| filled(text, CRITERION_BYTES, false))
        && distinct(criteria)
        && (1..=ASSISTANT_TASK_RECIPIENTS).contains(&rows.len())
        && rows.iter().enumerate().all(|(index, row)| {
            row.valid(criteria) && !rows[..index].iter().any(|other| other.target == row.target)
        })
        && rows.iter().any(|row| row.target == *asked)
}

fn view_valid(
    result: &AssistantResultReference,
    requires_owner_acceptance: bool,
    current: Option<&AssistantDecisionRecord>,
    history: &[AssistantDecisionRecord],
    checked_at: Timestamp,
) -> bool {
    result.valid()
        && requires_owner_acceptance == current.is_none()
        && current.is_none_or(|record| record.valid(checked_at) && record.result == *result)
        && history.len() <= ASSISTANT_DECISION_HISTORY
        && history.iter().enumerate().all(|(index, record)| {
            record.valid(checked_at)
                && (record.result != *result
                    || current.is_some_and(|current| current.revision > record.revision))
                && current.is_none_or(|current| current.receipt != record.receipt)
                && !history[..index]
                    .iter()
                    .any(|other| other.receipt == record.receipt)
        })
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantResultDecisionResult {
    List {
        rows: Vec<AssistantDecidableResult>,
        /// Not every result could be read or shown. An empty partial list
        /// does not mean that there is no result.
        partial: bool,
    },
    View {
        target: AssistantResultTarget,
        result: AssistantResultReference,
        /// True exactly while this result has no decision.
        requires_owner_acceptance: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current: Option<AssistantDecisionRecord>,
        /// Superseded decisions and those on earlier results.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        history: Vec<AssistantDecisionRecord>,
        /// None if the host could not show the content. Never empty text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<AssistantResultContent>,
    },
    /// There is no verified result to decide on. This is not a rejection.
    Unavailable {
        target: AssistantResultTarget,
        /// Present exactly for a result from another server.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<AssistantResultGap>,
    },
    /// The answers to one task. Untrusted statements of their authors.
    Compared {
        target: AssistantResultTarget,
        /// Criteria of the task in its order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        criteria: Vec<String>,
        rows: Vec<AssistantComparedResult>,
        /// More answers exist, or some could not be read.
        partial: bool,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        record: AssistantDecisionRecord,
        current_revision: NonZeroU64,
        replay: bool,
    },
    /// The result or its decision changed. The request was not applied.
    Conflict {
        /// None if no verified result is available any more.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<AssistantResultReference>,
        decision_revision: u64,
    },
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResultDecisionReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of this reply, at most one review window after the check.
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantResultDecisionResult,
}

impl AssistantResultDecisionReply {
    pub fn validate_for(
        &self,
        request: &AssistantResultDecisionRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantResultDecisionAction as A;
        use AssistantResultDecisionResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || !fresh(self.expires_at, self.checked_at)
            || (matches!(request.action, A::Preview { .. } | A::Apply { .. }) && !self.writable)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (list @ (A::List {} | A::ListAll {}), R::List { rows, .. }) => {
                rows.len() <= ASSISTANT_DECISION_PAGE
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid(self.checked_at)
                            && (row.target.in_first_view() || matches!(list, A::ListAll {}))
                            && !rows[..index].iter().any(|other| other.target == row.target)
                    })
            }
            (
                A::Inspect { target },
                R::View {
                    target: found,
                    result,
                    requires_owner_acceptance,
                    current,
                    history,
                    content,
                },
            ) => {
                found == target
                    && content
                        .as_ref()
                        .is_none_or(|content| content.valid_for(target))
                    && view_valid(
                        result,
                        *requires_owner_acceptance,
                        current.as_ref(),
                        history,
                        self.checked_at,
                    )
            }
            (
                A::Inspect { target } | A::Compare { target },
                R::Unavailable {
                    target: found,
                    reason,
                },
            ) => found == target && reason.is_some() != target.in_first_view(),
            (
                A::Compare { target },
                R::Compared {
                    target: found,
                    criteria,
                    rows,
                    ..
                },
            ) => found == target && comparison_valid(target, criteria, rows),
            (
                A::Preview { .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied {
                    record,
                    current_revision,
                    replay,
                },
            ) => {
                record.valid(self.checked_at)
                    && record.result == change.result
                    && record.decision == change.decision
                    && record.note == change.note
                    && record.revision.get() == change.expected + 1
                    && *current_revision >= record.revision
                    && (*replay || *current_revision == record.revision)
                    && (*replay || fresh(*review_until, self.checked_at))
            }
            (
                A::Preview { change } | A::Apply { change, .. },
                R::Conflict {
                    result,
                    decision_revision,
                },
            ) => {
                result.as_ref().is_none_or(AssistantResultReference::valid)
                    && (result.as_ref() != Some(&change.result)
                        || *decision_revision != change.expected)
            }
            (A::Preview { .. } | A::Apply { .. }, R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn select(action: AssistantResultDecisionAction) -> TestResult<AssistantResultDecisionRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7, "action":action
        }))?)
    }

    fn result(
        request: &AssistantResultDecisionRequest,
        result: AssistantResultDecisionResult,
    ) -> TestResult<AssistantResultDecisionReply> {
        Ok(AssistantResultDecisionReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(90)?,
            writable: true,
            result,
        })
    }

    fn target() -> TestResult<AssistantResultTarget> {
        Ok(AssistantResultTarget::Cycle {
            trigger: WorkId::try_from_str("daily brief")?,
            work: WorkId::try_from_str("work:1")?,
        })
    }

    fn reference(content: &[u8]) -> AssistantResultReference {
        AssistantResultReference {
            digest: ContentDigest::of(content),
            revision: NonZeroU64::MIN,
        }
    }

    fn change(expected: u64) -> TestResult<AssistantResultDecisionChange> {
        Ok(AssistantResultDecisionChange {
            target: target()?,
            result: reference(b"result"),
            expected,
            decision: AssistantResultDecision::Accepted,
            note: None,
        })
    }

    fn record(revision: u64, content: &[u8]) -> TestResult<AssistantDecisionRecord> {
        Ok(AssistantDecisionRecord {
            revision: NonZeroU64::new(revision).ok_or("revision")?,
            result: reference(content),
            decision: AssistantResultDecision::Accepted,
            note: None,
            decided_at: Timestamp::UNIX_EPOCH,
            receipt: ContentDigest::of(&revision.to_be_bytes()),
        })
    }

    #[test]
    fn decision_is_bound_to_scope_revisions_and_review() -> TestResult {
        let request = select(AssistantResultDecisionAction::Apply {
            change: change(0)?,
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        let applied = |content: &[u8], replay| -> TestResult<AssistantResultDecisionResult> {
            Ok(AssistantResultDecisionResult::Applied {
                record: record(1, content)?,
                current_revision: NonZeroU64::MIN,
                replay,
            })
        };
        let answer = result(&request, applied(b"result", false)?)?;
        answer.validate_for(&request)?;
        let copy: AssistantResultDecisionRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantResultDecisionReply =
            serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in ["", "/action", "/action/change", "/action/change/target"] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(
                    serde_json::from_value::<AssistantResultDecisionRequest>(injected).is_err()
                );
            }
        }
        let protected = json!({"kind":"protected","reason":"private"});
        assert!(serde_json::from_value::<AssistantResultDecisionResult>(protected).is_err());

        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        unbound.action = AssistantResultDecisionAction::Inspect { target: target()? };
        unbound.validate()?;
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantResultDecisionReply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.writable = false;
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.expires_at = at(91)?;
        assert!(wrong.validate_for(&request).is_err());
        let wrong = result(&request, applied(b"changed", false)?)?;
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantResultDecisionAction::Apply {
                change: change(0)?,
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }
        let mut late = answer;
        late.checked_at = at(500)?;
        late.expires_at = at(590)?;
        assert!(late.validate_for(&request).is_err());
        late.result = applied(b"result", true)?;
        late.validate_for(&request)?;

        let preview = select(AssistantResultDecisionAction::Preview { change: change(0)? })?;
        for (seconds, accepted) in [(90, true), (91, false)] {
            let review = AssistantResultDecisionResult::Review {
                review: "cd".repeat(32),
                review_until: at(seconds)?,
            };
            assert_eq!(
                result(&preview, review)?.validate_for(&preview).is_ok(),
                accepted
            );
        }
        Ok(())
    }

    #[test]
    fn a_changed_result_conflicts_and_never_inherits_a_decision() -> TestResult {
        let request = select(AssistantResultDecisionAction::Preview { change: change(1)? })?;
        let conflict = |result: Option<AssistantResultReference>, decision_revision| {
            AssistantResultDecisionResult::Conflict {
                result,
                decision_revision,
            }
        };
        for (current, revision, accepted) in [
            (Some(reference(b"changed")), 1, true),
            (Some(reference(b"result")), 2, true),
            (None, 1, true),
            (Some(reference(b"result")), 1, false),
        ] {
            let answer = result(&request, conflict(current, revision))?;
            assert_eq!(answer.validate_for(&request).is_ok(), accepted);
        }
        let missing = AssistantResultDecisionResult::Unavailable {
            target: target()?,
            reason: None,
        };
        assert!(
            result(&request, missing.clone())?
                .validate_for(&request)
                .is_err()
        );

        let request = select(AssistantResultDecisionAction::Inspect { target: target()? })?;
        result(&request, missing)?.validate_for(&request)?;
        let accepted = |requires_owner_acceptance, current, history| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantResultDecisionResult::View {
                    target: target()?,
                    result: reference(b"result"),
                    requires_owner_acceptance,
                    current,
                    history,
                    content: None,
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        assert!(accepted(true, None, vec![])?);
        assert!(accepted(true, None, vec![record(1, b"changed")?])?);
        assert!(accepted(
            false,
            Some(record(2, b"result")?),
            vec![record(1, b"result")?]
        )?);
        assert!(!accepted(false, None, vec![])?);
        assert!(!accepted(true, Some(record(1, b"result")?), vec![])?);
        assert!(!accepted(false, Some(record(1, b"changed")?), vec![])?);
        assert!(!accepted(true, None, vec![record(1, b"result")?])?);
        assert!(!accepted(
            false,
            Some(record(2, b"result")?),
            vec![record(1, b"result")?, record(1, b"result")?]
        )?);
        let many = (1..=9)
            .map(|revision| record(revision, b"changed"))
            .collect::<TestResult<Vec<_>>>()?;
        assert!(accepted(true, None, many[..8].to_vec())?);
        assert!(!accepted(true, None, many)?);
        Ok(())
    }

    fn cycle(objective: &str, criteria: &[&str]) -> AssistantResultContent {
        AssistantResultContent::Cycle {
            objective: objective.into(),
            criteria: criteria.iter().map(|&name| name.into()).collect(),
            attempt_epoch: NonZeroU64::MIN,
            sequence: NonZeroU64::MIN,
            verified_criteria: NonZeroU32::MIN,
        }
    }

    fn contribution(output: Option<serde_json::Value>) -> TestResult<AssistantResultContent> {
        Ok(AssistantResultContent::Contribution {
            from: AssistantInstanceId::parse("other")?,
            output: output.map(serde_json::from_value).transpose()?,
        })
    }

    #[test]
    fn a_list_names_each_decidable_result_once_and_bounds_its_text() -> TestResult {
        let request = select(AssistantResultDecisionAction::List {})?;
        assert!(!request.action.writes());
        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        unbound.validate()?;
        let row = |work: &str| -> TestResult<AssistantDecidableResult> {
            Ok(AssistantDecidableResult {
                target: AssistantResultTarget::Contribution {
                    work: WorkId::try_from_str(work)?,
                },
                title: None,
                from: Some(AssistantInstanceId::parse("other")?),
                server: None,
                updated_at: Timestamp::UNIX_EPOCH,
                requires_owner_acceptance: true,
            })
        };
        let answer = |rows, partial| {
            result(
                &request,
                AssistantResultDecisionResult::List { rows, partial },
            )
        };
        let listed = answer(vec![row("work:1")?, row("work:2")?], false)?;
        listed.validate_for(&request)?;
        let copy: AssistantResultDecisionReply =
            serde_json::from_str(&serde_json::to_string(&listed)?)?;
        assert!(copy == listed);
        answer(vec![], true)?.validate_for(&request)?;

        let twice = answer(vec![row("work:1")?, row("work:1")?], false)?;
        assert!(twice.validate_for(&request).is_err());
        let foreign = answer(vec![row("not a work id/..")?], false)?;
        assert!(foreign.validate_for(&request).is_err());
        let many = (0..=ASSISTANT_DECISION_PAGE)
            .map(|index| row(&format!("work:{index}")))
            .collect::<TestResult<Vec<_>>>()?;
        answer(many[1..].to_vec(), true)?.validate_for(&request)?;
        assert!(answer(many, true)?.validate_for(&request).is_err());
        for title in ["", "two\nlines", &"a".repeat(TITLE_BYTES + 1)] {
            let mut bad = row("work:1")?;
            bad.title = Some(title.into());
            assert!(answer(vec![bad], false)?.validate_for(&request).is_err());
        }
        let mut future = row("work:1")?;
        future.updated_at = at(1)?;
        assert!(answer(vec![future], false)?.validate_for(&request).is_err());

        let mut injected = json!(listed);
        injected["result"]["rows"][0]["path"] = json!("/private");
        assert!(serde_json::from_value::<AssistantResultDecisionReply>(injected).is_err());
        let action = json!({"kind":"list","query":"text"});
        assert!(serde_json::from_value::<AssistantResultDecisionAction>(action).is_err());
        let inspect = select(AssistantResultDecisionAction::Inspect { target: target()? })?;
        assert!(listed.validate_for(&inspect).is_err());
        Ok(())
    }

    #[test]
    fn content_fits_its_target_and_missing_content_stays_unknown() -> TestResult {
        let shown = |target: AssistantResultTarget, content| -> TestResult<bool> {
            let request = select(AssistantResultDecisionAction::Inspect {
                target: target.clone(),
            })?;
            let answer = result(
                &request,
                AssistantResultDecisionResult::View {
                    target,
                    result: reference(b"result"),
                    requires_owner_acceptance: true,
                    current: None,
                    history: vec![],
                    content,
                },
            )?;
            let wire = serde_json::to_string(&answer)?;
            assert!(serde_json::from_str::<AssistantResultDecisionReply>(&wire)? == answer);
            Ok(answer.validate_for(&request).is_ok())
        };
        let received = || -> TestResult<AssistantResultTarget> {
            Ok(AssistantResultTarget::Contribution {
                work: WorkId::try_from_str("work:1")?,
            })
        };
        assert!(shown(target()?, None)?);
        assert!(shown(target()?, Some(cycle("Read\nboth", &["a", "b"])))?);
        assert!(!shown(target()?, Some(cycle(" ", &["a"])))?);
        assert!(!shown(target()?, Some(cycle("Read", &["a", "a"])))?);
        assert!(!shown(target()?, Some(cycle("Read", &["a\nb"])))?);
        assert!(!shown(
            target()?,
            Some(cycle(&"a".repeat(OBJECTIVE_BYTES + 1), &["a"]))
        )?);
        assert!(!shown(target()?, Some(contribution(None)?))?);
        assert!(!shown(received()?, Some(cycle("Read", &["a"])))?);
        assert!(shown(received()?, Some(contribution(None)?))?);
        let output = json!({"findings":["One finding"]});
        assert!(shown(received()?, Some(contribution(Some(output))?))?);
        let output = json!({"findings":["\u{202e}reversed"]});
        assert!(!shown(received()?, Some(contribution(Some(output))?))?);

        let older = json!({
            "kind":"view", "target":target()?, "result":reference(b"result"),
            "requires_owner_acceptance":true
        });
        let AssistantResultDecisionResult::View { content, .. } = serde_json::from_value(older)?
        else {
            return Err("view".into());
        };
        assert!(content.is_none());
        let mut injected = json!(cycle("Read", &["a"]));
        injected["read_targets"] = json!(["/private"]);
        assert!(serde_json::from_value::<AssistantResultContent>(injected).is_err());
        Ok(())
    }

    fn received(work: &str) -> TestResult<AssistantResultTarget> {
        Ok(AssistantResultTarget::Contribution {
            work: WorkId::try_from_str(work)?,
        })
    }

    fn peer(work: &str) -> TestResult<AssistantResultTarget> {
        Ok(AssistantResultTarget::Peer {
            work: WorkId::try_from_str(work)?,
        })
    }

    #[test]
    fn results_of_other_servers_reach_only_clients_that_ask_for_them() -> TestResult {
        use AssistantResultDecisionAction as A;
        let row = |target, server: Option<&str>| -> TestResult<AssistantDecidableResult> {
            Ok(AssistantDecidableResult {
                target,
                title: None,
                from: Some(AssistantInstanceId::parse("other")?),
                server: server.map(|name| NodeId::try_from_str(name)).transpose()?,
                updated_at: Timestamp::UNIX_EPOCH,
                requires_owner_acceptance: true,
            })
        };
        let accepted = |action, rows| -> TestResult<bool> {
            let mut request = select(action)?;
            let list = AssistantResultDecisionResult::List {
                rows,
                partial: false,
            };
            let answer = result(&request, list)?;
            // Like the first list, this needs no earlier revision.
            request.sharing_revision = None;
            request.validate()?;
            assert!(!request.action.writes());
            Ok(answer.validate_for(&request).is_ok())
        };
        let foreign = || row(peer("work:1")?, Some("second-server"));
        assert!(!accepted(A::List {}, vec![foreign()?])?);
        assert!(accepted(A::ListAll {}, vec![foreign()?])?);
        let local = || row(received("work:1")?, None);
        assert!(accepted(A::List {}, vec![local()?])?);
        assert!(accepted(A::ListAll {}, vec![local()?, foreign()?])?);
        // The server is named exactly for work of another one.
        for wrong in [
            row(peer("work:1")?, None)?,
            row(peer("work:1")?, Some("two\nlines"))?,
            row(received("work:1")?, Some("second-server"))?,
        ] {
            assert!(!accepted(A::ListAll {}, vec![wrong])?);
        }
        assert_eq!(
            json!(local()?),
            json!({
                "target": {"kind": "contribution", "work": "work:1"}, "from": "other",
                "updated_at": Timestamp::UNIX_EPOCH, "requires_owner_acceptance": true,
            })
        );
        assert_eq!(json!(A::ListAll {}), json!({"kind": "list_all"}));
        let action = json!({"kind":"list_all","query":"text"});
        assert!(serde_json::from_value::<A>(action).is_err());
        Ok(())
    }

    #[test]
    fn a_missing_result_is_named_only_for_another_server() -> TestResult {
        use AssistantResultDecisionAction as A;
        let accepted = |action, target, reason| -> TestResult<bool> {
            let request = select(action)?;
            let answer = AssistantResultDecisionResult::Unavailable { target, reason };
            Ok(result(&request, answer)?.validate_for(&request).is_ok())
        };
        for gap in [
            AssistantResultGap::Missing,
            AssistantResultGap::Damaged,
            AssistantResultGap::Unconfirmed,
            AssistantResultGap::Open,
            AssistantResultGap::Failed,
            AssistantResultGap::Cancelled,
        ] {
            let target = peer("work:1")?;
            for action in [
                A::Inspect {
                    target: target.clone(),
                },
                A::Compare {
                    target: target.clone(),
                },
            ] {
                assert!(accepted(action.clone(), target.clone(), Some(gap))?);
                assert!(!accepted(action.clone(), target.clone(), None)?);
                assert!(!accepted(action, peer("work:2")?, Some(gap))?);
            }
        }
        for target in [target()?, received("work:1")?] {
            let inspect = A::Inspect {
                target: target.clone(),
            };
            assert!(accepted(inspect.clone(), target.clone(), None)?);
            assert!(!accepted(
                inspect,
                target.clone(),
                Some(AssistantResultGap::Missing)
            )?);
            // An older client reads exactly the answer that it knows.
            assert_eq!(
                json!(AssistantResultDecisionResult::Unavailable {
                    target: target.clone(),
                    reason: None,
                }),
                json!({"kind": "unavailable", "target": target})
            );
        }
        let cycle = select(A::Compare { target: target()? })?;
        assert!(cycle.validate().is_err());
        Ok(())
    }

    #[test]
    fn a_result_of_another_server_shows_its_sender_state_and_receipt() -> TestResult {
        let accepted =
            |target: AssistantResultTarget, changes: serde_json::Value| -> TestResult<bool> {
                let request = select(AssistantResultDecisionAction::Inspect {
                    target: target.clone(),
                })?;
                let mut content = json!({
                    "kind": "peer", "from": "other", "server": "second-server",
                    "work_kind": "analysis", "state": "completed",
                    "receipt": ContentDigest::of(b"receipt"),
                    "untrusted_output": {"findings": ["One finding"]},
                });
                for (name, value) in changes.as_object().ok_or("changes")? {
                    content[name] = value.clone();
                }
                let content: AssistantResultContent = serde_json::from_value(content)?;
                let answer = result(
                    &request,
                    AssistantResultDecisionResult::View {
                        target,
                        result: reference(b"result"),
                        requires_owner_acceptance: true,
                        current: None,
                        history: vec![],
                        content: Some(content),
                    },
                )?;
                let wire = serde_json::to_string(&answer)?;
                assert!(serde_json::from_str::<AssistantResultDecisionReply>(&wire)? == answer);
                Ok(answer.validate_for(&request).is_ok())
            };
        assert!(accepted(peer("work:1")?, json!({}))?);
        assert!(accepted(
            peer("work:1")?,
            json!({"untrusted_output": null})
        )?);
        for wrong in [
            json!({"state": "outcome_unknown"}),
            json!({"work_kind": "verify_artifact"}),
            json!({"server": " second-server"}),
            json!({"receipt": "00".repeat(32)}),
            json!({"untrusted_output": {"findings": ["\u{202e}reversed"]}}),
            json!({"untrusted_output": {"findings": ["a".repeat(1025)]}}),
        ] {
            assert!(!accepted(peer("work:1")?, wrong)?);
        }
        assert!(!accepted(received("work:1")?, json!({}))?);
        assert!(accepted(peer("work:1")?, json!({"path": "/private"})).is_err());

        let request = select(AssistantResultDecisionAction::Inspect {
            target: peer("work:1")?,
        })?;
        let local = AssistantResultDecisionResult::View {
            target: peer("work:1")?,
            result: reference(b"result"),
            requires_owner_acceptance: true,
            current: None,
            history: vec![],
            content: Some(contribution(None)?),
        };
        assert!(result(&request, local)?.validate_for(&request).is_err());
        assert_eq!(
            json!(contribution(None)?),
            json!({"kind": "contribution", "from": "other"})
        );
        Ok(())
    }

    #[test]
    fn a_comparison_names_every_author_server_and_missing_result() -> TestResult {
        let rows = json!([
            {
                "target": {"kind": "contribution", "work": "work:1"}, "from": "other",
                "outcomes": ["met"],
                "untrusted_output": {
                    "findings": ["One finding"],
                    "checks": [{"criterion": "Times fit", "outcome": "met"}],
                },
            },
            {
                "target": {"kind": "peer", "work": "work:1"}, "from": "other",
                "server": "second-server", "outcomes": ["not_met"],
            },
            {
                "target": {"kind": "peer", "work": "work:2"}, "from": "other",
                "server": "third-server", "gap": "damaged",
            },
        ]);
        let request = select(AssistantResultDecisionAction::Compare {
            target: peer("work:1")?,
        })?;
        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        unbound.validate()?;
        assert!(!unbound.action.writes());
        let accepted =
            |criteria: serde_json::Value, rows: &serde_json::Value| -> TestResult<bool> {
                let compared: AssistantResultDecisionResult = serde_json::from_value(json!({
                    "kind": "compared", "target": {"kind": "peer", "work": "work:1"},
                    "criteria": criteria, "rows": rows, "partial": false,
                }))?;
                let answer = result(&request, compared)?;
                let wire = serde_json::to_string(&answer)?;
                assert!(serde_json::from_str::<AssistantResultDecisionReply>(&wire)? == answer);
                Ok(answer.validate_for(&request).is_ok())
            };
        let criteria = || json!(["Times fit"]);
        assert!(accepted(criteria(), &rows)?);
        for (pointer, value) in [
            // A gap has neither outcomes nor a text, and a result has all.
            ("/1/outcomes", json!([])),
            ("/2/outcomes", json!(["met"])),
            ("/2/untrusted_output", json!({"findings": ["One finding"]})),
            // The text and the outcomes say the same.
            ("/0/outcomes", json!(["not_met"])),
            ("/0/untrusted_output/checks", json!([])),
            ("/0/server", json!("second-server")),
            ("/1/server", json!(null)),
            // One target twice, and the asked one missing.
            ("/2/target/work", json!("work:1")),
            ("/1/target/work", json!("work:3")),
            (
                "/0/target",
                json!({"kind": "cycle", "trigger": "daily", "work": "work:1"}),
            ),
        ] {
            let mut wrong = rows.clone();
            let (parent, name) = pointer.rsplit_once('/').ok_or("pointer")?;
            wrong.pointer_mut(parent).ok_or("field")?[name] = value;
            assert!(!accepted(criteria(), &wrong)?, "{pointer}");
        }
        for wrong in [
            json!([]),
            json!([" "]),
            json!(["Times fit", "Times fit"]),
            json!(["a".repeat(CRITERION_BYTES + 1)]),
        ] {
            assert!(!accepted(wrong, &rows)?);
        }
        assert!(!accepted(criteria(), &json!([]))?);
        let many: Vec<_> = (1..=ASSISTANT_TASK_RECIPIENTS + 1)
            .map(|index| {
                json!({
                    "target": {"kind": "peer", "work": format!("work:{index}")},
                    "from": "other", "server": "second-server", "gap": "open",
                })
            })
            .collect();
        assert!(accepted(
            criteria(),
            &json!(many[..ASSISTANT_TASK_RECIPIENTS])
        )?);
        assert!(!accepted(criteria(), &json!(many))?);
        let mut injected = rows.clone();
        injected[0]["brief"] = json!("Compare both routes");
        assert!(accepted(criteria(), &injected).is_err());

        let other = select(AssistantResultDecisionAction::Compare {
            target: peer("work:9")?,
        })?;
        let compared: AssistantResultDecisionResult = serde_json::from_value(json!({
            "kind": "compared", "target": {"kind": "peer", "work": "work:1"},
            "criteria": ["Times fit"], "rows": rows, "partial": false,
        }))?;
        assert!(result(&other, compared)?.validate_for(&other).is_err());
        Ok(())
    }

    #[test]
    fn clarification_needs_a_bounded_note() -> TestResult {
        let accepted = |decision, note: Option<String>| -> TestResult<bool> {
            let mut change = change(0)?;
            change.decision = decision;
            change.note = note;
            Ok(select(AssistantResultDecisionAction::Preview { change })?
                .validate()
                .is_ok())
        };
        let ask = AssistantResultDecision::ClarificationRequested;
        assert!(accepted(ask, Some("Which line?".into()))?);
        assert!(!accepted(ask, None)?);
        assert!(!accepted(ask, Some(" \n".into()))?);
        assert!(!accepted(
            AssistantResultDecision::Rejected,
            Some("a".repeat(ASSISTANT_DECISION_NOTE_BYTES + 1))
        )?);
        Ok(())
    }
}
