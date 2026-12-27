use super::*;
use harw_secrets::{DekWrapper, SecretRecord, envelope};
use secrecy::ExposeSecret;
use serde::Deserialize;

type Right = Option<Arc<dyn CurrentGrant>>;

#[derive(Clone, Default)]
pub struct JobRights {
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

    pub async fn resolve_text(&self) -> TextProjection {
        let right = &self.rights.resolve;
        if !self.allowed(right) { return TextProjection::Denied; }
        let Some(keys) = &self.rights.recipient else { return TextProjection::Unavailable; };
        let Some((epoch, digest)) = self.vault.read().and_then(|s| s.commitment)
            else { return TextProjection::Stale; };
        let Some(pin) = self.rights.recipient_pin else { return TextProjection::Denied; };
        let Ok(identity) = serde_json::to_vec(&(keys.profile_id(), keys.key_id(), keys.key_generation()))
            else { return TextProjection::Invalid; };
        if pin != blake3::derive_key("harwness.app-adapter.recipient.v1", &identity) {
            return TextProjection::Denied;
        }
        let request = Request::Resolve { job: self.job.clone(), epoch, digest };
        let Ok(Reply::Encrypted { receipt, envelope: bytes }) = self.port.app_adapter_job(request).await
            else { return TextProjection::Unavailable; };
        if !self.allowed(right) { return TextProjection::Revoked; }
        if receipt.job != self.job || receipt.binding != self.binding || receipt.epoch != epoch
            || receipt.digest != digest || bytes.is_empty() || bytes.len() > 65536
            || blake3::hash(&bytes).as_bytes() != &digest { return TextProjection::Invalid; }
        let Ok(record) = serde_json::from_slice::<SecretRecord>(&bytes)
            else { return TextProjection::Invalid; };
        if record.envelope_format != harw_secrets::SecretEnvelopeFormat::KmsWrappedV3
            || record.key_generation.is_none() { return TextProjection::Invalid; }
        let (Some(profile), Some(key)) = (record.crypto_profile_id.as_deref(), record.key_id.as_deref())
            else { return TextProjection::Invalid; };
        let Ok(address) = serde_json::to_vec(&(profile, key, record.key_generation))
            else { return TextProjection::Invalid; };
        if blake3::derive_key("harwness.app-adapter.recipient.v1", &address) != pin {
            return TextProjection::Denied;
        }
        let Ok(clear) = envelope::open_v3(keys.as_ref(), &record)
            else { return TextProjection::Denied; };
        if clear.expose_secret().len() > 65536 { return TextProjection::Invalid; }
        let Ok(text) = serde_json::from_slice::<Plain>(clear.expose_secret())
            else { return TextProjection::Invalid; };
        if text.job != self.job || text.binding != self.binding || text.epoch != epoch
            || text.text.len() > 8192 || text.text.trim().is_empty()
            || text.text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
            return TextProjection::Invalid;
        }
        if self.vault.read().and_then(|s| s.commitment) != Some((epoch, digest)) {
            return TextProjection::Stale;
        }
        if !self.allowed(right) { return TextProjection::Revoked; }
        TextProjection::PlainText { text: text.text }
    }
}
