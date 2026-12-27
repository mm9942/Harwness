//! Local correlation only. No wire method, transcript capability or grant.
//! The owner must authorize the send before arming, and separately authorize
//! the exact reader at publication. A lost observation is never replayed.

use super::{AppJobVisit, Cursor, EventSink, HostConnection, HostError, SessionId, Slot,
    TurnId, TurnInput, TurnOutcome};
use std::sync::{Arc, OnceLock, Weak};

mod capture;
mod durable;

#[cfg(test)]
mod tests;

struct Request {
    session: SessionId,
    after: Cursor,
    binding: [u8; 32],
    key: String,
    prompt: blake3::Hash,
}

impl Request {
    fn matches(&self, input: &TurnInput) -> bool {
        self.session == input.session_id && self.key == input.client_msg_id
            && input.rewind_before.is_none() && input.rewrite_replacement_id.is_none()
            && input.files.is_empty() && input.file_context.is_empty() && input.images.is_empty()
            && input.text.len() <= 16_384 && self.prompt == blake3::hash(input.text.as_bytes())
    }
}

/// Server-local correlation for a single approved text submit. Dropping the
/// last strong reference disarms it. No transcript text is retained here.
pub struct ChatObservation {
    request: Request,
    visit: AppJobVisit,
    slot: Weak<Slot>,
    settled: OnceLock<(u64, capture::Candidate)>,
}

/// Metadata for the native owner's separate, current read approval.
/// A consumer must check the installation and send binding again at issuance.
#[non_exhaustive]
pub struct ChatEvidence {
    pub session: SessionId,
    pub send_binding: [u8; 32],
    pub message_key: String,
    /// Durable history identity, never the live driver ID.
    pub turn: TurnId,
    pub after: Cursor,
    pub before: Cursor,
}

impl AppJobVisit {
    /// Arm before the once-only submit on this same live connection. Only a
    /// loaded, idle session at the approved revision can be observed.
    ///
    /// # Errors
    /// Reject expired visits, invalid text commitments and occupied slots.
    pub fn observe_chat(
        &self,
        session: SessionId,
        after: Cursor,
        send_binding: [u8; 32],
        message_key: String,
        approved_text: &str,
    ) -> Result<Arc<ChatObservation>, HostError> {
        if !self.current() || after.live != 0 || send_binding == [0; 32]
            || message_key.trim().is_empty() || message_key.len() > 128
            || approved_text.len() > 16_384 || approved_text.trim().is_empty()
        {
            return Err(HostError::Revoked);
        }
        let host = self.host.upgrade().ok_or(HostError::Revoked)?;
        let slot = host.loaded_slot(&session).ok_or(HostError::Revoked)?;
        let mut state = slot.lock()?;
        if state.ephemeral || state.record.state.is_terminal() || state.parked
            || state.record.generation != after.generation || state.durable_head != after.durable
            || state.arbiter.is_running() || state.arbiter.depth() != 0 || state.background_ready
            || state.chat.pending.upgrade().is_some() || state.chat.queued.upgrade().is_some()
        {
            return Err(HostError::Revoked);
        }
        let watch = Arc::new(ChatObservation {
            request: Request {
                session, after, binding: send_binding, key: message_key,
                prompt: blake3::hash(approved_text.as_bytes()),
            },
            visit: self.clone(),
            slot: Arc::downgrade(&slot),
            settled: OnceLock::new(),
        });
        state.chat.pending = Arc::downgrade(&watch);
        Ok(watch)
    }
}

impl ChatObservation {
    /// Resolve off the event path. Re-read canonical history on every use.
    /// Returns nothing on interruption, replacement, ambiguity or revocation.
    #[must_use]
    pub fn confirmed(&self, visit: &AppJobVisit) -> Option<ChatEvidence> {
        let (end, candidate) = self.settled.get()?;
        if !self.visit.same_connection(visit) || !visit.current() || !self.visit.current() {
            return None;
        }
        let host = self.visit.host.upgrade()?;
        let session = &self.request.session;
        let current = || {
            let slot = host.loaded_slot(session)?;
            let state = slot.lock().ok()?;
            (self.slot.ptr_eq(&Arc::downgrade(&slot)) && !state.record.state.is_terminal()
                && state.record.generation == self.request.after.generation).then_some(())
        };
        current()?;
        let result = durable::resolve(host.transcripts.as_ref(), &self.request, *end, candidate)?;
        current()?;
        (visit.current() && self.visit.current()).then_some(result)
    }
}

#[derive(Default)]
pub(super) struct Correlation {
    pending: Weak<ChatObservation>,
    pub(super) queued: Weak<ChatObservation>,
    active: Option<(Weak<ChatObservation>, Arc<capture::Round>)>,
}

impl Correlation {
    // Called before queue admission. Only the reserve callback (which is
    // skipped on duplicate ACKs) may move this one-shot handle into queued.
    pub(super) fn take_request(
        &mut self, connection: &HostConnection, input: &TurnInput, expected: Cursor,
        head: Cursor, eligible: bool,
    ) -> Weak<ChatObservation> {
        let pending = std::mem::take(&mut self.pending);
        if eligible && expected == head && pending.upgrade().is_some_and(|watch| {
            watch.visit.connection.ptr_eq(&Arc::downgrade(&connection.app_visit))
                && watch.visit.identity.connection == input.origin
                && watch.request.after == head && watch.request.matches(input)
        }) {
            return pending;
        }
        Weak::new()
    }

    pub(super) fn begin(&mut self, input: &TurnInput, durable: u64) {
        let queued = std::mem::take(&mut self.queued);
        self.active = queued.upgrade().and_then(|watch| {
            (watch.visit.identity.connection == input.origin
                && watch.request.after.durable == durable && watch.request.matches(input))
                .then(|| (queued, Arc::default()))
        });
    }

    pub(super) fn wrap(&self, sink: Arc<dyn EventSink>) -> Arc<dyn EventSink> {
        if let Some((watch, round)) = &self.active && watch.strong_count() > 0 {
            return round.wrap(sink);
        }
        sink
    }

    pub(super) fn finish(&mut self, outcome: &TurnOutcome, generation: u32,
        head: Option<u64>, terminal: Option<&TurnId>,
    ) {
        let Some((weak, round)) = self.active.take() else { return; };
        let Some(watch) = weak.upgrade() else { return; };
        if watch.request.after.generation != generation { return; }
        match outcome {
            TurnOutcome::AwaitingApproval => {
                if let Some(next) = round.resume() {
                    self.active = Some((weak, Arc::new(next)));
                }
            }
            TurnOutcome::Completed => {
                if let (Some(end), Some(id)) = (head, terminal)
                    && let Some(answer) = round.completed(id)
                {
                    let _ = watch.settled.set((end, answer));
                }
            }
            _ => {}
        }
    }
}
