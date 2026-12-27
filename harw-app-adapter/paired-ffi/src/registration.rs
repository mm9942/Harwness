//! Trusted composition on the enrolled device. Only the app's native host
//! installs a resolver. Android sees scoped handles, never a signer or port.
use super::*;
use harw_protocol::{ContentPart, SessionFrame, TurnEvent, TurnItem, session_wire::HistoryParams};
use harw_types::{MessagePhase, TurnId};
use std::sync::RwLock;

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
    pub grant: Arc<node::Lease>,
    pub vault: Option<Arc<Vault>>,
    pub restore_only: bool,
    pub binding: [u8; 32],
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
    let Approval { port, grant, binding, vault, restore_only, target } =
        OWNER.read().ok()?.as_ref()?.resolve(reference, restore)?;
    if !grant.current() || binding == [0; 32] { return None; }
    let restore = restore || restore_only;
    let mut app = RegisteredApp { job: None, chat: None, read: None };
    match target {
        Target::Job { job, rights } => {
            let vault = vault?;
            if vault.slot() != rights.literal_slot { return None; }
            let state = vault.read()?;
            app.job = Some(Arc::new(PairedJob {
                port, grant: grant.clone(), job, binding, vault, rights,
                sent: AtomicBool::new(restore || state.sent),
                seen: Mutex::new((state.revision, state.commitment)),
            }));
        }
        Target::ChatSend { session, head, key } => {
            if key.trim().is_empty() || key.len() > 128 { return None; }
            let vault = vault?;
            let sent = vault.read()?.sent || restore;
            app.chat = Some(Arc::new(PairedChatMessage {
                port, grant: grant.clone(), session, head, key, vault, sent: AtomicBool::new(sent),
            }));
        }
        Target::ChatRead { session, turn, after, before } => {
            if after.generation != before.generation || after.durable >= before.durable { return None; }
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
    grant: Arc<node::Lease>,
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
    /// Start at (0, 0), then pass both returned cursor fields unchanged until End.
    pub async fn page(&self, before_durable: u64, before_live: u32) -> ChatPage {
        if !self.grant.current() { return ChatPage::Revoked; }
        let Some(before) = history_bound(self.after, self.before, before_durable, before_live)
            else { return ChatPage::End; };
        let frames = match self.port.history(&self.grant, HistoryParams {
            session_id: self.session.clone(), before, limit: 32,
        }).await {
            Ok(frames) => frames,
            Err(PortError::Revoked) => return ChatPage::Revoked,
            Err(_) => return ChatPage::Unavailable,
        };
        if !self.grant.current() { return ChatPage::Revoked; }
        if frames.is_empty() { return ChatPage::End; }
        if frames.len() > 32 { return ChatPage::Unavailable; }
        let Some(next) = continuation(self.after, before, frames.iter().map(|f| f.cursor))
            else { return ChatPage::Unavailable; };
        let mut values = Vec::new();
        let mut size = 0usize;
        for f in frames {
            if f.session_id != self.session { return ChatPage::Unavailable; }
            if f.cursor.durable <= self.after.durable { continue; }
            if matches!(&f.frame, SessionFrame::HistoryReplaced { .. }) {
                return ChatPage::Unavailable;
            }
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
        if values.is_empty() && next.durable <= self.after.durable { return ChatPage::End; }
        ChatPage::Text { values, generation: next.generation, durable: next.durable, live: next.live }
    }
}

// Session history reads sequence < before.durable, but its envelopes carry
// sequence + 1. (0, 0) starts the first page. (0, 1) is a local end marker
// that is never sent to the host. A durable lower bound is inclusive here
// because it is the first sequence *after* the approved submit head.
fn history_bound(after: Cursor, head: Cursor, durable: u64, live: u32) -> Option<Cursor> {
    if live != 0 || after.generation != head.generation { return None; }
    let durable = if durable == 0 { head.durable } else { durable };
    (durable > after.durable && durable <= head.durable)
        .then_some(Cursor { generation: head.generation, durable, live: 0 })
}

fn continuation(after: Cursor, before: Cursor,
    cursors: impl Iterator<Item = Cursor>) -> Option<Cursor> {
    let mut previous = 0;
    let mut oldest = None;
    for c in cursors {
        if c.generation != before.generation || c.live != 0
            || c.durable <= previous || c.durable > before.durable { return None; }
        previous = c.durable;
        oldest.get_or_insert(c.durable);
    }
    let durable = oldest?.checked_sub(1)?.max(after.durable);
    Some(Cursor { generation: before.generation, durable, live: u32::from(durable == 0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(durable: u64) -> Cursor { Cursor { generation: 4, durable, live: 0 } }

    #[test]
    fn history_uses_exclusive_sequence_and_next_unseen_cursor() {
        // Same two pages as harw-session-host replay::history_before_pages_backwards.
        let high = history_bound(at(0), at(5), 0, 0).unwrap();
        let older = continuation(at(0), high, [at(4), at(5)].into_iter()).unwrap();
        assert!(older == at(3));
        let terminal = continuation(at(0), older, [at(1), at(2)].into_iter()).unwrap();
        assert!(history_bound(at(0), high, terminal.durable, terminal.live).is_none());
        assert!(continuation(at(2), high, [at(1), at(4)].into_iter()) == Some(at(2)));
        assert!(history_bound(at(2), high, 2, 0).is_none());
        assert!(history_bound(at(2), high, 6, 0).is_none());
    }

    #[test]
    fn malformed_history_never_advances() {
        for bad in [vec![at(0)], vec![at(6)], vec![at(2), at(2)], vec![at(3), at(2)],
            vec![Cursor { generation: 3, ..at(1) }], vec![Cursor { live: 1, ..at(2) }]]
        {
            assert!(continuation(at(0), at(5), bad.into_iter()).is_none());
        }
    }
}
