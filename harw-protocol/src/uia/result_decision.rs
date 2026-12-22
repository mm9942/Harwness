//! The owner's decision on one exact verified result. No result text, path,
//! follow-up task, actor, owner or tenant can enter a request. A decision
//! merges, publishes, reruns and grants nothing, and asking for clarification
//! sends no message. A changed result never inherits an earlier decision.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError, activity_work_id,
    notebook2::{digest_set, filled, fresh, token},
    scope_id,
};

pub const ASSISTANT_DECISION_NOTE_BYTES: usize = 1024;
pub const ASSISTANT_DECISION_HISTORY: usize = 8;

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
}

impl AssistantResultTarget {
    fn valid(&self) -> bool {
        match self {
            Self::Cycle { trigger, work } => {
                scope_id(trigger.as_str()) && activity_work_id(work.as_str())
            }
            Self::Contribution { work } => activity_work_id(work.as_str()),
        }
    }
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
    Inspect {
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
    /// Obtained by an Inspect, then bound to every other action.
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
            A::Inspect { target } => target.valid(),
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
    },
    /// There is no verified result to decide on. This is not a rejection.
    Unavailable {
        target: AssistantResultTarget,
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
            (
                A::Inspect { target },
                R::View {
                    target: found,
                    result,
                    requires_owner_acceptance,
                    current,
                    history,
                },
            ) => {
                found == target
                    && view_valid(
                        result,
                        *requires_owner_acceptance,
                        current.as_ref(),
                        history,
                        self.checked_at,
                    )
            }
            (A::Inspect { target }, R::Unavailable { target: found }) => found == target,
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
        let missing = AssistantResultDecisionResult::Unavailable { target: target()? };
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
