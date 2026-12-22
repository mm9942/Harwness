//! Owner-side single boot and handoff for a pre-authorized native worker.
//! The live parent JobStore lock is held for this entire short transaction.
use std::num::NonZeroU32;

use harw_job_store::{RecordStore, StoreError};
use harw_protocol::internal_probe::runtime::{Permit, Request, ResultBody, Stage, WorkerOperation};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{Channels, Grant, observation};
use crate::job_worker::native_worker;

fn lineage(grant: &Grant) -> native_worker::WorkerLineage {
    native_worker::WorkerLineage {
        root: grant.root.clone(),
        parent: grant.recipient.session.clone(),
        child: grant.sender.session.clone(),
        runtime: grant.sender.node.clone(),
        transport: grant.sender.transport_key,
    }
}

#[cfg(feature = "eop-dual-plane")]
pub(super) fn current(channel: &Channels, grant: &Grant) -> bool {
    channel.journal.policy.grants.first().is_some_and(|permit| {
        crate::gateway::remote_worker_current(&grant.root, permit, &lineage(grant))
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Boot {
    operation: ContentDigest,
    nonce: ContentDigest,
    stop_at: Timestamp,
    result: Option<WorkerOperation>,
}

pub(super) fn operation(
    channel: &Channels,
    grant: &Grant,
    command: Request,
    current: &dyn Fn() -> bool,
) -> Option<ResultBody> {
    let book = &channel.journal;
    let permit = book.policy.grants.first()?;
    let Permit::StartWorker {
        max_tokens,
        max_seconds,
        ..
    } = permit
    else {
        return None;
    };
    let parent = channel.parent(grant)?;
    // The owner supplies the exact independent sub-budget on the workload
    // itself. A caller that owns a worker credential cannot delegate the
    // ordinary local prompt job or select a different artifact.
    if parent.input.get("embedded_worker") != Some(&serde_json::to_value(permit).ok()?) {
        return None;
    }
    let start = book.policy.request(book.scope, 0, 0)?;
    let policy = book
        .policy
        .grants
        .get(command.sequence.get() as usize - 1)?;
    let key = native_worker::slot(&parent.job.id, grant.attempt)?;
    let store = RecordStore::<()>::create_ambient(channel.parent_jobs.root()).ok()?;
    let lineage = lineage(grant);
    let owner_deadline = native_worker::held(&store, &key, &parent, permit, Some(&lineage))?;
    let prior = store.read_sidecar("worker_boot", &key).ok()?;
    let already_recorded = prior.is_some();
    let now = Timestamp::now();
    let mut slot = match prior {
        None => {
            let Some(WorkerOperation::Start { nonce }) = command.worker else {
                return None;
            };
            if !matches!(policy, Permit::StartWorker { .. }) {
                return None;
            }
            let wall = SignedDuration::from_secs(i64::from(max_seconds.get()));
            let remaining = parent
                .job
                .budget
                .max_tokens
                .and_then(|max| max.checked_sub(parent.job.usage.tokens))?;
            let spent = parent
                .job
                .usage
                .wall
                .max(now.duration_since(parent.lease.as_ref()?.acquired_at));
            if remaining < max_tokens.get()
                || parent.job.budget.max_wall?.checked_sub(spent)? < wall
            {
                return None;
            }
            let stop_at = now.checked_add(wall).ok()?.min(owner_deadline);
            if stop_at <= now {
                return None;
            }
            Boot {
                operation: start.operation,
                nonce,
                stop_at,
                result: None,
            }
        }
        Some(bytes) => {
            if bytes.len() > 4096 {
                return None;
            }
            let slot: Boot = serde_json::from_slice(&bytes).ok()?;
            if slot.operation != start.operation || now >= slot.stop_at {
                return None;
            }
            slot
        }
    };
    let first = WorkerOperation::Start { nonce: slot.nonce };
    let accepted = || {
        book.lookup(&start)?
            .filter(|row| row.evidence == first.commitment() && row.stage == Stage::Consumed)
    };
    // One grant carries many messages, so they have no journal row. They
    // need the recorded boot and end with the first accepted handoff.
    if let Some(op) = command.worker.filter(WorkerOperation::is_message) {
        if !already_recorded || slot.result.is_some() || op.nonce() != slot.nonce {
            return None;
        }
        accepted()?;
        let scoped = || {
            current()
                && Timestamp::now() < slot.stop_at
                && native_worker::held(&store, &key, &parent, permit, Some(&lineage)).is_some()
        };
        return native_worker::message(&store, &key, channel.commitment, slot.stop_at, op, &scoped);
    }
    // A read of the next signed address step. It needs the recorded boot, ends
    // with the first accepted handoff and writes no journal row.
    #[cfg(feature = "eop-dual-plane")]
    if let (Permit::WorkerAddress, Some(WorkerOperation::Address { nonce, after })) =
        (policy, command.worker)
    {
        if !already_recorded || slot.result.is_some() || nonce != slot.nonce {
            return None;
        }
        accepted()?;
        let scoped = || {
            current()
                && Timestamp::now() < slot.stop_at
                && native_worker::held(&store, &key, &parent, permit, Some(&lineage)).is_some()
        };
        if !scoped() {
            return None;
        }
        let body = crate::gateway::remote_worker_address(&grant.root, permit, &lineage, after)?;
        return scoped().then_some(body);
    }
    let worker = match (policy, command.worker) {
        // A refresh may overlap the final signed handoff. Reading this
        // original receipt never creates or reopens a start slot.
        (Permit::Reconcile { subject }, Some(WorkerOperation::Refresh { nonce, .. }))
            if *subject == NonZeroU32::MIN && nonce == slot.nonce =>
        {
            return Some(ResultBody::Receipt {
                observation: accepted()?,
            });
        }
        (Permit::StartWorker { .. }, Some(op)) if op == first && slot.result.is_none() => op,
        (Permit::WorkerResult, Some(op @ WorkerOperation::Finish { nonce, .. }))
            if nonce == slot.nonce =>
        {
            accepted()?;
            if slot.result.is_some_and(|prior| prior != op) {
                return None;
            }
            slot.result = Some(op);
            op
        }
        _ => return None,
    };
    let evidence = worker.commitment()?;
    match book.lookup(&command)? {
        Some(prior) if prior.stage == Stage::Consumed && prior.evidence == Some(evidence) => {
            return Some(ResultBody::Receipt { observation: prior });
        }
        Some(prior) if already_recorded && prior.stage == Stage::Admitted => {}
        Some(_) => return None,
        None => {
            book.begin(&command, current)?;
        }
    }
    let bytes = serde_json::to_vec(&slot).ok()?;
    let scoped = || {
        current()
            && Timestamp::now() < slot.stop_at
            && native_worker::held(&store, &key, &parent, permit, Some(&lineage)).is_some()
    };
    // The waiting owner reads the boot first. An inbox after it could be
    // mistaken for a worker that takes no messages.
    if !already_recorded && book.policy.grants.contains(&Permit::WorkerMessages) {
        native_worker::open_inbox(&store, &key, channel.commitment, slot.nonce, &scoped)?;
    }
    store
        .write_sidecar_checked("worker_boot", &key, &bytes, || {
            if scoped() {
                Ok(())
            } else {
                Err(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
            }
        })
        .ok()?;
    let mut row = observation(&command, Stage::Consumed);
    row.evidence = Some(evidence);
    let observation = book.record(&command, row, &scoped)?;
    Some(ResultBody::Receipt { observation })
}

/// Publish only a durably consumed, signed handoff to the waiting owner.
/// A lost network response cannot cause the original job to run locally.
pub(super) fn finalize(
    channel: &Channels,
    grant: &Grant,
    command: Request,
    current: &dyn Fn() -> bool,
) -> Option<()> {
    let Some(op @ WorkerOperation::Finish { nonce, .. }) = command.worker else {
        return None;
    };
    let row = channel.journal.lookup(&command)??;
    let permit = channel.journal.policy.grants.first()?;
    let parent = channel.parent(grant)?;
    let key = native_worker::slot(&parent.job.id, grant.attempt)?;
    let store = RecordStore::<()>::create_ambient(channel.parent_jobs.root()).ok()?;
    let lineage = lineage(grant);
    let bytes = store.read_sidecar("worker_boot", &key).ok()??;
    if bytes.len() > 4096 {
        return None;
    }
    let slot: Boot = serde_json::from_slice(&bytes).ok()?;
    if slot.nonce != nonce
        || slot.operation
            != channel
                .journal
                .policy
                .request(channel.journal.scope, 0, 0)?
                .operation
        || slot.result != Some(op)
    {
        return None;
    }
    let scoped = || {
        current()
            && Timestamp::now() < slot.stop_at
            && native_worker::held(&store, &key, &parent, permit, Some(&lineage)).is_some()
    };
    if row.stage != Stage::Consumed || row.evidence != op.commitment() || !scoped() {
        return None;
    }
    native_worker::received(&store, &key, channel.commitment, op, &scoped)
}
