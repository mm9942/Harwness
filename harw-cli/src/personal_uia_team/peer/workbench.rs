//! Read a bounded set of exact, checkpointed peer receipts under the same
//! local owner and delegation as the peer command. Never dispatch or settle.
use std::{num::NonZeroU64, path::Path};

use harw_core::admission::IDEMPOTENT_WORK_ID_PREFIX;
use harw_protocol::uia::AssistantJobState as Activity;
use harw_session_host::HostError;
use harw_types::WorkId;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    Entry, Journal, Local, Operation, Owner, Side, State, Target, TeamError, TeamResult, jobs,
};

// The caller holds policy, membership, epoch and catalog for the full selection.
pub(crate) fn with_receipts<T>(
    home: &Path,
    target: &Target,
    epoch: NonZeroU64,
    selected: &[WorkId],
    read: impl FnOnce(&[(WorkId, Value)]) -> Result<T, HostError>,
) -> Result<T, HostError> {
    Owner::new(home, target, epoch).with_delegation(|owner| {
        if !owner.live() {
            return Err(HostError::Revoked);
        }
        let journal = Journal::open(target, false).map_err(|_| HostError::Revoked)?;
        let mut receipts = Vec::new();
        let mut expiry = Timestamp::MAX;
        for id in selected
            .iter()
            .filter(|id| id.as_str().starts_with(IDEMPOTENT_WORK_ID_PREFIX))
        {
            let row = journal.for_work(id).map_err(|_| HostError::Revoked)?;
            owner.check(row, false).map_err(|_| HostError::Revoked)?;
            let local = Local {
                home,
                target,
                grant: &row.grant,
                command: &Operation::Receipt { side: row.side },
            };
            let value = local
                .with_plan(false, || summary(&journal, row))
                .map_err(|_| HostError::Revoked)?;
            receipts.push((id.clone(), value));
            expiry = expiry.min(row.grant.expires_at);
        }
        let output = read(&receipts)?;
        if receipts.is_empty() || Timestamp::now() >= expiry || !owner.live() {
            return Err(HostError::Revoked);
        }
        Ok(output)
    })
}

pub(super) fn summary(journal: &Journal, row: &Entry) -> TeamResult<Value> {
    let receipt = row.receipt.as_ref().ok_or(TeamError::Denied)?;
    let (kind, job) = match row.side {
        Side::Origin => ("peer_origin_receipt", None),
        Side::Recipient => ("peer_recipient_receipt", jobs::receipt_job(journal, row)?),
    };
    // The origin never receives the recipient's JobStore revision or clock.
    // An unresolved mutation or expired lease cannot attest ongoing work.
    let state = match receipt.status {
        State::Unseen => return Err(TeamError::Denied),
        _ if row.awaiting_receipt.is_some()
            || (row.cancel_requested && !receipt.status.terminal()) =>
        {
            Activity::OutcomeUnknown
        }
        State::Reserved => Activity::Ready,
        State::Placed { placement } if Timestamp::now() < placement.expires_at => Activity::Running,
        State::Uncertain { .. } | State::Placed { .. } => Activity::OutcomeUnknown,
        State::Cancelled { .. } | State::CancelledBeforeAdmission => Activity::Cancelled,
        State::Failed { .. } => Activity::Failed,
        State::Reviewed { .. } => Activity::Completed,
    };
    Ok(json!({
        "kind": kind, "state": state,
        "revision": job.as_ref().map(|j| j.revision),
        "updated_at": job.as_ref().map(|j| j.job.updated_at),
    }))
}
