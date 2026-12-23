//! Questions and approvals that the selected assistant's own background work
//! waits for. The answer right is granted separately and is reported only
//! here. No tool approval, actor or changed scope can enter this channel.
//!
//! # Contract for clients
//!
//! - The list is its own section and is never mixed with messages. It needs
//!   the right to observe activity. `can_answer` reports the answer right.
//!   Without that right the list stays readable and shows no actions. The v1
//!   permission reply does not report the right.
//! - Only pauses of the assistant's own WorkDriver jobs are listed. A pause
//!   which the owner made belongs to the resume of the work control. Device
//!   access requests have their own channel and never appear here.
//! - The approval ID commits to everything the row shows and to the exact
//!   stored pause. It is valid for every device with the answer right and
//!   works once. A stale, repeated or foreign ID gets `Conflict` and changes
//!   nothing, also when the same device repeats its own answer.
//! - A row with `local_only` has no ID and no button. It says that the owner
//!   answers on the coordinator. Clients render reasons, kinds, effects and
//!   states from their own resources.
//! - `RecheckOnly` means that nobody reads a note, so clients hide the note
//!   field. A denial ends the job and never carries a note.
//! - `Answered` with `Approve` and the state `Approved` mean that the decision
//!   is recorded, not that the work already continues.
//! - After a lost reply or `Unconfirmed` a client reads with `Inspect` and
//!   never sends the answer again. `Pending` proves that nothing was recorded,
//!   and the owner may then decide anew.
//! - `Closed` means that exactly this question is no longer open and that no
//!   decision of this channel belongs to it. An ID which this assistant does
//!   not know gets the same state. `Unknown` is shown as unknown, never as a
//!   success or a failure.
//! - `Protected` means that this device has no answer right. `pending` counts
//!   all open entries, also the local ones. None means not countable, not zero.

use std::{collections::HashSet, num::NonZeroU64};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    notices::{body, cursor, label, page, token},
    work_list::work_handle,
};

pub const ASSISTANT_APPROVALS_PAGE: u8 = 8;
pub const ASSISTANT_APPROVAL_QUESTION_BYTES: usize = 8192;
pub const ASSISTANT_APPROVAL_SCOPE_BYTES: usize = 1024;
pub const ASSISTANT_APPROVAL_NOTE_BYTES: usize = 4096;
/// Titles, questions, workspaces and scopes of one page together.
pub const ASSISTANT_APPROVALS_PAGE_TEXT_BYTES: usize = 16 * 1024;

/// `{work}@{digest}`, where the digest commits to the exact displayed pause.
/// A work handle alone never identifies an approval.
pub(super) fn approval_id(value: &str) -> bool {
    value
        .split_once('@')
        .is_some_and(|(work, digest)| work_handle(work) && token(digest))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantApprovalKind {
    Question,
    Approval,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantApprovalDecision {
    Approve,
    Deny,
}

/// What an approval does with the note.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantApprovalEffect {
    /// The note reaches the workers of the continued job.
    NoteToWorkers,
    /// The job only rechecks its prerequisites. No worker reads the note.
    RecheckOnly,
}

/// Why this pause can be answered only on the coordinator.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantApprovalLocalReason {
    QuestionIncomplete,
    QuestionTooLong,
    LaunchUnbound,
    /// The time budget of the job is used up, so no approval can continue it.
    Expired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantApprovalState {
    Pending,
    Approved,
    Denied,
    /// Ended without a decision that can be attributed to this approval.
    Closed,
    /// An answer was begun and its outcome cannot be proven.
    Unknown,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantApprovalRow {
    pub work: String,
    /// Present for exactly the rows without `local_only`. A question that had
    /// to be shortened or cleaned is not complete and never carries an ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_only: Option<AssistantApprovalLocalReason>,
    pub kind: AssistantApprovalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub question: String,
    /// Display name of the workspace, never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Exact scope of the answer. None means unknown, then the row is local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// None means the effect was not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<AssistantApprovalEffect>,
    pub created_at: Timestamp,
    /// None means no expiry was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

impl AssistantApprovalRow {
    /// Whether this row alone can be part of a page. One invalid row voids the
    /// whole reply, so the host checks each of them first.
    #[must_use]
    pub fn valid(&self, checked_at: Timestamp) -> bool {
        let answer = match (self.approval_id.as_deref(), self.local_only) {
            (Some(id), None) => {
                approval_id(id)
                    && id
                        .strip_prefix(self.work.as_str())
                        .is_some_and(|rest| rest.starts_with('@'))
                    && self.scope.is_some()
                    && self.expires_at.is_none_or(|time| time > checked_at)
            }
            (None, Some(_)) => true,
            _ => false,
        };
        answer
            && work_handle(&self.work)
            && self.title.as_deref().is_none_or(label)
            && body(&self.question, ASSISTANT_APPROVAL_QUESTION_BYTES)
            && self.workspace.as_deref().is_none_or(label)
            && self
                .scope
                .as_deref()
                .is_none_or(|scope| body(scope, ASSISTANT_APPROVAL_SCOPE_BYTES))
            && self.created_at <= checked_at
    }

    /// The share of this row in [`ASSISTANT_APPROVALS_PAGE_TEXT_BYTES`].
    #[must_use]
    pub fn text_bytes(&self) -> usize {
        self.question.len()
            + [&self.title, &self.workspace, &self.scope]
                .into_iter()
                .map(|text| text.as_deref().map_or(0, str::len))
                .sum::<usize>()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantApprovalsAction {
    Page {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u8,
    },
    /// Read the state after a lost reply. An answer is never sent again.
    Inspect { approval_id: String },
    /// The ID commits to the exact displayed pause and works once, so it
    /// takes the place of a separate review token.
    Answer {
        approval_id: String,
        decision: AssistantApprovalDecision,
        /// Only with `Approve`. Nobody would read the note of a denial.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

impl AssistantApprovalsAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Answer { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantApprovalsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantApprovalsAction,
}

impl AssistantApprovalsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantApprovalsAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Page { after, limit } => {
                (1..=ASSISTANT_APPROVALS_PAGE).contains(limit)
                    && after.as_deref().is_none_or(cursor)
            }
            Inspect { approval_id: id } => approval_id(id),
            Answer {
                approval_id: id,
                decision,
                note,
            } => {
                approval_id(id)
                    && (*decision == AssistantApprovalDecision::Approve || note.is_none())
                    && note
                        .as_deref()
                        .is_none_or(|note| body(note, ASSISTANT_APPROVAL_NOTE_BYTES))
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantApprovalsResult {
    Page {
        rows: Vec<AssistantApprovalRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        /// None means the bounded scan could not count them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<u32>,
    },
    State {
        approval_id: String,
        state: AssistantApprovalState,
        /// None means the time was not recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decided_at: Option<Timestamp>,
    },
    Answered {
        approval_id: String,
        decision: AssistantApprovalDecision,
    },
    /// The pause is no longer the displayed one. Nothing was changed.
    Conflict {
        approval_id: String,
    },
    /// The decision may or may not be recorded. It is read with `Inspect`.
    Unconfirmed {
        approval_id: String,
    },
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantApprovalsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    /// This device holds the separately granted answer right.
    pub can_answer: bool,
    pub result: AssistantApprovalsResult,
}

impl AssistantApprovalsReply {
    pub fn validate_for(
        &self,
        request: &AssistantApprovalsRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantApprovalState as S;
        use AssistantApprovalsAction as A;
        use AssistantApprovalsResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Page { after, limit },
                R::Page {
                    rows,
                    next,
                    pending,
                },
            ) => {
                let mut works = HashSet::new();
                page(
                    rows.len(),
                    usize::from(*limit),
                    after.as_deref(),
                    next.as_deref(),
                ) && rows
                    .iter()
                    .all(|row| row.valid(self.checked_at) && works.insert(row.work.as_str()))
                    && rows
                        .iter()
                        .map(AssistantApprovalRow::text_bytes)
                        .sum::<usize>()
                        <= ASSISTANT_APPROVALS_PAGE_TEXT_BYTES
                    && pending.is_none_or(|count| {
                        usize::try_from(count).is_ok_and(|count| count >= rows.len())
                    })
            }
            (
                A::Inspect { approval_id: id },
                R::State {
                    approval_id: found,
                    state,
                    decided_at,
                },
            ) => {
                found == id
                    && decided_at.is_none_or(|time| {
                        matches!(state, S::Approved | S::Denied) && time <= self.checked_at
                    })
            }
            (
                A::Answer {
                    approval_id: id,
                    decision,
                    ..
                },
                R::Answered {
                    approval_id: found,
                    decision: recorded,
                },
            ) => self.can_answer && found == id && recorded == decision,
            (
                A::Answer {
                    approval_id: id, ..
                },
                R::Conflict { approval_id: found },
            ) => found == id,
            (
                A::Answer {
                    approval_id: id, ..
                },
                R::Unconfirmed { approval_id: found },
            ) => self.can_answer && found == id,
            (A::Answer { .. }, R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{
        TestResult, at, bindings, fits, request, round, strict, wide,
    };
    use serde_json::Value;

    fn id(work: &str) -> String {
        format!("{work}@{}", "cd".repeat(32))
    }

    fn select(action: AssistantApprovalsAction) -> TestResult<AssistantApprovalsRequest> {
        Ok(serde_json::from_value(request(None, &action))?)
    }

    fn list() -> AssistantApprovalsAction {
        AssistantApprovalsAction::Page {
            after: None,
            limit: ASSISTANT_APPROVALS_PAGE,
        }
    }

    fn row(work: &str) -> TestResult<AssistantApprovalRow> {
        Ok(AssistantApprovalRow {
            work: work.into(),
            approval_id: Some(id(work)),
            local_only: None,
            kind: AssistantApprovalKind::Approval,
            title: Some("Release notes".into()),
            question: "Continue with the draft?".into(),
            workspace: Some("notes".into()),
            scope: Some("One continuation of this job".into()),
            effect: Some(AssistantApprovalEffect::NoteToWorkers),
            created_at: at(10)?,
            expires_at: Some(at(500)?),
        })
    }

    fn reply(
        request: &AssistantApprovalsRequest,
        result: AssistantApprovalsResult,
    ) -> TestResult<AssistantApprovalsReply> {
        Ok(AssistantApprovalsReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            can_answer: true,
            result,
        })
    }

    #[test]
    fn a_row_is_either_answerable_by_its_exact_id_or_local() -> TestResult {
        let request = select(list())?;
        let rows_valid = |rows, pending| -> TestResult<bool> {
            let result = AssistantApprovalsResult::Page {
                rows,
                next: None,
                pending,
            };
            Ok(reply(&request, result)?.validate_for(&request).is_ok())
        };
        let valid = row("job")?;
        let answer = reply(
            &request,
            AssistantApprovalsResult::Page {
                rows: vec![valid.clone()],
                next: None,
                pending: None,
            },
        )?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action"])?;
        strict(&answer, &["", "/result", "/result/rows/0"])?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantApprovalsReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;
        assert!(rows_valid(vec![valid.clone()], Some(1))?);
        assert!(!rows_valid(vec![valid.clone()], Some(0))?);
        assert!(!rows_valid(vec![valid.clone(), valid.clone()], None)?);

        let mut both = valid.clone();
        both.local_only = Some(AssistantApprovalLocalReason::QuestionIncomplete);
        assert!(!rows_valid(vec![both.clone()], None)?);
        both.approval_id = None;
        assert!(rows_valid(vec![both.clone()], None)?);
        // A used-up job may have ended its time before the page was read.
        both.local_only = Some(AssistantApprovalLocalReason::Expired);
        both.expires_at = Some(at(50)?);
        assert!(rows_valid(vec![both.clone()], None)?);
        both.local_only = None;
        assert!(!rows_valid(vec![both], None)?);
        for foreign in [id("other"), id("jo"), "job".into(), "job@short".into()] {
            let mut wrong = valid.clone();
            wrong.approval_id = Some(foreign);
            assert!(!rows_valid(vec![wrong], None)?);
        }
        let mut unscoped = valid.clone();
        unscoped.scope = None;
        assert!(!rows_valid(vec![unscoped], None)?);
        let mut expired = valid;
        expired.expires_at = Some(at(100)?);
        assert!(!rows_valid(vec![expired], None)?);
        Ok(())
    }

    #[test]
    fn an_answer_needs_the_right_and_the_same_id() -> TestResult {
        let request = select(AssistantApprovalsAction::Answer {
            approval_id: id("job"),
            decision: AssistantApprovalDecision::Approve,
            note: Some("Use the short form".into()),
        })?;
        assert!(request.action.writes());
        strict(&request, &["/action"])?;
        let mut answered = reply(
            &request,
            AssistantApprovalsResult::Answered {
                approval_id: id("job"),
                decision: AssistantApprovalDecision::Approve,
            },
        )?;
        answered.validate_for(&request)?;
        assert!(answered.validate_for(&select(list())?).is_err());
        answered.can_answer = false;
        assert!(answered.validate_for(&request).is_err());
        let opposite = reply(
            &request,
            AssistantApprovalsResult::Answered {
                approval_id: id("job"),
                decision: AssistantApprovalDecision::Deny,
            },
        )?;
        assert!(opposite.validate_for(&request).is_err());
        for (work, valid) in [("job", true), ("other", false)] {
            let result = AssistantApprovalsResult::Conflict {
                approval_id: id(work),
            };
            let answer = reply(&request, result)?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
        }

        let bare = select(AssistantApprovalsAction::Answer {
            approval_id: "job".into(),
            decision: AssistantApprovalDecision::Approve,
            note: None,
        })?;
        assert!(bare.validate().is_err());
        Ok(())
    }

    #[test]
    fn a_denial_carries_no_note() -> TestResult {
        use AssistantApprovalDecision::{Approve, Deny};
        for (decision, note, valid) in [
            (Approve, None, true),
            (Approve, Some("Go on"), true),
            (Deny, None, true),
            (Deny, Some("Nobody reads this"), false),
        ] {
            let request = select(AssistantApprovalsAction::Answer {
                approval_id: id("job"),
                decision,
                note: note.map(str::to_owned),
            })?;
            assert_eq!(request.validate().is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn an_unconfirmed_answer_belongs_to_the_same_id_and_right() -> TestResult {
        let unconfirmed = |work| AssistantApprovalsResult::Unconfirmed {
            approval_id: id(work),
        };
        for decision in [
            AssistantApprovalDecision::Approve,
            AssistantApprovalDecision::Deny,
        ] {
            let request = select(AssistantApprovalsAction::Answer {
                approval_id: id("job"),
                decision,
                note: None,
            })?;
            let mut answer = reply(&request, unconfirmed("job"))?;
            answer.validate_for(&request)?;
            answer.can_answer = false;
            assert!(answer.validate_for(&request).is_err());
            assert!(
                reply(&request, unconfirmed("other"))?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let inspect = select(AssistantApprovalsAction::Inspect {
            approval_id: id("job"),
        })?;
        for request in [inspect, select(list())?] {
            assert!(
                reply(&request, unconfirmed("job"))?
                    .validate_for(&request)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn the_added_names_are_fixed_on_the_wire() -> TestResult {
        assert_eq!(
            serde_json::to_value(AssistantApprovalLocalReason::Expired)?,
            "expired"
        );
        assert_eq!(
            serde_json::to_value(AssistantApprovalState::Unknown)?,
            "unknown"
        );
        let result = AssistantApprovalsResult::Unconfirmed {
            approval_id: id("job"),
        };
        assert_eq!(serde_json::to_value(result)?["kind"], "unconfirmed");
        Ok(())
    }

    #[test]
    fn a_decision_time_needs_a_decision() -> TestResult {
        use AssistantApprovalState::*;
        let request = select(AssistantApprovalsAction::Inspect {
            approval_id: id("job"),
        })?;
        for (state, decided_at, valid) in [
            (Pending, None, true),
            (Approved, Some(at(50)?), true),
            (Denied, None, true),
            (Closed, Some(at(50)?), false),
            (Pending, Some(at(50)?), false),
            (Unknown, None, true),
            (Unknown, Some(at(50)?), false),
            (Approved, Some(at(101)?), false),
        ] {
            let result = AssistantApprovalsResult::State {
                approval_id: id("job"),
                state,
                decided_at,
            };
            let answer = reply(&request, result)?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn a_full_escaped_page_fits_one_message() -> TestResult {
        let request: AssistantApprovalsRequest =
            serde_json::from_value(wide(request(None, &list())))?;
        let count = usize::from(ASSISTANT_APPROVALS_PAGE);
        let bytes = ASSISTANT_APPROVALS_PAGE_TEXT_BYTES / count;
        let mut rows = Vec::new();
        for index in 0..count {
            let mut full = row(&format!("{index:0>128}"))?;
            full.title = Some("\"".repeat(256));
            full.workspace = Some("\"".repeat(256));
            full.scope = Some("\"\n".repeat(256));
            full.question = "\"\n".repeat((bytes - 1024) / 2);
            rows.push(full);
        }
        let result = |rows| AssistantApprovalsResult::Page {
            rows,
            next: Some("n".repeat(256)),
            pending: Some(u32::MAX),
        };
        let answer = reply(&request, result(rows.clone()))?;
        answer.validate_for(&request)?;
        fits(&answer)?;
        rows[0].question.push('a');
        let above = reply(&request, result(rows))?;
        assert!(above.validate_for(&request).is_err());
        Ok(())
    }
}
