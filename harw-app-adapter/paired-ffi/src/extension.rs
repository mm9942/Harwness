use super::*;
use harw_secrets::{DekWrapper, SecretRecord, envelope};
use secrecy::ExposeSecret;
use serde::Deserialize;

type Right = Option<Arc<dyn CurrentGrant>>;

#[derive(Clone, Default)]
pub struct JobRights {
    pub(super) page: Option<Arc<PageApproval>>,
    pub(super) literal_slot: Option<u64>,
    pub submit: Right,
    pub status: Right,
    pub result: Right,
    pub pause: Right,
    pub resume: Right,
    pub cancel: Right,
    pub resolve: Right,
    // Different from the local intent/receipt custody key.
    pub recipient_pin: Option<[u8; 32]>,
    pub recipient: Option<Arc<dyn DekWrapper + Send + Sync>>,
}

#[derive(uniffi::Enum)]
pub enum JobControl { Pause, Resume, Cancel }

#[derive(uniffi::Enum)]
pub enum TextProjection {
    PlainText { text: String }, Denied, Revoked, Unavailable, Stale, Invalid,
}

/// The slot comes only from authenticated native compiler custody.
/// The worker returns one literal and never controls its destination.
#[derive(uniffi::Enum)]
pub enum SlotProjection {
    Literal { slot_id: u64, text: String, epoch: u64, digest: Vec<u8> },
    Denied, Revoked, Unavailable, Stale, Invalid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plain {
    job: WorkId,
    binding: [u8; 32],
    epoch: u64,
    text: String,
}

impl PairedJob {
    fn control_request(&self, action: JobControl, revision: u64) -> (&Right, Request) {
        let job = self.job.clone();
        match action {
            JobControl::Pause => (&self.rights.pause, Request::Pause { job, revision }),
            JobControl::Resume => (&self.rights.resume, Request::Resume { job, revision }),
            JobControl::Cancel => (&self.rights.cancel, Request::Cancel { job, revision }),
        }
    }

    pub(super) fn allowed(&self, right: &Right) -> bool {
        self.grant.current() && right.as_ref().is_some_and(|r| r.current())
    }
}

#[uniffi::export]
impl PairedJob {
    pub fn supports_control(&self) -> bool {
        [JobControl::Pause, JobControl::Resume, JobControl::Cancel].into_iter()
            .any(|a| self.can_control(a))
    }

    pub fn can_control(&self, action: JobControl) -> bool {
        let (right, _) = self.control_request(action, 1);
        self.allowed(right)
    }

    pub async fn control(&self, action: JobControl, revision: u64) -> JobResponse {
        let (right, request) = self.control_request(action, revision);
        if !self.allowed(right) { return JobResponse::Denied; }
        if revision == 0 { return JobResponse::Stale; }
        // A lost acknowledgment requires observation. Never repeat a write
        // or issue a competing control for the same observed revision.
        if !self.vault.change(self.grant.as_ref(), |s| {
            if s.revision != revision || s.last_control == Some(revision)
                || s.commitment.is_some() { return false; }
            s.last_control = Some(revision);
            true
        }) { return JobResponse::AckUnknown; }
        if !self.allowed(right) { return JobResponse::Revoked; }
        let result = self.request(request).await;
        if !self.allowed(right) { return JobResponse::Revoked; }
        result
    }

    /// Compatibility for the existing single-literal ABI.
    pub async fn resolve_text(&self) -> TextProjection {
        match self.resolve_slot().await {
            SlotProjection::Literal { text, .. } => TextProjection::PlainText { text },
            SlotProjection::Denied => TextProjection::Denied,
            SlotProjection::Revoked => TextProjection::Revoked,
            SlotProjection::Unavailable => TextProjection::Unavailable,
            SlotProjection::Stale => TextProjection::Stale,
            SlotProjection::Invalid => TextProjection::Invalid,
        }
    }

    pub async fn resolve_slot(&self) -> SlotProjection {
        if self.rights.page.is_some() || self.vault.page().is_some() { return SlotProjection::Denied; }
        let Some(slot_id) = self.vault.slot().filter(|id| *id != 0) else {
            return SlotProjection::Denied;
        };
        if self.rights.literal_slot != Some(slot_id) { return SlotProjection::Stale; }
        let (receipt, clear) = match self.open_delivery().await {
            Ok(pair) => pair,
            Err(error) => return error,
        };
        let (epoch, digest) = (receipt.epoch, receipt.digest);
        let right = &self.rights.resolve;
        let Ok(text) = serde_json::from_slice::<Plain>(clear.expose_secret())
            else { return SlotProjection::Invalid; };
        if text.job != self.job || text.binding != self.binding || text.epoch != epoch
            || text.text.len() > 8192 || text.text.trim().is_empty()
            || text.text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
            return SlotProjection::Invalid;
        }
        if self.vault.read().and_then(|s| s.commitment) != Some((epoch, digest)) {
            return SlotProjection::Stale;
        }
        if !self.allowed(right) { return SlotProjection::Revoked; }
        SlotProjection::Literal { slot_id, text: text.text, epoch, digest: digest.to_vec() }
    }
}

impl PairedJob {
    pub(super) async fn open_delivery(&self) -> Result<
        (harw_protocol::app_adapter::SealedReceipt, secrecy::SecretBox<[u8]>), SlotProjection>
    {
        let right = &self.rights.resolve;
        if !self.allowed(right) { return Err(SlotProjection::Denied); }
        let Some(keys) = &self.rights.recipient else { return Err(SlotProjection::Unavailable); };
        let Some((epoch, digest)) = self.vault.read().and_then(|s| s.commitment)
            else { return Err(SlotProjection::Stale); };
        let Some(pin) = self.rights.recipient_pin else { return Err(SlotProjection::Denied); };
        let Ok(identity) = serde_json::to_vec(&(keys.profile_id(), keys.key_id(), keys.key_generation()))
            else { return Err(SlotProjection::Invalid); };
        if pin != blake3::derive_key("harwness.app-adapter.recipient.v1", &identity) {
            return Err(SlotProjection::Denied);
        }
        let request = Request::Resolve { job: self.job.clone(), epoch, digest };
        let page = self.rights.page.as_deref();
        let reply = self.port.app_adapter_job(&self.grant, page, request).await;
        if page.is_some_and(|p| !p.current()) { return Err(SlotProjection::Stale); }
        let (receipt, bytes) = match reply {
            Ok(Reply::Encrypted { receipt, envelope }) => (receipt, envelope),
            Err(PortError::Revoked) => return Err(SlotProjection::Revoked),
            _ => return Err(SlotProjection::Unavailable),
        };
        if !self.allowed(right) { return Err(SlotProjection::Revoked); }
        if receipt.job != self.job || receipt.binding != self.binding || receipt.epoch != epoch
            || receipt.digest != digest || bytes.is_empty() || bytes.len() > 65536
            || blake3::hash(&bytes).as_bytes() != &digest { return Err(SlotProjection::Invalid); }
        let Ok(record) = serde_json::from_slice::<SecretRecord>(&bytes)
            else { return Err(SlotProjection::Invalid); };
        if record.envelope_format != harw_secrets::SecretEnvelopeFormat::KmsWrappedV3
            || record.key_generation.is_none() { return Err(SlotProjection::Invalid); }
        let (Some(profile), Some(key)) = (record.crypto_profile_id.as_deref(), record.key_id.as_deref())
            else { return Err(SlotProjection::Invalid); };
        let Ok(address) = serde_json::to_vec(&(profile, key, record.key_generation))
            else { return Err(SlotProjection::Invalid); };
        if blake3::derive_key("harwness.app-adapter.recipient.v1", &address) != pin {
            return Err(SlotProjection::Denied);
        }
        let Ok(clear) = envelope::open_v3(keys.as_ref(), &record)
            else { return Err(SlotProjection::Denied); };
        if clear.expose_secret().len() > 65536 { return Err(SlotProjection::Invalid); }
        if self.vault.read().and_then(|s| s.commitment) != Some((epoch, digest)) {
            return Err(SlotProjection::Stale);
        }
        if !self.allowed(right) { return Err(SlotProjection::Revoked); }
        Ok((receipt, clear))
    }
}
