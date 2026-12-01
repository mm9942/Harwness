//! Exact read-only query on the existing authenticated Escalator connection.

use serde::{Deserialize, Serialize};

use crate::{AuthorizationBody, WardenAction};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QueryKind {
    FreezeReceiptV1,
    FreezeLedgerCursorV1,
}

/// Read-only checkpoint of the durable ledger before submitting a Freeze.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeLedgerCursor {
    /// Identity of the live ledger owner. Earlier readers lack this negative-proof fence.
    #[serde(default)]
    pub owner_epoch: [u8; 16],
    /// Sequence number of the next durable entry.
    pub next_seq: u64,
    /// Hash of the preceding durable entry, or the ledger genesis.
    pub head: String,
}

/// Requests the current checkpoint on the existing authenticated connection.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeLedgerCursorRequest {
    query: QueryKind,
}

impl FreezeLedgerCursorRequest {
    /// Fixed read-only query.
    #[must_use]
    pub fn new() -> Self {
        Self {
            query: QueryKind::FreezeLedgerCursorV1,
        }
    }

    /// Rejects all non-checkpoint query kinds at the IPC dispatcher.
    #[must_use]
    pub fn requested(&self) -> bool {
        self.query == QueryKind::FreezeLedgerCursorV1
    }
}

impl Default for FreezeLedgerCursorRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// Query the recorded disposition of one already submitted Freeze approval.
/// The unsigned body here is lookup material only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeReceiptQuery {
    query: QueryKind,
    expected: AuthorizationBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<FreezeLedgerCursor>,
}

impl FreezeReceiptQuery {
    /// Builds a lookup with every signed field of the original request.
    #[must_use]
    pub fn new(expected: AuthorizationBody) -> Self {
        Self {
            query: QueryKind::FreezeReceiptV1,
            expected,
            before: None,
        }
    }

    /// Adds the authenticated pre-submission point for proving absence.
    #[must_use]
    pub fn since(mut self, before: FreezeLedgerCursor) -> Self {
        self.before = Some(before);
        self
    }

    /// Pre-submission anchor for a negative receipt.
    #[must_use]
    pub fn before(&self) -> Option<&FreezeLedgerCursor> {
        self.before.as_ref()
    }

    /// Returns the lookup scope only for a bounded, timed Freeze.
    #[must_use]
    pub fn expected(&self) -> Option<&AuthorizationBody> {
        let body = &self.expected;
        (self.query == QueryKind::FreezeReceiptV1
            && matches!(&body.action, WardenAction::FreezeCgroup { cgroup } if *cgroup == body.target.path)
            && body.hold_secs.is_some_and(|duration| duration != 0)
            && !body.irreversible_ack)
            .then_some(body)
    }
}

/// Durable terminal execution record, or insufficient evidence to determine it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FreezeReceipt {
    /// The Warden recorded successful execution. The target may have thawed since.
    Executed,
    /// The Warden recorded a failure. The action may have had a partial effect.
    Failed,
    /// The proof expired with complete durable coverage and no matching attempt.
    NoEffect,
    /// No exact, durable terminal record was available.
    Unknown,
}
