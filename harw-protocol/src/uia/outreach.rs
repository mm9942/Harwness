//! Device-specific foreground watch preference and owner-reviewed limits on
//! existing optional conversations. No address, source, topic text, task or
//! message content can enter this protocol.

use super::{AssistantInboxReply, AssistantInstanceRef, DefinitionRef, UiaProtocolError};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

pub const ASSISTANT_OUTREACH_MAX_CONTACTS: usize = 8;
pub const ASSISTANT_OUTREACH_REVIEW_SECS: i64 = 90;
pub const ASSISTANT_OUTREACH_PAUSE_HOURS: i64 = 24;
const DAY: u16 = 24 * 60;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantOutreachAction {
    Inspect,
    Preview {
        expected: u64,
        change: AssistantOutreachChange,
    },
    Apply {
        expected: u64,
        change: AssistantOutreachChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantOutreachAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantOutreachChange {
    /// Foreground view of the current device's already authorized Inbox.
    Watch {
        enabled: bool,
    },
    QuietHours {
        id: String,
        from_minute: u16,
        until_minute: u16,
    },
    Withdraw {
        id: String,
    },
    Pause {
        until: Timestamp,
    },
    Stop,
}

impl AssistantOutreachChange {
    fn valid(&self) -> bool {
        match self {
            Self::Watch { .. } | Self::Pause { .. } | Self::Stop => true,
            Self::Withdraw { id } => token(id),
            Self::QuietHours {
                id,
                from_minute,
                until_minute,
            } => token(id) && window(*from_minute, *until_minute),
        }
    }
}

fn token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn window(start: u16, end: u16) -> bool {
    start < DAY && end < DAY && start != end
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantOutreachRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantOutreachAction,
}

impl AssistantOutreachRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantOutreachAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Inspect => true,
            Preview { expected, change }
            | Apply {
                expected, change, ..
            } => {
                self.sharing_revision
                    .is_some_and(|revision| revision.get() <= *expected)
                    && *expected < u64::MAX
                    && change.valid()
                    && !matches!(&self.action, Apply { review, .. } if !token(review))
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// A temporary device-specific handle for one cancellable opportunity.
/// Times are local minutes after midnight in the original IANA time zone.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantOutreachContact {
    pub id: String,
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
    pub expires_at: Timestamp,
}

impl AssistantOutreachContact {
    fn valid(&self, checked_at: Timestamp) -> bool {
        token(&self.id)
            && window(self.from_minute, self.until_minute)
            && (1..=96).contains(&self.time_zone.len())
            && self.time_zone.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'_'))
            })
            && self.expires_at > checked_at
            && self.expires_at.duration_since(checked_at) <= SignedDuration::from_hours(24)
    }

    /// The new interval must include every previously protected minute.
    /// This also handles a quiet interval spanning local midnight.
    #[must_use]
    pub fn extends_quiet_hours(&self, from_minute: u16, until_minute: u16) -> bool {
        if !window(self.from_minute, self.until_minute) || !window(from_minute, until_minute) {
            return false;
        }
        let length = |from: u16, until: u16| (until + DAY - from) % DAY;
        let old = length(self.from_minute, self.until_minute);
        let new = length(from_minute, until_minute);
        new > old && length(from_minute, self.from_minute) + old <= new
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantOutreachResult {
    View {
        enabled: bool,
        paused_until: Option<Timestamp>,
        watching: bool,
        can_watch: bool,
        contacts: Vec<AssistantOutreachContact>,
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantOutreachReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub policy_revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantOutreachResult,
}

impl AssistantOutreachReply {
    pub fn validate_for(&self, request: &AssistantOutreachRequest) -> Result<(), UiaProtocolError> {
        use AssistantOutreachAction as A;
        use AssistantOutreachResult as R;
        request.validate()?;
        let fresh = |until: Timestamp| {
            until > self.checked_at
                && until.duration_since(self.checked_at)
                    <= SignedDuration::from_secs(ASSISTANT_OUTREACH_REVIEW_SECS)
        };
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|r| r != self.sharing_revision)
            || self.policy_revision < self.sharing_revision.get()
            || !fresh(self.expires_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Inspect,
                R::View {
                    enabled,
                    paused_until,
                    watching,
                    can_watch,
                    contacts,
                },
            ) => {
                (!*watching || *can_watch)
                    && (!*can_watch || self.writable)
                    && paused_until.is_none_or(|until| self.expires_at <= until)
                    && (contacts.is_empty() || *enabled)
                    && contacts.len() <= ASSISTANT_OUTREACH_MAX_CONTACTS
                    && contacts.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && self.expires_at <= row.expires_at
                            && !contacts[..i].iter().any(|other| other.id == row.id)
                    })
            }
            (
                A::Preview { expected, .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                self.writable
                    && self.policy_revision == *expected
                    && token(review)
                    && fresh(*review_until)
                    && *review_until <= self.expires_at
            }
            (
                A::Apply {
                    expected,
                    review_until,
                    ..
                },
                R::Applied { revision },
            ) => {
                self.writable
                    && self.policy_revision == *revision
                    && *revision == expected + 1
                    && fresh(*review_until)
                    && self.expires_at <= *review_until
            }
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Conflict) => {
                *expected != self.policy_revision
            }
            (A::Preview { .. } | A::Apply { .. }, R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }

    /// Pair two fresh foreground views from the same authenticated client
    /// and selected device. The caller must fence account and visit changes.
    /// This never marks an item read or authorizes a push notification.
    #[must_use]
    pub fn watches_inbox(&self, inbox: &AssistantInboxReply, now: Timestamp) -> bool {
        matches!(
            self.result,
            AssistantOutreachResult::View {
                watching: true,
                can_watch: true,
                ..
            }
        ) && self.writable
            && self.instance == inbox.instance
            && self.definition == inbox.definition
            && self.config_revision == inbox.config_revision
            && self.grant_revision == inbox.grant_revision
            && inbox.through.is_none()
            && self.checked_at <= now
            && now < self.expires_at
            && inbox.checked_at <= now
            && now < inbox.expires_at
    }
}

#[cfg(test)]
mod tests;
