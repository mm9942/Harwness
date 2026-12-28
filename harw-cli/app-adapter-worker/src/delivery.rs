//! Publish only the recipient-sealed result of an already settled operation.
//! Publication never invokes the provider, spends a reservation or reacquires
//! the owner journal. After an ambiguous write, query status before recovery.
use harw_app_adapter::private_job::{Charge, PieceReceipt};
use harw_app_adapter_host::Admission;
use harw_job_core::{JobClaim, JobKind, JobOutcome, JobState, StoredJob, WorkId};
use harw_job_store::{FsJobRecordStore, StoreError, mechanics};
use harw_protocol::app_adapter::SealedReceipt;
use harw_secrets::{CryptoPolicy, DekWrapper, SecretId, envelope};
use harw_translation_memory::{Error, Result};
use jiff::Timestamp;
use serde::Serialize;
use zeroize::Zeroizing;

use super::Stage;

#[derive(Serialize)]
struct Body<'a> {
    job: &'a WorkId,
    binding: [u8; 32],
    epoch: u64,
    text: &'a str,
}

/// The trusted recipient registry must bind this reference to the exact
/// installation key, not a device-wide or operator-wide decryption key.
pub fn recipient(wrapper: &dyn DekWrapper) -> Result<[u8; 32]> {
    let id = (wrapper.profile_id(), wrapper.key_id(), wrapper.key_generation());
    let bytes = serde_json::to_vec(&id).map_err(|_| Error::Invalid)?;
    Ok(blake3::derive_key("harwness.app-adapter.recipient.v1", &bytes))
}

/// Supplied from the live owner approval and settled encrypted journal.
/// No app-facing constructor or deserializer.
pub struct Delivery<'a> {
    pub claim: &'a JobClaim,
    pub binding: [u8; 32],
    pub recipient: [u8; 32],
    pub receipt: &'a PieceReceipt,
    pub payload: Payload<'a>,
}

pub enum Payload<'a> {
    Single(&'a str),
    Page(super::page::SettledPage),
}

/// Shared local checks after the trusted owner opens its settled journal.
/// Only the owner can prove settlement, including the monetary charge.
pub(super) fn check_receipt(admission: &Admission, receipt: &PieceReceipt) -> Result<()> {
    receipt.check_commit(&admission.request, admission.projection)
        .map_err(|_| Error::Denied)?;
    if receipt.charge_state != Charge::Reported
        || !matches!(receipt.usage, Some(tokens) if tokens <= admission.ceiling.tokens)
    {
        return Err(Error::Denied);
    }
    Ok(())
}

/// An opaque, single-use publication prepared outside the host's epoch
/// lock. Keep the approved owner time window separate from the job lease.
pub struct SealedDelivery<'a> {
    claim: &'a JobClaim,
    binding: [u8; 32],
    window: std::ops::Range<u64>,
    result: serde_json::Value,
}

impl SealedDelivery<'_> {
    pub(crate) fn receipt(&self) -> Result<SealedReceipt> {
        serde_json::from_value(self.result.get("receipt").ok_or(Error::Invalid)?.clone())
            .map_err(|_| Error::Invalid)
    }

    /// The caller holds the current grant and host epoch through this write.
    /// Recheck the independent checkpoint inside the final job fence and
    /// return the fresh owner clock sample from that check.
    pub fn commit(
        self,
        store: &FsJobRecordStore,
        current: impl FnOnce() -> Result<u64>,
    ) -> Result<()> {
        self.commit_at(store, Timestamp::now, current)
    }

    fn commit_at(
        self,
        store: &FsJobRecordStore,
        clock: impl Fn() -> Timestamp,
        current: impl FnOnce() -> Result<u64>,
    ) -> Result<()> {
        let Self { claim, binding, window, result } = self;
        commit_delivery(store, claim, binding, result, clock, || {
            if !window.contains(&current()?) { return Err(Error::Stale); }
            Ok(())
        })
    }
}

impl Stage<'_> {
    /// The caller holds the current assignment and app grant, after settling
    /// the charge. The last check returns fresh owner time and must not
    /// re-enter the job store.
    pub fn publish(
        &self,
        store: &FsJobRecordStore,
        output: Delivery<'_>,
        wrapper: &dyn DekWrapper,
        now: u64,
        current: impl FnOnce() -> Result<u64>,
    ) -> Result<()> {
        self.seal_delivery(output, wrapper, now)?.commit(store, current)
    }

    /// Seal the checked result without changing the job. Revalidate the
    /// host, membership, assignment and recipient before committing it.
    pub fn seal_delivery<'a>(
        &self,
        output: Delivery<'a>,
        wrapper: &dyn DekWrapper,
        now: u64,
    ) -> Result<SealedDelivery<'a>> {
        self.seal_for(output, wrapper, now, None)
    }

    pub(crate) fn seal_for<'a>(
        &self, output: Delivery<'a>, wrapper: &dyn DekWrapper, now: u64,
        review: Option<&harw_protocol::app_adapter::series::delivery::Review>,
    ) -> Result<SealedDelivery<'a>> {
        if review.is_some() { self.check(now)?; } else { self.check_translation(now)?; }
        let r = output.receipt;
        check_receipt(self.admission, r)?;
        let claim = output.claim;
        let epoch = claim.token.epoch;
        if epoch != self.claim_epoch || r.claim_epoch != epoch
            || !claim.lease.matches_token(&claim.token)
            || output.binding == [0; 32] || output.recipient != recipient(wrapper)?
        {
            return Err(Error::Denied);
        }
        let bytes = Zeroizing::new(match (self.page, output.payload) {
            (Some(reviewed), Payload::Page(settled)) => {
                if &settled.batch.page != reviewed.projection()
                    || settled.batch.digest() != Some(r.result_digest)
                    || r.usage != Some(settled.tokens)
                {
                    return Err(Error::Stale);
                }
                let page = harw_protocol::app_adapter::page::PageDelivery {
                    version: 2, job: claim.job.id.clone(), binding: output.binding,
                    epoch, batch: settled.batch, result_digest: r.result_digest,
                };
                match review {
                    None => serde_json::to_vec(&page),
                    Some(pin) if pin.recipient == output.recipient =>
                        serde_json::to_vec(&pin.bind(page).ok_or(Error::Denied)?),
                    Some(_) => return Err(Error::Denied),
                }
            }
            (None, Payload::Single(text)) if review.is_none() => {
                if text.trim().is_empty() || text.len() > 8192
                    || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
                    || r.result_digest != *blake3::hash(text.as_bytes()).as_bytes()
                {
                    return Err(Error::Denied);
                }
                serde_json::to_vec(&Body { job: &claim.job.id, binding: output.binding, epoch, text })
            }
            _ => return Err(Error::Denied),
        }.map_err(|_| Error::Invalid)?);
        let sealed = envelope::seal_v3(wrapper, &CryptoPolicy::strongest(), SecretId::new(), &bytes)
            .map_err(|_| Error::Custody)?;
        let envelope = serde_json::to_vec(&sealed).map_err(|_| Error::Custody)?;
        if envelope.len() > 65_536 || recipient(wrapper)? != output.recipient {
            return Err(Error::Denied);
        }
        let receipt = SealedReceipt {
            job: claim.job.id.clone(), binding: output.binding, epoch,
            digest: *blake3::hash(&envelope).as_bytes(),
        };
        let result = serde_json::json!({ "receipt": receipt, "envelope": envelope });
        Ok(SealedDelivery {
            claim, binding: output.binding, window: self.owner_window(now), result,
        })
    }

    // Use the same half-open owner time interval for dispatch and delivery.
    pub(super) fn owner_window(&self, opened: u64) -> std::ops::Range<u64> {
        let last = self.admission.request.deadline
            .min(self.grant.expires_at)
            .min(self.grant.plan.expires_at);
        opened..last
    }
}

/// Renewals move expiry without changing the original wall limit or identity.
pub fn live_until(
    row: &StoredJob, claim: &JobClaim, binding: [u8; 32], now: Timestamp,
) -> Result<Timestamp> {
    let lease = row.lease.as_ref().ok_or(Error::Stale)?;
    if row.job.id != claim.job.id || row.scope != claim.scope
        || row.job.kind != JobKind::Custom("app-adapter.private-translate.v1".into())
        || row.job.state != JobState::Running || row.job.attempts != claim.job.attempts
        || row.job.budget != claim.job.budget || binding == [0; 32]
        || row.input != serde_json::json!({ "adapter_binding_v1": binding })
        || row.cancellation.is_some() || row.completion.is_some()
        || row.lease_epoch == 0 || row.lease_epoch != claim.token.epoch
        || claim.token.work_id != row.job.id || !lease.matches_token(&claim.token)
        || !claim.lease.matches_token(&claim.token) || lease.holder != claim.lease.holder
        || lease.acquired_at != claim.lease.acquired_at || lease.ttl != claim.lease.ttl
        || lease.heartbeat_at < claim.lease.heartbeat_at || lease.heartbeat_at < lease.acquired_at
        || now < lease.heartbeat_at
    {
        return Err(Error::Stale);
    }
    let wall = row.job.budget.max_wall.ok_or(Error::Denied)?;
    let limit = lease.acquired_at.checked_add(wall).map_err(|_| Error::Invalid)?;
    let until = lease.expires_at.min(limit);
    if now >= until { return Err(Error::Stale); }
    Ok(until)
}

fn commit_delivery(
    store: &FsJobRecordStore, claim: &JobClaim, binding: [u8; 32],
    result: serde_json::Value, clock: impl Fn() -> Timestamp,
    current: impl FnOnce() -> Result<()>,
) -> Result<()> {
    struct Refused;
    impl From<StoreError> for Refused {
        fn from(_: StoreError) -> Self { Self }
    }
    // Both callbacks run under the same record lock. complete removes the
    // lease from the staged row. Never persist a future completion timestamp
    // if the host clock rolls back while checking the owner checkpoint.
    let window = std::cell::Cell::new(None);
    store.records().update_locked_checked(
        claim.job.id.as_str(),
        |row| {
            let now = clock();
            let until = live_until(row, claim, binding, now).map_err(|_| Refused)?;
            window.set(Some((now, until)));
            mechanics::complete(row, &claim.token, now, JobOutcome::Succeeded { result })?;
            Ok(())
        },
        || {
            current().map_err(|_| Refused)?;
            let (completed_at, deadline) = window.get().ok_or(Refused)?;
            if !(completed_at..deadline).contains(&clock()) {
                return Err(Refused);
            }
            Ok(())
        },
    ).map_err(|_| Error::Custody)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_job_core::{Budget, Job, JobCancellation, JobScope, RetryPolicy};
    use harw_types::{ApprovalActor, TenantId, WorkspaceId};
    use jiff::SignedDuration;

    #[test]
    fn renewed_claim_allows_one_publication_within_original_wall_limit()
        -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let tmp = tempfile::tempdir()?;
        let store = FsJobRecordStore::create_ambient(tmp.path())?;
        let at = Timestamp::from_second;
        let start = at(100)?;
        let mut job = Job::new(
            WorkId::new(), JobKind::Custom("app-adapter.private-translate.v1".into()),
            Budget { max_tokens: Some(50), max_tool_calls: Some(0),
                max_wall: Some(SignedDuration::from_secs(30)) },
            RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)?, start,
        );
        job.mark_ready(start)?;
        let binding = [3_u8; 32];
        let mut row = StoredJob {
            job,
            scope: JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("work"),
                ApprovalActor::Operator { id: "device:phone".into() }),
            input: serde_json::json!({ "adapter_binding_v1": binding }),
            submitted_at: start, not_before: start, lease: None, lease_epoch: 0,
            completion: None, cancellation: None, revision: 1, trace: None,
        };
        let claim = mechanics::claim(&mut row, "worker", SignedDuration::from_secs(10),
            start, "one".into())?;
        let renewed = mechanics::renew(&mut row, &claim.token, at(109)?)?;
        let now = at(111)?;
        assert!(claim.lease.is_expired(now));
        assert_eq!(renewed.token(), claim.token);
        assert!(live_until(&row, &claim, binding, at(108)?).is_err());
        assert_eq!(live_until(&row, &claim, binding, at(109)?), Ok(at(119)?));
        assert_eq!(live_until(&row, &claim, binding, now), Ok(at(119)?));
        assert!(live_until(&row, &claim, binding, at(119)?).is_err());
        let mut other = row.clone();
        other.lease.as_mut().ok_or("missing lease")?.holder = "other".into();
        assert!(live_until(&other, &claim, binding, now).is_err());
        let mut next = row.clone();
        next.lease_epoch += 1;
        assert!(live_until(&next, &claim, binding, now).is_err());
        let mut cancelled = row.clone();
        mechanics::cancel(&mut cancelled, JobCancellation {
            cancelled_at: now, cancelled_by: row.scope.submitter().clone(), reason: "stop".into(),
        })?;
        assert!(live_until(&cancelled, &claim, binding, now).is_err());
        let mut extended = row.clone();
        mechanics::renew(&mut extended, &claim.token, at(118)?)?;
        mechanics::renew(&mut extended, &claim.token, at(127)?)?;
        assert!(live_until(&extended, &claim, binding, at(130)?).is_err());

        store.records().create_once(&row)?;
        // The lease is still valid. A wrap that outlives the approved
        // request or a backwards owner clock must leave the row untouched.
        let (a, plan, scope) = crate::review::tests::inputs();
        let mut stage = crate::review::tests::fixture(&a, &plan, &scope, false);
        let start_tick = 1;
        let window = stage.owner_window(start_tick);
        assert_eq!(window.end, a.request.deadline);
        stage.grant.expires_at = a.request.deadline - 1;
        let shorter = stage.owner_window(start_tick);
        assert_eq!(shorter.end, stage.grant.expires_at);
        for (window, sample) in [
            (window.clone(), start_tick - 1),
            (window.clone(), window.end),
            (shorter.clone(), shorter.end),
        ] {
            let sealed = SealedDelivery {
                claim: &claim, binding, window, result: serde_json::Value::Null,
            };
            let checked = std::cell::Cell::new(false);
            assert!(sealed.commit_at(&store, || now, || {
                checked.set(true);
                Ok(sample)
            }).is_err());
            assert!(checked.get());
            assert_eq!(store.load(&claim.job.id)?, row);
        }
        // Both samples at 110 and 111 would individually satisfy the renewed
        // lease. The final sample must also be at least the staged time.
        for final_time in [at(110)?, at(119)?] {
            let clock = std::cell::Cell::new(now);
            assert!(commit_delivery(&store, &claim, binding, serde_json::Value::Null,
                || clock.get(), || { clock.set(final_time); Ok(()) }).is_err());
            assert_eq!(clock.get(), final_time);
            assert_eq!(store.load(&claim.job.id)?, row);
        }
        let publish = || {
            let sealed = SealedDelivery {
                claim: &claim, binding, window: shorter.clone(), result: serde_json::Value::Null,
            };
            sealed.commit_at(&store, || now, || Ok(shorter.end - 1))
        };
        assert!(publish().is_ok());
        assert!(publish().is_err());
        assert_eq!(store.load(&claim.job.id)?.job.state, JobState::Completed);
        Ok(())
    }
}
