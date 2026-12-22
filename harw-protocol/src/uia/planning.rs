//! An owner's exact, separately released Goal and Plan revision.
//! No request can name a project, pass a path, launch work or approve it.
use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

pub const ASSISTANT_PLANNING_PAGE: usize = 8;
pub const ASSISTANT_PLANNING_TEXT_BYTES: usize = 512;
pub const ASSISTANT_PLANNING_REVIEW_SECS: i64 = 90;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPlanningAction {
    Inspect {
        offset: u16,
    },
    Preview {
        change: AssistantPlanningChange,
    },
    Apply {
        change: AssistantPlanningChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantPlanningAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

/// Task changes carry the revision of the containing Plan.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPlanningChange {
    EditGoal {
        id: String,
        expected: u64,
        statement: String,
    },
    BlockGoal {
        id: String,
        expected: u64,
    },
    EditTask {
        id: String,
        expected: u64,
        objective: String,
    },
    BlockTask {
        id: String,
        expected: u64,
    },
}

impl AssistantPlanningChange {
    /// Valid single-line input for both editable fields and projected text.
    #[must_use]
    pub fn valid_text(value: &str) -> bool {
        text(value)
    }

    #[must_use]
    pub fn expected(&self) -> u64 {
        match self {
            Self::EditGoal { expected, .. }
            | Self::BlockGoal { expected, .. }
            | Self::EditTask { expected, .. }
            | Self::BlockTask { expected, .. } => *expected,
        }
    }

    fn valid(&self) -> bool {
        (1..u64::MAX).contains(&self.expected())
            && match self {
                Self::EditGoal { id, statement, .. } => hex(id, 16) && text(statement),
                Self::EditTask { id, objective, .. } => hex(id, 16) && text(objective),
                Self::BlockGoal { id, .. } | Self::BlockTask { id, .. } => hex(id, 16),
            }
    }
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= ASSISTANT_PLANNING_TEXT_BYTES
        && !value.chars().any(|ch| ch.is_control() || matches!(
            ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
        ))
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPlanningRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantPlanningAction,
}

impl AssistantPlanningRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantPlanningAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Inspect { offset } => *offset == 0 || self.sharing_revision.is_some(),
            Preview { change } => self.sharing_revision.is_some() && change.valid(),
            Apply { change, review, .. } => {
                self.sharing_revision.is_some() && change.valid() && hex(review, 64)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGoalRow {
    pub id: String,
    pub revision: u64,
    pub statement: String,
    pub status: String,
    pub can_edit: bool,
    pub can_block: bool,
}

impl AssistantGoalRow {
    fn valid(&self, writable: bool) -> bool {
        hex(&self.id, 16)
            && self.revision > 0
            && text(&self.statement)
            && matches!(
                self.status.as_str(),
                "draft" | "active" | "blocked" | "achieved" | "abandoned" | "superseded"
            )
            && (!self.can_edit || (writable && self.status == "draft"))
            && (!self.can_block || (writable && self.status == "active"))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPlanRow {
    pub id: String,
    pub revision: u64,
    pub statement: String,
    pub total: u16,
    pub completed: u16,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTaskRow {
    pub id: String,
    pub objective: String,
    pub status: String,
    pub can_edit: bool,
    pub can_block: bool,
}

impl AssistantTaskRow {
    fn valid(&self, writable: bool) -> bool {
        hex(&self.id, 16)
            && text(&self.objective)
            && matches!(
                self.status.as_str(),
                "draft"
                    | "ready"
                    | "in_progress"
                    | "blocked"
                    | "completed"
                    | "superseded"
                    | "invalidated"
            )
            && (!self.can_edit || (writable && self.status == "draft"))
            && (!self.can_block || (writable && matches!(self.status.as_str(), "draft" | "ready")))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPlanningResult {
    View {
        goal: Option<AssistantGoalRow>,
        plan: Option<AssistantPlanRow>,
        tasks: Vec<AssistantTaskRow>,
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        revision: u64,
    },
    Conflict,
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPlanningReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantPlanningResult,
}

impl AssistantPlanningReply {
    pub fn validate_for(&self, request: &AssistantPlanningRequest) -> Result<(), UiaProtocolError> {
        use AssistantPlanningAction as A;
        use AssistantPlanningResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Inspect { offset },
                R::View {
                    goal,
                    plan,
                    tasks,
                    next_offset,
                },
            ) => {
                let total = plan.as_ref().map_or(0, |row| row.total);
                let remaining = usize::from(total.saturating_sub(*offset));
                let count = remaining.min(ASSISTANT_PLANNING_PAGE);
                let next = if remaining > count {
                    offset.checked_add(count as u16)
                } else {
                    None
                };
                (goal.is_some() || plan.is_some())
                    && goal.as_ref().is_none_or(|row| row.valid(self.writable))
                    && plan.as_ref().is_none_or(|row| {
                        hex(&row.id, 16)
                            && row.revision > 0
                            && text(&row.statement)
                            && row.completed <= row.total
                    })
                    && *offset <= total
                    && tasks.len() == count
                    && next == *next_offset
                    && tasks.iter().enumerate().all(|(index, task)| {
                        task.valid(self.writable)
                            && !tasks[..index].iter().any(|other| other.id == task.id)
                    })
            }
            (
                A::Preview { .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                self.writable
                    && hex(review, 64)
                    && self.checked_at < *review_until
                    && *review_until <= self.expires_at
                    && review_until.duration_since(self.checked_at)
                        <= jiff::SignedDuration::from_secs(ASSISTANT_PLANNING_REVIEW_SECS)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { revision },
            ) => {
                self.writable
                    && self.checked_at < *review_until
                    && *review_until <= self.expires_at
                    && review_until.duration_since(self.checked_at)
                        <= jiff::SignedDuration::from_secs(ASSISTANT_PLANNING_REVIEW_SECS)
                    && *revision == change.expected() + 1
            }
            (_, R::Conflict) => true,
            (A::Preview { .. } | A::Apply { .. }, R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn exact_review_never_enables_activation_or_arbitrary_paths() -> TestResult {
        let change = AssistantPlanningChange::EditTask {
            id: "e4".repeat(8),
            expected: 7,
            objective: "draft".into(),
        };
        let raw = json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7,
            "action":AssistantPlanningAction::Preview{change}
        });
        let mut request: AssistantPlanningRequest = serde_json::from_value(raw.clone())?;
        request.validate()?;
        let deadline = Timestamp::UNIX_EPOCH.checked_add(jiff::SignedDuration::from_secs(90))?;
        let mut answer = AssistantPlanningReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("grant")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::MAX,
            writable: true,
            result: AssistantPlanningResult::Review {
                review: "ab".repeat(32),
                review_until: deadline,
            },
        };
        answer.validate_for(&request)?;
        answer.writable = false;
        assert!(answer.validate_for(&request).is_err());
        answer.writable = true;
        answer.result = AssistantPlanningResult::Review {
            review: "ab".repeat(32),
            review_until: deadline.checked_add(jiff::SignedDuration::from_secs(1))?,
        };
        assert!(answer.validate_for(&request).is_err());
        request.sharing_revision = None;
        assert!(request.validate().is_err());
        for field in [
            "actor",
            "path",
            "provider",
            "tenant",
            "approval",
            "execution",
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"][field] = json!("arbitrary");
            assert!(serde_json::from_value::<AssistantPlanningRequest>(injected).is_err());
        }
        for kind in [
            "approve", "launch", "complete", "release", "assign", "archive",
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"]["kind"] = json!(kind);
            assert!(serde_json::from_value::<AssistantPlanningRequest>(injected).is_err());
        }
        for text in [
            "  ".into(),
            "x\ny".into(),
            "x\u{202e}".into(),
            "ä".repeat(257),
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"]["objective"] = json!(text);
            assert!(
                serde_json::from_value::<AssistantPlanningRequest>(injected)?
                    .validate()
                    .is_err()
            );
        }
        Ok(())
    }
}
