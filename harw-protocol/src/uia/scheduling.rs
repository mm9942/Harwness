//! Device-local one-shot reminders and restrictive controls on already
//! enrolled schedules. No remote action can resume a job or add egress.
use super::{
    AssistantInstanceRef, AssistantScheduleKind as Kind, AssistantScheduleRow,
    AssistantScheduleStatus as Status, DefinitionRef, UiaProtocolError,
    workbench::{id_valid, text_valid},
};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

pub const ASSISTANT_SCHEDULING_PAGE: usize = super::ASSISTANT_WORKBENCH_PAGE;
pub const ASSISTANT_SCHEDULING_REVIEW_SECS: i64 = 90;
pub const ASSISTANT_REMINDER_BYTES: usize = 4096;
const MAX_OFFSET: u16 = 128;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantScheduleChange {
    Remind {
        id: String,
        note: String,
        note_revision: u64,
        due_at: Timestamp,
        time_zone: String,
        expires_at: Timestamp,
    },
    Snooze {
        id: String,
        expected: u64,
        due_at: Timestamp,
    },
    Pause {
        id: String,
        expected: u64,
    },
    Cancel {
        id: String,
        expected: u64,
    },
}

impl AssistantScheduleChange {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Remind { id, .. }
            | Self::Snooze { id, .. }
            | Self::Pause { id, .. }
            | Self::Cancel { id, .. } => id,
        }
    }

    fn valid(&self) -> bool {
        id_valid(self.id())
            && match self {
                Self::Remind {
                    note,
                    note_revision,
                    due_at,
                    time_zone,
                    expires_at,
                    ..
                } => {
                    id_valid(note)
                        && !note.starts_with("setup-")
                        && *note_revision > 0
                        && due_at < expires_at
                        && (1..=80).contains(&time_zone.len())
                        && time_zone.bytes().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, b'/' | b'-' | b'_' | b'+')
                        })
                }
                Self::Pause { expected, .. }
                | Self::Cancel { expected, .. }
                | Self::Snooze { expected, .. } => (1..u64::MAX).contains(expected),
            }
    }

    fn applied(&self, row: &AssistantScheduleRow, now: Timestamp) -> bool {
        self.id() == row.id
            && row.expires_at > now
            && match self {
                Self::Remind {
                    due_at,
                    time_zone,
                    expires_at,
                    ..
                } => {
                    row.kind == Kind::Reminder
                        && row.status == Status::Scheduled
                        && row.revision == 1
                        && row.runs == 0
                        && row.next_due == Some(*due_at)
                        && *due_at > now
                        && row.time_zone == *time_zone
                        && row.expires_at == *expires_at
                }
                Self::Snooze {
                    expected, due_at, ..
                } => {
                    row.kind == Kind::Reminder
                        && row.status == Status::Scheduled
                        && row.revision == expected + 1
                        && row.next_due == Some(*due_at)
                        && *due_at > now
                }
                Self::Pause { expected, .. } => {
                    row.status == Status::Paused && row.revision == expected + 1
                }
                Self::Cancel { expected, .. } => {
                    row.status == Status::Cancelled
                        && row.revision == expected + 1
                        && row.next_due.is_none()
                }
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSchedulingAction {
    Inspect {
        offset: u16,
    },
    Preview {
        change: AssistantScheduleChange,
    },
    Apply {
        change: AssistantScheduleChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantSchedulingAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSchedulingRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantSchedulingAction,
}

fn token(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl AssistantSchedulingRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantSchedulingAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            A::Inspect { offset } => {
                *offset <= MAX_OFFSET && (*offset == 0 || self.sharing_revision.is_some())
            }
            A::Preview { change } => self.sharing_revision.is_some() && change.valid(),
            A::Apply { change, review, .. } => {
                self.sharing_revision.is_some() && change.valid() && token(review)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSchedulingResult {
    View {
        rows: Vec<AssistantScheduleRow>,
        /// Entries with a live reservation or pending publication. A local
        /// operator can fence these through the full JobStore path.
        busy: Vec<String>,
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// Only for one-shot creation. The client must show this exact text.
        message: Option<String>,
    },
    Applied {
        row: AssistantScheduleRow,
    },
    Conflict,
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSchedulingReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantSchedulingResult,
}

impl AssistantSchedulingReply {
    pub fn validate_for(
        &self,
        request: &AssistantSchedulingRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantSchedulingAction as A;
        use AssistantSchedulingResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || !self.writable
            || self.checked_at >= self.expires_at
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let current = |until: Timestamp| {
            self.checked_at < until
                && until <= self.expires_at
                && until.duration_since(self.checked_at)
                    <= SignedDuration::from_secs(ASSISTANT_SCHEDULING_REVIEW_SECS)
        };
        let valid = match (&request.action, &self.result) {
            (
                A::Inspect { offset },
                R::View {
                    rows,
                    busy,
                    next_offset,
                },
            ) => {
                let end = usize::from(*offset) + rows.len();
                rows.len() <= ASSISTANT_SCHEDULING_PAGE
                    && end <= usize::from(MAX_OFFSET)
                    && next_offset.is_none_or(|next| {
                        usize::from(next) == end
                            && next < MAX_OFFSET
                            && rows.len() == ASSISTANT_SCHEDULING_PAGE
                    })
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid(self.checked_at, self.expires_at)
                            && !rows[..index].iter().any(|other| other.id == row.id)
                    })
                    && busy.len() <= rows.len()
                    && busy.iter().enumerate().all(|(index, id)| {
                        rows.iter().any(|row| &row.id == id) && !busy[..index].contains(id)
                    })
            }
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    message,
                },
            ) => {
                current(*review_until)
                    && token(review)
                    && match change {
                        AssistantScheduleChange::Remind {
                            due_at, expires_at, ..
                        } => {
                            *review_until <= *due_at
                                && *expires_at <= self.expires_at
                                && message.as_deref().is_some_and(|text| {
                                    !text.trim().is_empty()
                                        && text_valid(text, ASSISTANT_REMINDER_BYTES, true)
                                })
                        }
                        AssistantScheduleChange::Snooze { due_at, .. } => {
                            *review_until <= *due_at && message.is_none()
                        }
                        _ => message.is_none(),
                    }
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { row },
            ) => {
                current(*review_until)
                    && row.valid(self.checked_at, self.expires_at)
                    && change.applied(row, self.checked_at)
            }
            (A::Preview { .. } | A::Apply { .. }, R::Conflict | R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_bounded_reminder_review_can_release_note_text()
    -> Result<(), Box<dyn std::error::Error>> {
        let at = |seconds| Timestamp::UNIX_EPOCH.checked_add(SignedDuration::from_secs(seconds));
        let raw = json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7,
            "action":AssistantSchedulingAction::Preview{change:AssistantScheduleChange::Remind{
                id:"trip".into(),note:"ticket".into(),note_revision:1,due_at:at(300)?,
                time_zone:"UTC".into(),expires_at:at(500)?,
            }}
        });
        let mut request: AssistantSchedulingRequest = serde_json::from_value(raw.clone())?;
        let mut answer = AssistantSchedulingReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("grant")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(800)?,
            writable: true,
            result: AssistantSchedulingResult::Review {
                review: "cd".repeat(32),
                review_until: at(90)?,
                message: Some("ticket".into()),
            },
        };
        answer.validate_for(&request)?;
        for field in [
            "url",
            "target",
            "recipient",
            "cadence",
            "source",
            "capability",
            "notify_changes",
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"][field] = json!("arbitrary");
            assert!(serde_json::from_value::<AssistantSchedulingRequest>(injected).is_err());
        }
        for kind in ["resume", "research", "setup_health", "configure", "approve"] {
            let mut injected = raw.clone();
            injected["action"]["change"]["kind"] = json!(kind);
            assert!(serde_json::from_value::<AssistantSchedulingRequest>(injected).is_err());
        }
        for message in [
            None,
            Some("  ".into()),
            Some("a".repeat(4097)),
            Some("x\u{2066}".into()),
        ] {
            let mut altered = answer.clone();
            if let AssistantSchedulingResult::Review { message: body, .. } = &mut altered.result {
                *body = message;
            }
            assert!(altered.validate_for(&request).is_err());
        }
        request.action = AssistantSchedulingAction::Preview {
            change: AssistantScheduleChange::Cancel {
                id: "trip".into(),
                expected: 1,
            },
        };
        assert!(answer.validate_for(&request).is_err());
        if let AssistantSchedulingResult::Review { message, .. } = &mut answer.result {
            *message = None;
        }
        answer.validate_for(&request)?;
        request.sharing_revision = None;
        assert!(request.validate().is_err());
        request.action = AssistantSchedulingAction::Inspect { offset: 20 };
        assert!(request.validate().is_err());
        Ok(())
    }
}
