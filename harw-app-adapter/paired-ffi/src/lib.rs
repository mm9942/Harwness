//! Narrow Android exports over an already authenticated SessionPort.
//! The native session owner mints objects after enrollment and app approval.
//! No foreign constructor, endpoint, key, JSON or arbitrary job selector.
use harw_protocol::{Cursor, PortError,
    app_adapter::{Reply, Request, Status},
    session_wire::{SubmitParams, SubmitResult}};
mod mobile;
#[cfg(feature = "companion")]
pub mod companion;
#[cfg(feature = "companion")]
pub mod enrollment;
#[cfg(feature = "companion")]
pub mod offer;
use mobile::PairedAppPort;
pub use mobile::MobileVisit;
use harw_types::{SessionId, WorkId};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
uniffi::setup_scaffolding!();
pub mod node;
pub mod registry;
mod projection;
pub use projection::*;
mod custody;
mod extension;
pub use extension::*;
mod registration;
pub use registration::{RegisteredApp, PairedChatRead, ChatPage, lookup_registered_app, restore_registered_app};
use registration::{Approval, Target, Enrollment};
use custody::Vault;

/// The native owner binds each handle to an immutable approved app, peer,
/// session generation and exact operation. Replacing a grant invalidates it.
pub trait CurrentGrant: Send + Sync {
    fn current(&self) -> bool;
}
#[derive(uniffi::Enum)]
pub enum JobPhase { Pending, Ready, Running, Completed, Blocked, Failed, Cancelled }
#[derive(uniffi::Enum)]
pub enum JobResponse {
    Status { phase: JobPhase, revision: u64 },
    Commitment { epoch: u64, digest: Vec<u8> },
    Denied, Revoked, Stale, Busy, AckUnknown, Unsupported,
}
fn failure(e: PortError) -> JobResponse {
    match e {
        PortError::Denied(_) | PortError::NotFound => JobResponse::Denied,
        PortError::Revoked => JobResponse::Revoked,
        PortError::Protocol(reason) if reason == "app_adapter.job.v1 is not served by this port"
            => JobResponse::Unsupported,
        _ => JobResponse::AckUnknown,
    }
}

#[derive(uniffi::Object)]
pub struct PairedJob {
    port: Arc<PairedAppPort>,
    grant: Arc<node::Lease>,
    job: WorkId,
    rights: JobRights,
    binding: [u8; 32],
    sent: AtomicBool,
    vault: Arc<Vault>,
    seen: Mutex<(u64, Option<(u64, [u8; 32])>)>,
}

impl PairedJob {
    async fn request(&self, request: Request) -> JobResponse {
        if !self.grant.current() { return JobResponse::Revoked; }
        let result = matches!(&request, Request::Result { .. });
        let page = if matches!(&request, Request::Submit { .. }) {
            self.rights.page.as_deref()
        } else { None };
        let reply = self.port.app_adapter_job(&self.grant, page, request).await;
        if page.is_some_and(|p| !p.current()) { return JobResponse::Stale; }
        let Ok(mut seen) = self.seen.lock() else { return JobResponse::AckUnknown; };
        if !self.grant.current() { return JobResponse::Revoked; }
        match reply {
            Ok(Reply::Status { state, revision }) if !result => {
                if revision < seen.0 || (seen.1.is_some() && !matches!(&state, Status::Completed)) {
                    return JobResponse::Stale;
                }
                if !self.vault.change(self.grant.as_ref(), |s| {
                    if revision < s.revision || (s.commitment.is_some() && !matches!(&state, Status::Completed)) { return false; }
                    s.sent = true;
                    s.revision = revision;
                    true
                }) { return JobResponse::AckUnknown; }
                seen.0 = revision;
                let phase = match state {
                    Status::Pending => JobPhase::Pending, Status::Ready => JobPhase::Ready,
                    Status::Running => JobPhase::Running, Status::Completed => JobPhase::Completed,
                    Status::Blocked => JobPhase::Blocked, Status::Failed => JobPhase::Failed,
                    Status::Cancelled => JobPhase::Cancelled,
                };
                JobResponse::Status { phase, revision }
            }
            Ok(Reply::Result { receipt: r }) if result => {
                if r.job != self.job || r.binding != self.binding || r.epoch == 0
                    || r.digest == [0; 32] || seen.1.is_some_and(|v| v != (r.epoch, r.digest)) {
                    return JobResponse::Stale;
                }
                if !self.vault.change(self.grant.as_ref(), |s| {
                    if s.commitment.is_some_and(|v| v != (r.epoch, r.digest)) { return false; }
                    s.sent = true;
                    s.commitment = Some((r.epoch, r.digest));
                    true
                }) { return JobResponse::AckUnknown; }
                seen.1 = Some((r.epoch, r.digest));
                JobResponse::Commitment { epoch: r.epoch, digest: r.digest.to_vec() }
            }
            Err(e) => failure(e),
            _ => JobResponse::AckUnknown,
        }
    }
}

#[uniffi::export]
impl PairedJob {
    pub async fn submit_once(&self) -> JobResponse {
        if !self.allowed(&self.rights.submit) { return JobResponse::Denied; }
        if self.rights.page.as_ref().is_some_and(|p| !p.current()) { return JobResponse::Stale; }
        if self.sent.swap(true, Ordering::AcqRel) || !self.vault.consume(self.grant.as_ref()) { return JobResponse::AckUnknown; }
        if !self.allowed(&self.rights.submit) { return JobResponse::Revoked; }
        if self.rights.page.as_ref().is_some_and(|p| !p.current()) { return JobResponse::Stale; }
        self.request(Request::Submit { job: self.job.clone() }).await
    }
    pub async fn status(&self) -> JobResponse {
        if !self.allowed(&self.rights.status) { return JobResponse::Denied; }
        let reply = self.request(Request::Status { job: self.job.clone() }).await;
        if !self.allowed(&self.rights.status) { return JobResponse::Revoked; }
        reply
    }
    pub async fn result_commitment(&self) -> JobResponse {
        if !self.allowed(&self.rights.result) { return JobResponse::Denied; }
        let reply = self.request(Request::Result { job: self.job.clone() }).await;
        if !self.allowed(&self.rights.result) { return JobResponse::Revoked; }
        reply
    }

}

#[derive(uniffi::Enum)]
pub enum ChatResponse {
    Accepted { position: u32 }, Stale, Busy, Denied, Revoked, AckUnknown,
}

/// Separate consent and session from the translation job. This single
/// message capability has a host-issued idempotency key and expected head.
#[derive(uniffi::Object)]
pub struct PairedChatMessage {
    port: Arc<PairedAppPort>,
    grant: Arc<node::Lease>,
    session: SessionId,
    head: Cursor,
    key: String,
    sent: AtomicBool,
    vault: Arc<Vault>,
}
#[uniffi::export]
impl PairedChatMessage {
    pub async fn submit_text_once(&self, text: String) -> ChatResponse {
        if text.trim().is_empty() || text.len() > 16384 { return ChatResponse::Denied; }
        if !self.grant.current() { return ChatResponse::Revoked; }
        if !self.port.permits_message(&self.session, &self.head, &self.key, &text) {
            return ChatResponse::Denied;
        }
        if self.sent.swap(true, Ordering::AcqRel) || !self.vault.consume(self.grant.as_ref()) { return ChatResponse::AckUnknown; }
        let reply = self.port.submit(&self.grant, SubmitParams {
            session_id: self.session.clone(), text, expect_head: self.head.clone(),
            client_msg_id: self.key.clone(), force: false, images: Vec::new(),
            files: Vec::new(), rewind_before: None,
        }).await;
        if !self.grant.current() { return ChatResponse::Revoked; }
        match reply {
            Ok(SubmitResult::Accepted { position }) => ChatResponse::Accepted { position },
            Ok(SubmitResult::Stale { .. }) => ChatResponse::Stale,
            Ok(SubmitResult::QueueFull) => ChatResponse::Busy,
            Ok(SubmitResult::Denied { .. }) | Err(PortError::Denied(_)) => ChatResponse::Denied,
            Err(PortError::Revoked) => ChatResponse::Revoked,
            Err(_) => ChatResponse::AckUnknown,
        }
    }
}
