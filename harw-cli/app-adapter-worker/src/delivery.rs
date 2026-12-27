//! Publish only the recipient-sealed result of an already settled operation.
//! Publication never invokes the provider, spends a reservation or reacquires
//! the owner journal. After an ambiguous write, query status before recovery.
use harw_app_adapter::private_job::{Charge, PieceReceipt};
use harw_app_adapter_host::Admission;
use harw_job_core::{JobClaim, JobKind, JobOutcome, WorkId};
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
    pub text: &'a str,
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

impl Stage<'_> {
    /// The caller holds the current assignment and app grant, after settling
    /// the charge. The last check must not re-enter the job store.
    pub fn publish(
        &self,
        store: &FsJobRecordStore,
        output: Delivery<'_>,
        wrapper: &dyn DekWrapper,
        now: u64,
        current: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.check_translation(now)?;
        let r = output.receipt;
        check_receipt(self.admission, r)?;
        let claim = output.claim;
        let epoch = claim.token.epoch;
        if epoch != self.claim_epoch || r.claim_epoch != epoch
            || !claim.lease.matches_token(&claim.token)
            || claim.lease.is_expired(Timestamp::now())
            || output.binding == [0; 32] || output.recipient != recipient(wrapper)?
            || output.text.trim().is_empty() || output.text.len() > 8192
            || output.text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            || r.result_digest != *blake3::hash(output.text.as_bytes()).as_bytes()
        {
            return Err(Error::Denied);
        }
        let body = Body {
            job: &claim.job.id, binding: output.binding, epoch, text: output.text,
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&body).map_err(|_| Error::Invalid)?);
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
        struct Refused;
        impl From<StoreError> for Refused {
            fn from(_: StoreError) -> Self { Self }
        }
        store.records().update_locked_checked(
            claim.job.id.as_str(),
            |row| {
                if row.job.id != claim.job.id || row.scope != claim.scope
                    || row.job.kind != JobKind::Custom("app-adapter.private-translate.v1".into())
                    || row.job.attempts != claim.job.attempts
                    || row.input != serde_json::json!({ "adapter_binding_v1": output.binding })
                    || row.cancellation.is_some() || row.completion.is_some()
                    || row.lease.as_ref() != Some(&claim.lease)
                {
                    return Err(Refused);
                }
                mechanics::complete(row, &claim.token, Timestamp::now(), JobOutcome::Succeeded { result })?;
                Ok(())
            },
            || {
                if claim.lease.is_expired(Timestamp::now()) {
                    return Err(Refused);
                }
                current().map_err(|_| Refused)
            },
        ).map_err(|_| Error::Custody)
    }
}
