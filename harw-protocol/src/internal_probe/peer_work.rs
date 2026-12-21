//! A single, pre-approved text review between independently pinned coordinators.
//! Neither evidence bytes nor an arbitrary task, path, lease credential or URL
//! can be sent over this protocol. The grant is resolved locally at each end.

use std::num::{NonZeroU32, NonZeroU64};

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::uia::AssistantInstanceId;

pub const PATH: &str = "/harw/agent-internal/v1/peer-work";
pub const CAPABILITY_HEADER: &str = "x-harw-internal-peer-work";
pub const CAPABILITY: &str = "text-review-v1";
pub const MEDIA_TYPE: &str = "application/vnd.harw.internal.peer-work-v1+json";
pub const MAX_FRAME: usize = 4096;

/// The logical key survives retry and reconfiguration. The operation also
/// commits to both grants, principals, epochs, budget, purpose and evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub recipient: AssistantInstanceId,
    pub logical_key: ContentDigest,
    pub operation: ContentDigest,
    pub work_id: WorkId,
    pub attempt: NonZeroU32,
}

/// Issued exclusively from a real target JobStore lease. The nonce never
/// leaves the recipient and cannot be inferred from this commitment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub lease_epoch: NonZeroU64,
    pub lease_commitment: ContentDigest,
    pub expires_at: Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Admit,
    Execute { placement: Placement },
    Inspect,
    Cancel,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub ticket: Ticket,
    pub operation: Action,
}

/// The entire disclosure ceiling. No text snippets, paths, prompts, model
/// instructions, untrusted explanations or diagnostic details are returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextReview {
    pub artifact: ContentDigest,
    pub bytes: u32,
    pub lines: u32,
    pub longest_line_bytes: u32,
    pub trailing_whitespace_lines: u32,
    pub final_newline: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum State {
    /// An absent snapshot is never a cancellation or a refund.
    Unseen,
    Reserved,
    Placed {
        placement: Placement,
    },
    /// A read may have occurred. Retain the full charge and never repeat it.
    Uncertain {
        placement: Placement,
    },
    CancelledBeforeAdmission,
    Cancelled {
        placement: Option<Placement>,
        started: bool,
    },
    Failed {
        placement: Placement,
    },
    Reviewed {
        placement: Placement,
        review: TextReview,
    },
}

impl State {
    #[must_use]
    pub fn placement(self) -> Option<Placement> {
        match self {
            Self::Placed { placement }
            | Self::Uncertain { placement }
            | Self::Reviewed { placement, .. }
            | Self::Failed { placement } => Some(placement),
            Self::Cancelled { placement, .. } => placement,
            _ => None,
        }
    }

    #[must_use]
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::CancelledBeforeAdmission
                | Self::Cancelled { .. }
                | Self::Failed { .. }
                | Self::Reviewed { .. }
        )
    }
}

/// A durable result is returned only to an authenticated origin. The digest
/// protects comparisons on replay and is not, by itself, authentication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub ticket: Ticket,
    pub status: State,
    pub digest: ContentDigest,
}

impl Receipt {
    pub fn new(ticket: Ticket, status: State) -> Result<Self, serde_json::Error> {
        let material = serde_json::to_vec(&("harw.peer-work.receipt/v1", &ticket, status))?;
        Ok(Self {
            ticket,
            status,
            digest: ContentDigest::of(&material),
        })
    }

    #[must_use]
    pub fn matches(&self, command: &Command) -> bool {
        self.ticket == command.ticket
            && Self::new(self.ticket.clone(), self.status).is_ok_and(|exact| exact == *self)
            && match command.operation {
                Action::Execute { placement } => self.status.placement() == Some(placement),
                Action::Cancel => self.status.terminal(),
                Action::Admit => !matches!(self.status, State::Unseen),
                Action::Inspect => true,
            }
    }
}
