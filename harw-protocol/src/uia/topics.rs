//! Persistent research topics with competing hypotheses. No actor, owner,
//! tenant, network target, digest or run result can enter a request. A topic
//! grants no egress and starts no run. Saving text cannot settle a
//! hypothesis, and a proposal of the assistant stays one until the owner
//! reviews it with a reason.
//!
//! # Contract
//! Method `assistant.topics`, feature `assistant.topics.v1`.
//!
//! - Access: reading needs the `notebook share` of this device, writing needs
//!   `share --access edit`, shown as `writable`. Only the first `Page` may
//!   omit `sharing_revision`. Every other action repeats the one received.
//! - Create is `Save` with `expected` 0, update is `Save` with the current
//!   revision. `Save` replaces the whole text. A client therefore sends back
//!   every field received with `Get`, including the hypothesis ids and
//!   `row.next_review_at`.
//! - A hypothesis that was reviewed, has evidence or has a proposal cannot be
//!   left out of a `Save`. A changed statement keeps the status, sets
//!   `needs_review` on a reviewed hypothesis and drops its pending proposal.
//! - Pause, close and reopen are `SetState`. A closed topic accepts nothing
//!   else. There is no delete. The [`ASSISTANT_TOPICS`] topics include closed
//!   ones, and each of them can be reopened.
//! - Every write is a `Preview` and then an `Apply` with the identical change
//!   and the received `review` and `review_until`, at most 90 seconds later.
//!   A lost answer to `Apply` is repeated unchanged and returns `replay`.
//! - `Conflict` means that the client has to read again. `Protected` means
//!   that this state does not allow the change: the topic is closed or a limit
//!   is reached, a hypothesis is unknown or was left out, the evidence is a
//!   duplicate or not available, or the text contains credentials.
//! - `AddEvidence` names one measured run by schedule and run id, only from
//!   the schedules of this device. The host adds URL, digest and time.
//! - A `proposal` is only shown beside the status. The owner confirms or
//!   declines it with `ReviewHypothesis`, by choosing a status and a reason.
//!   Keeping the present status declines it.
//! - Withdrawn or expired evidence keeps its row and counts in `unavailable`.
//!   It sets `needs_review` on a hypothesis that had been reviewed and raises
//!   the topic revision without a change by a client. Evidence pages of
//!   different revisions must not be mixed.
//! - `next_review_at` schedules nothing. A topic grants no network access and
//!   no tool.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError, activity_work_id,
    automation::{AssistantEvidenceState, source_url},
    notebook2::{digest_set, filled, fresh, page, token},
    workbench::id_valid,
};

pub const ASSISTANT_TOPICS: u16 = 32;
pub const ASSISTANT_TOPICS_PAGE: usize = 16;
pub const ASSISTANT_TOPIC_QUESTIONS: usize = 8;
pub const ASSISTANT_TOPIC_HYPOTHESES: usize = 8;
pub const ASSISTANT_TOPIC_EVIDENCE: u16 = 32;
pub const ASSISTANT_TOPIC_EVIDENCE_PAGE: usize = 8;
pub const ASSISTANT_TOPIC_HISTORY: usize = 4;
pub const ASSISTANT_TOPIC_GAPS: usize = 8;
pub const ASSISTANT_TOPIC_STOPPING: usize = 8;
const TITLE_BYTES: usize = 256;
const BODY_BYTES: usize = 2048;
const LINE_BYTES: usize = 512;
const REASON_BYTES: usize = 256;

fn lines_valid(lines: &[String], max: usize) -> bool {
    lines.len() <= max && lines.iter().all(|line| filled(line, LINE_BYTES, false))
}

fn reason_valid(reason: &str) -> bool {
    filled(reason, REASON_BYTES, false)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantTopicState {
    Active,
    Paused,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantHypothesisStatus {
    Open,
    Supported,
    Weakened,
    Rejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantEvidenceStance {
    For,
    Against,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantHypothesisActor {
    Owner,
    Assistant,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicHypothesis {
    pub id: String,
    pub statement: String,
}

/// Complete editable text of a topic. It carries no hypothesis status, so
/// saving can never settle, reopen or reject one.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicContent {
    pub title: String,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<AssistantTopicHypothesis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<String>,
    /// A date to look at the topic again. It schedules nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_review_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stopping: Vec<String>,
}

impl AssistantTopicContent {
    fn valid(&self) -> bool {
        filled(&self.title, TITLE_BYTES, false)
            && filled(&self.objective, BODY_BYTES, true)
            && lines_valid(&self.questions, ASSISTANT_TOPIC_QUESTIONS)
            && self.hypotheses.len() <= ASSISTANT_TOPIC_HYPOTHESES
            && self.hypotheses.iter().enumerate().all(|(index, row)| {
                id_valid(&row.id)
                    && filled(&row.statement, LINE_BYTES, false)
                    && !self.hypotheses[..index]
                        .iter()
                        .any(|other| other.id == row.id)
            })
            && self
                .baseline
                .as_deref()
                .is_none_or(|text| filled(text, BODY_BYTES, true))
            && lines_valid(&self.gaps, ASSISTANT_TOPIC_GAPS)
            && lines_valid(&self.stopping, ASSISTANT_TOPIC_STOPPING)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantTopicEdit {
    Save {
        content: Box<AssistantTopicContent>,
    },
    /// Refer to one finished run. The host resolves its URL and digest.
    AddEvidence {
        /// None keeps the evidence on the topic without taking a side.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hypothesis: Option<String>,
        /// Present exactly with a hypothesis.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stance: Option<AssistantEvidenceStance>,
        schedule: String,
        run: WorkId,
    },
    /// The owner's own conclusion. It settles a pending proposal.
    ReviewHypothesis {
        hypothesis: String,
        status: AssistantHypothesisStatus,
        reason: String,
    },
    SetState {
        state: AssistantTopicState,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicChange {
    pub id: String,
    /// Zero creates a new topic and is valid only with `Save`.
    pub expected: u64,
    pub edit: AssistantTopicEdit,
}

impl AssistantTopicChange {
    fn valid(&self) -> bool {
        use AssistantTopicEdit as E;
        id_valid(&self.id)
            && self.expected != u64::MAX
            && (self.expected > 0 || matches!(self.edit, E::Save { .. }))
            && match &self.edit {
                E::Save { content } => content.valid(),
                E::AddEvidence {
                    hypothesis,
                    stance,
                    schedule,
                    run,
                } => {
                    hypothesis.is_some() == stance.is_some()
                        && hypothesis.as_deref().is_none_or(id_valid)
                        && id_valid(schedule)
                        && activity_work_id(run.as_str())
                }
                E::ReviewHypothesis {
                    hypothesis, reason, ..
                } => id_valid(hypothesis) && reason_valid(reason),
                E::SetState { .. } => true,
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantTopicsAction {
    Page {
        offset: u16,
        /// Also include closed topics.
        closed: bool,
    },
    Get {
        id: String,
    },
    Evidence {
        id: String,
        offset: u16,
    },
    Preview {
        change: AssistantTopicChange,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantTopicChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantTopicsAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained on the first page, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantTopicsAction,
}

impl AssistantTopicsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantTopicsAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = match &self.action {
            A::Page { offset, .. } => *offset <= ASSISTANT_TOPICS && (*offset == 0 || bound),
            A::Get { id } => bound && id_valid(id),
            A::Evidence { id, offset } => {
                bound && id_valid(id) && *offset <= ASSISTANT_TOPIC_EVIDENCE
            }
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicRow {
    pub id: String,
    pub revision: u64,
    pub title: String,
    pub state: AssistantTopicState,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_review_at: Option<Timestamp>,
    pub questions: u8,
    pub hypotheses: u8,
    /// All evidence references, including those without a hypothesis.
    pub evidence: u8,
    pub needs_review: bool,
}

impl AssistantTopicRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        id_valid(&self.id)
            && self.revision > 0
            && filled(&self.title, TITLE_BYTES, false)
            && self.updated_at <= checked_at
            && usize::from(self.questions) <= ASSISTANT_TOPIC_QUESTIONS
            && usize::from(self.hypotheses) <= ASSISTANT_TOPIC_HYPOTHESES
            && u16::from(self.evidence) <= ASSISTANT_TOPIC_EVIDENCE
    }
}

/// Status change suggested by the assistant, shown beside the actual status.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHypothesisProposal {
    pub status: AssistantHypothesisStatus,
    pub reason: String,
    pub proposed_at: Timestamp,
}

/// One earlier status, with the time and author of that decision.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHypothesisStep {
    pub status: AssistantHypothesisStatus,
    /// None for the initial status, which needs no reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: Timestamp,
    pub by: AssistantHypothesisActor,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHypothesis {
    pub id: String,
    pub statement: String,
    pub status: AssistantHypothesisStatus,
    /// Reason of the current status. None while it was never reviewed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Present exactly with a reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<Timestamp>,
    pub supporting: u8,
    pub opposing: u8,
    /// How many of these references were withdrawn or expired.
    pub unavailable: u8,
    pub needs_review: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<AssistantHypothesisProposal>,
    /// Previous statuses, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<AssistantHypothesisStep>,
}

impl AssistantHypothesis {
    fn evidence(&self) -> u16 {
        u16::from(self.supporting) + u16::from(self.opposing)
    }

    fn valid(&self, checked_at: Timestamp) -> bool {
        id_valid(&self.id)
            && filled(&self.statement, LINE_BYTES, false)
            && self.reason.is_some() == self.reviewed_at.is_some()
            && self.reason.as_deref().is_none_or(reason_valid)
            && self.reviewed_at.is_none_or(|at| at <= checked_at)
            // Only the initial status needs no reason.
            && (self.reason.is_some()
                || (self.status == AssistantHypothesisStatus::Open && self.history.is_empty()))
            && self.evidence() <= ASSISTANT_TOPIC_EVIDENCE
            && u16::from(self.unavailable) <= self.evidence()
            && self.proposal.as_ref().is_none_or(|proposal| {
                self.needs_review
                    && reason_valid(&proposal.reason)
                    && proposal.proposed_at <= checked_at
            })
            && self.history.len() <= ASSISTANT_TOPIC_HISTORY
            && self.history.iter().all(|step| {
                step.at <= checked_at && step.reason.as_deref().is_none_or(reason_valid)
            })
            && self.history.is_sorted_by(|a, b| a.at >= b.at)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopic {
    pub row: AssistantTopicRow,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<AssistantHypothesis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stopping: Vec<String>,
}

impl AssistantTopic {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.row.valid(checked_at)
            && filled(&self.objective, BODY_BYTES, true)
            && lines_valid(&self.questions, ASSISTANT_TOPIC_QUESTIONS)
            && self
                .baseline
                .as_deref()
                .is_none_or(|text| filled(text, BODY_BYTES, true))
            && lines_valid(&self.gaps, ASSISTANT_TOPIC_GAPS)
            && lines_valid(&self.stopping, ASSISTANT_TOPIC_STOPPING)
            && usize::from(self.row.questions) == self.questions.len()
            && usize::from(self.row.hypotheses) == self.hypotheses.len()
            && self.hypotheses.iter().enumerate().all(|(index, row)| {
                row.valid(checked_at)
                    && (self.row.needs_review || !row.needs_review)
                    && !self.hypotheses[..index]
                        .iter()
                        .any(|other| other.id == row.id)
            })
            // One reference belongs to at most one hypothesis.
            && self
                .hypotheses
                .iter()
                .map(AssistantHypothesis::evidence)
                .sum::<u16>()
                <= u16::from(self.row.evidence)
    }
}

/// Reference to the evidence of one finished run. Withdrawn or expired
/// evidence keeps its reference and no longer supports a conclusion.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stance: Option<AssistantEvidenceStance>,
    pub schedule: String,
    pub run: WorkId,
    pub digest: ContentDigest,
    /// None if the host no longer names the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub observed_at: Timestamp,
    pub state: AssistantEvidenceState,
}

impl AssistantTopicEvidence {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.hypothesis.is_some() == self.stance.is_some()
            && self.hypothesis.as_deref().is_none_or(id_valid)
            && id_valid(&self.schedule)
            && activity_work_id(self.run.as_str())
            && digest_set(&self.digest)
            && self.url.as_deref().is_none_or(source_url)
            && self.observed_at <= checked_at
    }

    fn same_reference(&self, other: &Self) -> bool {
        self.hypothesis == other.hypothesis
            && self.schedule == other.schedule
            && self.run == other.run
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantTopicsResult {
    Topics {
        rows: Vec<AssistantTopicRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Topic {
        topic: Box<AssistantTopic>,
    },
    Evidence {
        id: String,
        /// Topic revision this page belongs to.
        revision: u64,
        rows: Vec<AssistantTopicEvidence>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        id: String,
        revision: u64,
        current_revision: u64,
        replay: bool,
    },
    Conflict {
        id: String,
        /// None if the topic does not exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
    },
    Protected {
        id: String,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTopicsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of the current grant, not of this reply.
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantTopicsResult,
}

impl AssistantTopicsReply {
    pub fn validate_for(&self, request: &AssistantTopicsRequest) -> Result<(), UiaProtocolError> {
        use AssistantTopicsAction as A;
        use AssistantTopicsResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
            || (matches!(request.action, A::Preview { .. } | A::Apply { .. }) && !self.writable)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (A::Page { offset, closed }, R::Topics { rows, next_offset }) => {
                page(
                    *offset,
                    rows.len(),
                    *next_offset,
                    ASSISTANT_TOPICS_PAGE,
                    ASSISTANT_TOPICS,
                ) && rows.iter().enumerate().all(|(index, row)| {
                    row.valid(self.checked_at)
                        && (*closed || row.state != AssistantTopicState::Closed)
                        && !rows[..index].iter().any(|other| other.id == row.id)
                })
            }
            (A::Get { id }, R::Topic { topic }) => {
                &topic.row.id == id && topic.valid(self.checked_at)
            }
            (
                A::Evidence { id, offset },
                R::Evidence {
                    id: found,
                    revision,
                    rows,
                    next_offset,
                },
            ) => {
                found == id
                    && *revision > 0
                    && page(
                        *offset,
                        rows.len(),
                        *next_offset,
                        ASSISTANT_TOPIC_EVIDENCE_PAGE,
                        ASSISTANT_TOPIC_EVIDENCE,
                    )
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid(self.checked_at)
                            && !rows[..index].iter().any(|other| other.same_reference(row))
                    })
            }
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
                    id,
                    revision,
                    current_revision,
                    replay,
                },
            ) => {
                id == &change.id
                    && *revision == change.expected + 1
                    && current_revision >= revision
                    && (*replay || revision == current_revision)
                    && (*replay || fresh(*review_until, self.checked_at))
            }
            (
                A::Preview { change } | A::Apply { change, .. },
                R::Conflict {
                    id,
                    current_revision,
                },
            ) => id == &change.id && current_revision.is_none_or(|revision| revision > 0),
            (A::Preview { change } | A::Apply { change, .. }, R::Protected { id }) => {
                id == &change.id
            }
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

    fn select(action: AssistantTopicsAction) -> TestResult<AssistantTopicsRequest> {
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
        request: &AssistantTopicsRequest,
        result: AssistantTopicsResult,
    ) -> TestResult<AssistantTopicsReply> {
        Ok(AssistantTopicsReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::MAX,
            writable: true,
            result,
        })
    }

    fn content() -> AssistantTopicContent {
        AssistantTopicContent {
            title: "Rail strike".into(),
            objective: "Find out\nif trains run".into(),
            questions: vec!["Which lines?".into()],
            hypotheses: vec![AssistantTopicHypothesis {
                id: "h1".into(),
                statement: "The strike is called off".into(),
            }],
            baseline: None,
            gaps: vec![],
            next_review_at: None,
            stopping: vec!["Trip is over".into()],
        }
    }

    fn save(expected: u64) -> AssistantTopicChange {
        AssistantTopicChange {
            id: "rail".into(),
            expected,
            edit: AssistantTopicEdit::Save {
                content: Box::new(content()),
            },
        }
    }

    fn row() -> AssistantTopicRow {
        AssistantTopicRow {
            id: "rail".into(),
            revision: 2,
            title: "Rail strike".into(),
            state: AssistantTopicState::Active,
            updated_at: Timestamp::UNIX_EPOCH,
            next_review_at: None,
            questions: 1,
            hypotheses: 1,
            evidence: 3,
            needs_review: true,
        }
    }

    fn topic() -> AssistantTopic {
        AssistantTopic {
            row: row(),
            objective: "Find out".into(),
            questions: vec!["Which lines?".into()],
            hypotheses: vec![AssistantHypothesis {
                id: "h1".into(),
                statement: "The strike is called off".into(),
                status: AssistantHypothesisStatus::Open,
                reason: None,
                reviewed_at: None,
                supporting: 2,
                opposing: 1,
                unavailable: 1,
                needs_review: true,
                proposal: Some(AssistantHypothesisProposal {
                    status: AssistantHypothesisStatus::Supported,
                    reason: "Two operators confirm it".into(),
                    proposed_at: Timestamp::UNIX_EPOCH,
                }),
                history: vec![],
            }],
            baseline: None,
            gaps: vec![],
            stopping: vec![],
        }
    }

    #[test]
    fn applied_topic_is_bound_to_scope_revisions_and_review() -> TestResult {
        let request = select(AssistantTopicsAction::Apply {
            change: save(0),
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        let applied = |replay| AssistantTopicsResult::Applied {
            id: "rail".into(),
            revision: 1,
            current_revision: 1,
            replay,
        };
        let answer = result(&request, applied(false))?;
        answer.validate_for(&request)?;
        let copy: AssistantTopicsRequest = serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantTopicsReply = serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in ["", "/action", "/action/change", "/action/change/edit"] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantTopicsRequest>(injected).is_err());
            }
        }
        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        unbound.action = AssistantTopicsAction::Page {
            offset: 0,
            closed: false,
        };
        unbound.validate()?;
        unbound.action = AssistantTopicsAction::Page {
            offset: 16,
            closed: false,
        };
        assert!(unbound.validate().is_err());
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantTopicsReply>(wrong)?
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
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantTopicsAction::Apply {
                change: save(0),
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }
        let mut late = answer;
        late.checked_at = at(500)?;
        assert!(late.validate_for(&request).is_err());
        late.result = applied(true);
        late.validate_for(&request)?;

        let preview = select(AssistantTopicsAction::Preview { change: save(0) })?;
        for (seconds, accepted) in [(90, true), (91, false)] {
            let review = AssistantTopicsResult::Review {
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
    fn saving_text_never_settles_a_hypothesis() -> TestResult {
        let mut settled = json!(content());
        settled["hypotheses"][0]["status"] = json!("supported");
        assert!(serde_json::from_value::<AssistantTopicContent>(settled).is_err());
        let mut settled = json!(content());
        settled["status"] = json!("supported");
        assert!(serde_json::from_value::<AssistantTopicContent>(settled).is_err());

        let accepted = |expected, edit| -> TestResult<bool> {
            Ok(select(AssistantTopicsAction::Preview {
                change: AssistantTopicChange {
                    id: "rail".into(),
                    expected,
                    edit,
                },
            })?
            .validate()
            .is_ok())
        };
        let review = |reason: &str| AssistantTopicEdit::ReviewHypothesis {
            hypothesis: "h1".into(),
            status: AssistantHypothesisStatus::Rejected,
            reason: reason.into(),
        };
        assert!(accepted(1, review("Trains are cancelled"))?);
        assert!(!accepted(1, review(" "))?);
        assert!(!accepted(0, review("Trains are cancelled"))?);
        let run = WorkId::try_from_str("work:1")?;
        let evidence = |hypothesis: Option<&str>, stance| AssistantTopicEdit::AddEvidence {
            hypothesis: hypothesis.map(str::to_owned),
            stance,
            schedule: "watch".into(),
            run: run.clone(),
        };
        let stance = Some(AssistantEvidenceStance::Against);
        assert!(accepted(1, evidence(Some("h1"), stance))?);
        assert!(accepted(1, evidence(None, None))?);
        assert!(!accepted(1, evidence(Some("h1"), None))?);
        assert!(!accepted(1, evidence(None, stance))?);
        Ok(())
    }

    #[test]
    fn topic_detail_marks_proposals_and_matches_its_counters() -> TestResult {
        let request = select(AssistantTopicsAction::Get { id: "rail".into() })?;
        let accepted = |topic| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantTopicsResult::Topic {
                    topic: Box::new(topic),
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        assert!(accepted(topic())?);
        for (pointer, value) in [
            ("/hypotheses/0/needs_review", json!(false)),
            ("/row/needs_review", json!(false)),
            ("/row/questions", json!(0)),
            ("/row/hypotheses", json!(2)),
            ("/row/evidence", json!(2)),
            ("/hypotheses/0/unavailable", json!(4)),
            ("/hypotheses/0/supporting", json!(32)),
            ("/hypotheses/0/proposal/reason", json!("")),
            ("/hypotheses/0/status", json!("supported")),
        ] {
            let mut wrong = json!(topic());
            *wrong.pointer_mut(pointer).ok_or("field")? = value;
            assert!(!accepted(serde_json::from_value(wrong)?)?, "{pointer}");
        }
        let plain = json!(topic());
        assert!(
            plain["hypotheses"][0].get("reason").is_none()
                && plain["hypotheses"][0].get("reviewed_at").is_none()
        );
        assert!(serde_json::from_value::<AssistantTopic>(plain)? == topic());
        let mut long = topic();
        long.hypotheses[0].reason = Some("Checked again".into());
        assert!(!accepted(long.clone())?);
        long.hypotheses[0].reviewed_at = Some(at(1)?);
        assert!(!accepted(long.clone())?);
        long.hypotheses[0].reviewed_at = Some(Timestamp::UNIX_EPOCH);
        let step = AssistantHypothesisStep {
            status: AssistantHypothesisStatus::Open,
            reason: None,
            at: Timestamp::UNIX_EPOCH,
            by: AssistantHypothesisActor::Owner,
        };
        long.hypotheses[0].history = vec![step.clone(); ASSISTANT_TOPIC_HISTORY];
        assert!(accepted(long.clone())?);
        let mut unexplained = long.clone();
        unexplained.hypotheses[0].reason = None;
        unexplained.hypotheses[0].reviewed_at = None;
        assert!(!accepted(unexplained)?);
        long.hypotheses[0].history.push(step);
        assert!(!accepted(long)?);
        Ok(())
    }

    #[test]
    fn topic_content_and_pages_are_bounded() -> TestResult {
        let refused = |edit: fn(&mut AssistantTopicContent)| -> TestResult<bool> {
            let mut content = content();
            edit(&mut content);
            let mut change = save(1);
            change.edit = AssistantTopicEdit::Save {
                content: Box::new(content),
            };
            Ok(select(AssistantTopicsAction::Preview { change })?
                .validate()
                .is_err())
        };
        assert!(!refused(|_| ())?);
        assert!(refused(|topic| topic.title = "a\nb".into())?);
        assert!(refused(
            |topic| topic.objective = "a".repeat(BODY_BYTES + 1)
        )?);
        assert!(refused(|topic| topic.questions = vec!["q".into(); 9])?);
        assert!(refused(|topic| {
            topic.hypotheses.push(topic.hypotheses[0].clone());
        })?);

        let request = select(AssistantTopicsAction::Page {
            offset: 0,
            closed: false,
        })?;
        let rows = (0..=ASSISTANT_TOPICS_PAGE)
            .map(|index| AssistantTopicRow {
                id: format!("t{index}"),
                ..row()
            })
            .collect::<Vec<_>>();
        let page = |rows: &[AssistantTopicRow], next_offset| {
            result(
                &request,
                AssistantTopicsResult::Topics {
                    rows: rows.to_vec(),
                    next_offset,
                },
            )
        };
        page(&rows[..16], Some(16))?.validate_for(&request)?;
        assert!(page(&rows, None)?.validate_for(&request).is_err());
        assert!(page(&[row(), row()], None)?.validate_for(&request).is_err());
        let mut closed = row();
        closed.state = AssistantTopicState::Closed;
        assert!(page(&[closed], None)?.validate_for(&request).is_err());

        let request = select(AssistantTopicsAction::Evidence {
            id: "rail".into(),
            offset: 0,
        })?;
        let evidence = AssistantTopicEvidence {
            hypothesis: Some("h1".into()),
            stance: Some(AssistantEvidenceStance::For),
            schedule: "watch".into(),
            run: WorkId::try_from_str("work:1")?,
            digest: ContentDigest::of(b"page"),
            url: None,
            observed_at: Timestamp::UNIX_EPOCH,
            state: AssistantEvidenceState::Withdrawn,
        };
        let page = |rows| {
            result(
                &request,
                AssistantTopicsResult::Evidence {
                    id: "rail".into(),
                    revision: 2,
                    rows,
                    next_offset: None,
                },
            )
        };
        page(vec![evidence.clone()])?.validate_for(&request)?;
        assert!(
            page(vec![evidence.clone(), evidence])?
                .validate_for(&request)
                .is_err()
        );
        Ok(())
    }
}
