//! Trusted composition on the enrolled device. Only the app's native host
//! installs a resolver. Android sees scoped handles, never a signer or port.
use super::*;
use harw_protocol::{ContentPart, SessionFrame, TurnEvent, TurnItem, session_wire::HistoryParams};
use harw_secrets::DekWrapper;
use harw_types::{MessagePhase, TurnId};
use std::{path::PathBuf, sync::RwLock};

/// Resolve inside the authenticated app process on every lookup. The owner
/// checks UID/package/signer, device, tenant, installed instance, profile,
/// enrollment generation, expiry and action grant. The reference is not a
/// bearer token. Fresh is legal only on first issuance, never after rollback.
pub(super) trait Enrollment: Send + Sync {
    fn invalidate(&self);
    fn resolve(&self, reference: u64, restore: bool) -> Option<Approval>;
}
#[derive(Clone)]
pub(super) struct Approval {
    pub port: Arc<PairedAppPort>,
    pub grant: Arc<dyn CurrentGrant>,
    /// Stable per owner/device/app installation and profile across reconnects.
    pub partition: [u8; 32],
    /// Immutable owner commitment to the exact app grant and target.
    pub binding: [u8; 32],
    pub directory: PathBuf,
    pub keys: Arc<dyn DekWrapper + Send + Sync>,
    pub target: Target,
}
#[derive(Clone)]
pub(super) enum Target {
    Job { job: WorkId, rights: JobRights },
    ChatSend { session: SessionId, head: Cursor, key: String },
    // The turn and its cursor window must come from trusted correlation,
    // never from "the last answer" or a position in the server queue.
    ChatRead { session: SessionId, turn: TurnId, after: Cursor, before: Cursor },
}

static OWNER: RwLock<Option<Arc<dyn Enrollment>>> = RwLock::new(None);
pub(super) fn install_native_owner(owner: Arc<dyn Enrollment>) -> bool {
    let Ok(mut slot) = OWNER.write() else { return false; };
    if let Some(old) = slot.as_ref() {
        if Arc::ptr_eq(old, &owner) { return true; }
        old.invalidate();
    }
    *slot = Some(owner);
    true
}

#[derive(uniffi::Object)]
pub struct RegisteredApp {
    job: Option<Arc<PairedJob>>,
    chat: Option<Arc<PairedChatMessage>>,
    read: Option<Arc<PairedChatRead>>,
}
#[uniffi::export]
impl RegisteredApp {
    pub fn job(&self) -> Option<Arc<PairedJob>> {
        self.job.clone().filter(|h| h.grant.current())
    }
    pub fn message(&self) -> Option<Arc<PairedChatMessage>> {
        self.chat.clone().filter(|h| h.grant.current())
    }
    pub fn responses(&self) -> Option<Arc<PairedChatRead>> {
        self.read.clone().filter(|h| h.grant.current())
    }
}
#[uniffi::export]
pub fn lookup_registered_app(reference: u64) -> Option<Arc<RegisteredApp>> {
    resolve(reference, false)
}
#[uniffi::export]
pub fn restore_registered_app(reference: u64) -> Option<Arc<RegisteredApp>> {
    resolve(reference, true)
}
fn resolve(reference: u64, restore: bool) -> Option<Arc<RegisteredApp>> {
    if reference == 0 { return None; }
    let Approval { port, grant, partition, binding, directory, keys, target } =
        OWNER.read().ok()?.as_ref()?.resolve(reference, restore)?;
    if !grant.current() || binding == [0; 32] || partition == [0; 32] { return None; }
    let mut app = RegisteredApp { job: None, chat: None, read: None };
    match target {
        Target::Job { job, rights } => {
            let vault = Arc::new(Vault::open(&directory, keys, partition, job.as_str().to_owned(),
                binding, 1, !restore, grant.as_ref())?);
            let state = vault.read()?;
            app.job = Some(Arc::new(PairedJob {
                port, grant: grant.clone(), job, binding, vault, rights,
                sent: AtomicBool::new(restore || state.sent),
                seen: Mutex::new((state.revision, state.commitment)),
            }));
        }
        Target::ChatSend { session, head, key } => {
            if key.trim().is_empty() || key.len() > 128 { return None; }
            let operation = format!("{}:{}:{}", session.as_str().len(), session.as_str(), key);
            let vault = Arc::new(Vault::open(&directory, keys, partition, operation,
                binding, 2, !restore, grant.as_ref())?);
            let sent = restore || vault.read()?.sent;
            app.chat = Some(Arc::new(PairedChatMessage {
                port, grant: grant.clone(), session, head, key, vault, sent: AtomicBool::new(sent),
            }));
        }
        Target::ChatRead { session, turn, after, before } => {
            if after.generation != before.generation || after >= before { return None; }
            app.read = Some(Arc::new(PairedChatRead {
                port, grant: grant.clone(), session, turn, after, before,
            }));
        }
    }
    grant.current().then(|| Arc::new(app))
}

#[derive(uniffi::Object)]
pub struct PairedChatRead {
    port: Arc<PairedAppPort>,
    grant: Arc<dyn CurrentGrant>,
    session: SessionId,
    turn: TurnId,
    after: Cursor,
    before: Cursor,
}
#[derive(uniffi::Enum)]
pub enum ChatPage {
    Text { values: Vec<String>, generation: u32, durable: u64, live: u32 },
    End, Revoked, Unavailable,
}
#[uniffi::export]
impl PairedChatRead {
    /// Read at most 32 frames backwards. Render returned values as plain text.
    pub async fn page(&self, before_durable: u64, before_live: u32) -> ChatPage {
        if !self.grant.current() { return ChatPage::Revoked; }
        let before = if (before_durable, before_live) == (0, 0) { self.before }
            else { Cursor { generation: self.before.generation, durable: before_durable, live: before_live } };
        if before > self.before || before <= self.after { return ChatPage::End; }
        let Ok(mut frames) = self.port.history(HistoryParams {
            session_id: self.session.clone(), before, limit: 32,
        }).await else { return ChatPage::Unavailable; };
        if !self.grant.current() { return ChatPage::Revoked; }
        if frames.is_empty() { return ChatPage::End; }
        if frames.len() > 32 { return ChatPage::Unavailable; }
        frames.sort_by_key(|f| f.cursor);
        let next = frames[0].cursor;
        let mut values = Vec::new();
        let mut size = 0usize;
        for f in frames {
            if f.session_id != self.session || f.cursor.generation != self.after.generation
                || f.cursor >= before { return ChatPage::Unavailable; }
            if f.cursor <= self.after { continue; }
            if let SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id, item: TurnItem::AssistantMessage(message),
            }) = f.frame {
                if turn_id != self.turn || !matches!(message.phase, Some(MessagePhase::FinalAnswer)) {
                    continue;
                }
                for part in message.content {
                    if let ContentPart::Text { text } = part {
                        size = size.saturating_add(text.len());
                        if size > 65536 || values.len() >= 64 { return ChatPage::Unavailable; }
                        values.push(text);
                    }
                }
            }
        }
        if !self.grant.current() { return ChatPage::Revoked; }
        if values.is_empty() && next <= self.after { return ChatPage::End; }
        ChatPage::Text { values, generation: next.generation, durable: next.durable, live: next.live }
    }
}
