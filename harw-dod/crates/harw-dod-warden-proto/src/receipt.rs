//! Exact read-only query on the existing authenticated Escalator connection.

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    AuthorizationBody, Denial, WARDEN_PROTOCOL_VERSION, WardenAction, WardenReply, WardenResponse,
};
use harw_types::ApprovalActor;
use jiff::Timestamp;

/// The bound of the existing Warden datagram receiver.
pub const MAX_RECEIPT_MESSAGE_BYTES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QueryKind {
    FreezeReceiptV1,
    ThawReceiptV1,
    TimedFreezeStatusV1,
}

/// Query the recorded disposition of one already submitted Freeze approval.
/// The unsigned body here is lookup material only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeReceiptQuery {
    query: QueryKind,
    expected: AuthorizationBody,
}

impl FreezeReceiptQuery {
    /// Decode an exact read-only query. No signed action envelope is accepted.
    ///
    /// The caller applies the existing Warden peer authorization before
    /// reading any evidence.
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        check_length(bytes)?;
        let query: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        query
            .expected()
            .ok_or_else(|| invalid("invalid Warden receipt scope"))?;
        Ok(query)
    }

    /// Builds a lookup with every signed field of the original request.
    #[must_use]
    pub fn new(expected: AuthorizationBody) -> Self {
        Self {
            query: if matches!(expected.action, WardenAction::ThawCgroup { .. }) {
                QueryKind::ThawReceiptV1
            } else {
                QueryKind::FreezeReceiptV1
            },
            expected,
        }
    }

    /// Queries whether the exact executed Freeze still owns its timed hold.
    #[must_use]
    pub fn timed_status(expected: AuthorizationBody) -> Self {
        Self {
            query: QueryKind::TimedFreezeStatusV1,
            expected,
        }
    }

    /// Whether this query requests the live hold's state rather than a historical result.
    #[must_use]
    pub fn wants_timed_status(&self) -> bool {
        self.query == QueryKind::TimedFreezeStatusV1
    }

    /// Returns the exact scope of a timed Freeze or its independently approved early Thaw.
    #[must_use]
    pub fn expected(&self) -> Option<&AuthorizationBody> {
        let body = &self.expected;
        let valid = match (&body.action, self.query) {
            (
                WardenAction::FreezeCgroup { .. },
                QueryKind::FreezeReceiptV1 | QueryKind::TimedFreezeStatusV1,
            ) => body.hold_secs.is_some_and(|duration| duration != 0),
            (WardenAction::ThawCgroup { .. }, QueryKind::ThawReceiptV1) => {
                body.hold_secs.is_none()
                    && matches!(&body.approver, ApprovalActor::Operator { id }
                    if crate::thaw_binding::original_nonce(id).is_some())
            }
            _ => false,
        };
        (valid && body.action.cgroup() == &body.target.path && !body.irreversible_ack)
            .then_some(body)
    }
}

/// Warden-confirmed state of a single original timed Freeze.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum TimedFreezeStatus {
    /// The original timed hold still has its exact live cgroup and owned freeze bit.
    Active {
        /// Deadline of the original Warden timer.
        thaw_at: Timestamp,
    },
    /// An exact durable release was recorded for the original hold.
    Released,
    /// The Warden discarded the original hold after its cgroup disappeared.
    Dropped,
    /// Another signed Warden action ended this exact timer's ownership.
    Settled,
    /// There is insufficient evidence to authorize early Thaw or report release.
    Unknown,
}

/// Durable terminal execution record, or insufficient evidence to determine it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FreezeReceipt {
    /// The Warden recorded successful execution. The target may have thawed since.
    Executed,
    /// The Warden recorded a failure. The action may have had a partial effect.
    Failed,
    /// No exact, durable terminal record was available. A queued proof may still execute.
    Unknown,
}

/// The result of decoding a response from an authenticated Warden socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptResponse<T> {
    /// The Warden replied using the read-only protocol.
    Report(T),
    /// An older or unavailable Warden returned its existing refusal envelope.
    Unavailable(Denial),
}

impl FreezeReceipt {
    /// Decode a historical receipt or an explicit Warden refusal.
    pub fn decode_reply(bytes: &[u8]) -> io::Result<ReceiptResponse<Self>> {
        decode_reply(bytes)
    }
}

impl TimedFreezeStatus {
    /// Decode a timed-hold state or an explicit Warden refusal.
    pub fn decode_reply(bytes: &[u8]) -> io::Result<ReceiptResponse<Self>> {
        decode_reply(bytes)
    }
}

fn decode_reply<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<ReceiptResponse<T>> {
    check_length(bytes)?;
    if let Ok(status) = serde_json::from_slice::<T>(bytes) {
        return Ok(ReceiptResponse::Report(status));
    }
    let reply: WardenReply = serde_json::from_slice(bytes).map_err(invalid)?;
    if reply.version == WARDEN_PROTOCOL_VERSION
        && let WardenResponse::Denied { reason } = reply.outcome
    {
        return Ok(ReceiptResponse::Unavailable(reason));
    }
    Err(invalid("unexpected Warden reply to read-only query"))
}

fn check_length(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_RECEIPT_MESSAGE_BYTES {
        return Err(invalid("invalid Warden receipt message size"));
    }
    Ok(())
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
