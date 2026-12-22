//! Steers or stops one chat on behalf of a personal assistant.
//!
//! The caller has checked the right of the device and its review. This module
//! checks what only the host knows, and it acts at most once for each request:
//! a durable receipt is written before the effect, and a stored receipt is
//! answered before every other check. An effect whose end is unknown, for
//! example after a restart, stays unknown and is never repeated.
//!
//! A control has no authority of its own. An instruction runs with the rights
//! of the person who created the chat, as if they had typed it, and carries
//! [`STEER_MARKER`] so that everyone sees who sent it. No control answers,
//! expires or drops an approval, opens a tool or changes a setting.
//!
//! # Locking
//! Callers may hold the locks of a delivery (the human decision, the owner
//! epoch and its file). So nothing here may take them. The order is the gate of
//! this module, one slot, then the connection tables. [`settle_stops`] runs
//! under the slot lock and never takes the gate.

use std::sync::{Arc, Mutex, MutexGuard, Weak};

use harw_protocol::session_wire::SubmitResult;
use harw_protocol::uia::AssistantInstanceRef;
use harw_protocol::{Cursor, HostedState};
use harw_types::{ApprovalActor, SessionId};
use jiff::{SignedDuration, Timestamp};

use super::{HostInner, SessionHost, SlotState, pump};
use crate::driver::{TurnInput, TurnOutcome};
use crate::error::HostError;
use crate::identity::ConnectionId;
use crate::membership::VerifiedUserMembership;

mod receipts;

use receipts::{Key, Phase, Receipts, Stored};

/// Starts the text of every instruction that an assistant sent. Clients show
/// the rest of the text with a label in the language of the user.
pub const STEER_MARKER: &str = "[harw-assistant] ";

/// Most stops that wait for the end of one turn.
const MAX_WAITING_STOPS: usize = 16;

const BUSY_CHAT: &str = "the chat cannot take this control now";
const DENIED_CHAT: &str = "this chat takes no control from an assistant";

/// The revision that a list of chats shows for a chat, and that a control
/// expects. Never zero.
#[must_use]
pub fn session_revision(updated_at: Timestamp) -> u64 {
    u64::try_from(updated_at.as_millisecond())
        .unwrap_or_default()
        .max(1)
}

/// What to do with one chat.
#[derive(Clone, Copy)]
pub enum ControlChange<'a> {
    /// Queue one more instruction.
    Steer { text: &'a str },
    /// End the running turn. Queued messages stay.
    Stop,
}

/// One control of one chat, asked for by a device.
#[derive(Clone, Copy)]
pub struct ControlRequest<'a> {
    pub instance: &'a AssistantInstanceRef,
    /// The device that asked. It must be connected.
    pub member: &'a VerifiedUserMembership,
    /// Chosen by the client. The same ID never acts twice.
    pub request_id: &'a str,
    pub session: &'a SessionId,
    /// See [`session_revision`].
    pub expected: u64,
    pub change: ControlChange<'a>,
    /// Nothing starts from this time on.
    pub valid_until: Timestamp,
}

/// How far a control came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlState {
    /// The turn was asked to stop and still runs.
    Requested,
    /// The instruction was queued.
    Accepted,
    /// The turn stopped.
    Ended,
    /// No turn ran any more, or it ended by itself.
    AlreadyEnded,
    /// It may have had an effect. It is never repeated.
    OutcomeUnknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlReceipt {
    pub session: SessionId,
    pub state: ControlState,
    pub recorded_at: Timestamp,
    /// Read from an earlier request with the same ID.
    pub replay: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlOutcome {
    Receipt(ControlReceipt),
    /// Nothing was changed. `None`: there is no such chat for this device, or
    /// the request ID belongs to another request.
    Conflict {
        current: Option<u64>,
    },
}

/// The same answer for a missing, a foreign and a hidden chat.
const NO_SUCH_CHAT: ControlOutcome = ControlOutcome::Conflict { current: None };

/// Serialises the lookup of a receipt, its creation and the effect.
#[derive(Default)]
pub(super) struct Gate(Mutex<()>);

impl Gate {
    fn enter(&self) -> Result<MutexGuard<'_, ()>, HostError> {
        self.0
            .lock()
            .map_err(|_| HostError::Storage("chat control poisoned".into()))
    }
}

/// A stop whose receipt waits for the end of the running turn.
pub(super) struct PendingStop(Stored);

/// Controls the chats of one host. It does not keep the host alive.
#[derive(Clone)]
pub struct SessionController(Weak<HostInner>);

impl SessionHost {
    /// The way for an assistant to steer and stop chats of this host.
    #[must_use]
    pub fn session_controller(&self) -> SessionController {
        SessionController(Arc::downgrade(&self.inner))
    }
}

impl SessionController {
    /// The stored answer to this exact request, if there is one. Never acts.
    ///
    /// # Errors
    /// [`HostError::Revoked`] if the host is gone, [`HostError::Storage`] if
    /// the receipt cannot be read. The latter never means "no receipt".
    pub fn receipt(
        &self,
        request: &ControlRequest<'_>,
    ) -> Result<Option<ControlOutcome>, HostError> {
        let host = self.0.upgrade().ok_or(HostError::Revoked)?;
        let _gate = host.session_control.enter()?;
        stored(&host, request, Key::of(request)?)
    }

    /// Steers or stops the chat once. A repeated request only gets the current
    /// state of the first one.
    ///
    /// # Errors
    /// Nothing was changed on any of these:
    /// - [`HostError::Revoked`]: too late, or the device is not connected.
    /// - [`HostError::Denied`]: the chat ended, or the authority of the person
    ///   who created it is missing or no longer valid.
    /// - [`HostError::Busy`]: the chat, its queue or the host cannot take the
    ///   control now.
    /// - [`HostError::Driver`]: called outside of the runtime of the host.
    ///
    /// After [`HostError::Storage`] the same request may answer that its
    /// outcome is unknown. It still does not act again.
    pub fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError> {
        let host = self.0.upgrade().ok_or(HostError::Revoked)?;
        let _gate = host.session_control.enter()?;
        let key = Key::of(request)?;
        if let Some(known) = stored(&host, request, key)? {
            return Ok(known);
        }
        if Timestamp::now() >= request.valid_until {
            return Err(HostError::Revoked);
        }
        if host.is_draining() {
            return Err(HostError::Busy("gateway is draining".into()));
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(HostError::Driver("no runtime for a chat control".into()));
        }
        let origin = connection_of(&host, request.member)?;
        if !host.is_ordinary_session(request.session) {
            return Ok(NO_SUCH_CHAT);
        }
        let slot = match host.slot(request.session) {
            Ok(slot) => slot,
            Err(HostError::NotFound | HostError::Protocol(_)) => return Ok(NO_SUCH_CHAT),
            // Its message could name the chat.
            Err(_) => return Err(HostError::Storage("a chat could not be read".into())),
        };
        let mut state = slot.lock()?;
        if state.ephemeral
            || state.record.tenant.as_ref() != Some(&request.member.tenant)
            || state.record.owner_agent.is_some()
        {
            return Ok(NO_SUCH_CHAT);
        }
        let denied = || HostError::Denied(DENIED_CHAT.into());
        // A record without a known creator would run without any ceiling.
        let actor = state
            .record
            .creator_execution
            .as_ref()
            .map(|creator| creator.approval_actor.clone())
            .ok_or_else(denied)?;
        if host.execution_admission(&state.record)?.is_none() {
            return Err(denied());
        }
        let current = session_revision(state.record.updated_at);
        if current != request.expected {
            return Ok(ControlOutcome::Conflict {
                current: Some(current),
            });
        }
        if matches!(
            state.record.state,
            HostedState::Closed | HostedState::Interrupted
        ) {
            return Err(denied());
        }
        match request.change {
            ControlChange::Steer { text } => {
                let outcome = steer(&host, &mut state, request, key, text, origin, actor)?;
                let run = !state.arbiter.is_running() && !state.parked;
                drop(state);
                if run {
                    pump(Arc::clone(&host), slot);
                }
                Ok(outcome)
            }
            ControlChange::Stop => stop(&host, &mut state, request, key),
        }
    }
}

/// The caller holds the gate. The receipt is read under the lock of its chat,
/// because the end of a turn writes the receipt and removes the mark together.
fn stored(
    host: &HostInner,
    request: &ControlRequest<'_>,
    key: Key,
) -> Result<Option<ControlOutcome>, HostError> {
    let slot = host.loaded_slot(request.session);
    let state = slot.as_ref().map(|slot| slot.lock()).transpose()?;
    let Some(stored) = Receipts::new(&host.config.state_dir).read(key)? else {
        return Ok(None);
    };
    if !stored.repeats(request, key) {
        return Ok(Some(ControlOutcome::Conflict { current: None }));
    }
    let waiting = state
        .as_ref()
        .is_some_and(|state| state.control_stops.iter().any(|stop| stop.0.is(key)));
    Ok(Some(answer(&stored, waiting, host.epoch, true)))
}

fn answer(stored: &Stored, waiting: bool, host_epoch: u64, replay: bool) -> ControlOutcome {
    ControlOutcome::Receipt(ControlReceipt {
        session: stored.session().clone(),
        state: stored.state(waiting, host_epoch),
        recorded_at: stored.recorded_at(),
        replay,
    })
}

/// The newest live connection of the device. An instruction waits in the queue
/// under its name and is dropped with it.
fn connection_of(
    host: &HostInner,
    member: &VerifiedUserMembership,
) -> Result<ConnectionId, HostError> {
    host.connections
        .lock()
        .map_err(|_| HostError::Storage("connection table poisoned".into()))?
        .iter()
        .filter(|(_, entry)| {
            entry.identity.agent.is_none()
                && member.matches(&entry.identity)
                && !host.is_revoked(&entry.identity)
        })
        .max_by_key(|(_, entry)| entry.since)
        .map(|(connection, _)| *connection)
        .ok_or(HostError::Revoked)
}

/// Queue the instruction. The caller starts the pump without the slot lock.
fn steer(
    host: &HostInner,
    state: &mut SlotState,
    request: &ControlRequest<'_>,
    key: Key,
    text: &str,
    origin: ConnectionId,
    actor: ApprovalActor,
) -> Result<ControlOutcome, HostError> {
    let id = request.session;
    let idle = !state.arbiter.is_running() && !state.parked;
    let leased_now = idle && state.lease.is_none();
    if idle {
        host.ensure_lease(id, state)?;
    }
    // The revision was compared above, so the instruction follows this head.
    let head = Cursor {
        generation: state.record.generation,
        durable: state
            .background_base
            .filter(|_| state.arbiter.is_background())
            .unwrap_or_else(|| state.settled_head()),
        live: 0,
    };
    let input = TurnInput {
        session_id: id.clone(),
        text: format!("{STEER_MARKER}{text}"),
        images: Vec::new(),
        files: Vec::new(),
        file_context: String::new(),
        client_msg_id: message_id(request),
        submitted_by: "assistant".into(),
        title_seed_human: false,
        actor,
        origin,
        rewind_before: None,
        rewrite_replacement_id: None,
    };
    let receipts = Receipts::new(&host.config.state_dir);
    let mut receipt = Stored::new(request, key, host.epoch, Phase::Started);
    let mut reserved = false;
    let queued = state
        .arbiter
        .submit_reserved(input, head, false, head, |_, _| {
            // Durable directly before the message enters the queue.
            receipts.create(&receipt)?;
            reserved = true;
            Ok(())
        });
    let accepted = matches!(queued, Ok(SubmitResult::Accepted { .. }));
    if !accepted || !reserved {
        if leased_now {
            host.release_lease(id, state, false);
        }
        queued?;
        if accepted {
            // The queue still knows the message, but its receipt is gone.
            return Ok(ControlOutcome::Receipt(ControlReceipt {
                session: id.clone(),
                state: ControlState::OutcomeUnknown,
                recorded_at: Timestamp::now(),
                replay: true,
            }));
        }
        return Err(HostError::Busy(BUSY_CHAT.into()));
    }
    let depth = state.arbiter.depth();
    // A chat that waits for an approval keeps saying so.
    if depth > 0 && !state.parked {
        state.set_state(HostedState::Queued { depth });
    }
    save_with_new_revision(host, state, request.expected);
    if receipts.settle(&mut receipt, Phase::Accepted).is_err() {
        tracing::warn!("session host: receipt of an accepted instruction not completed");
        receipt.forget();
    }
    Ok(answer(&receipt, false, host.epoch, false))
}

/// Names the message in the queue. Stable for a repeated request.
fn message_id(request: &ControlRequest<'_>) -> String {
    let mut hash = blake3::Hasher::new_derive_key("harw session control message v1");
    for part in [
        request.instance.key.instance_id.as_str(),
        request.member.device.as_str(),
        request.request_id,
    ] {
        hash.update(&(part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("uia-steer-{}", hash.finalize().to_hex())
}

/// After an instruction the old revision is out of date, even within the same
/// millisecond.
fn save_with_new_revision(host: &HostInner, state: &mut SlotState, old: u64) {
    host.save(state);
    if session_revision(state.record.updated_at) != old {
        return;
    }
    let Ok(next) = state
        .record
        .updated_at
        .checked_add(SignedDuration::from_millis(1))
    else {
        return;
    };
    state.record.updated_at = next;
    if host.records.save(&state.record).is_err() {
        tracing::warn!("session host: revision of a steered chat not saved");
    }
}

/// Ask the running turn to stop. Its end completes the receipt.
fn stop(
    host: &HostInner,
    state: &mut SlotState,
    request: &ControlRequest<'_>,
    key: Key,
) -> Result<ControlOutcome, HostError> {
    let receipts = Receipts::new(&host.config.state_dir);
    let running = state.arbiter.is_running();
    // A parked turn waits for a person. Stopping it would drop the approval.
    if state.parked
        || state.arbiter.is_maintaining()
        || (!running && state.arbiter.depth() > 0)
        || (running && state.cancel.is_none())
        || state.control_stops.len() >= MAX_WAITING_STOPS
    {
        return Err(HostError::Busy(BUSY_CHAT.into()));
    }
    if !running || state.ring.is_finished() {
        let receipt = Stored::new(request, key, host.epoch, Phase::AlreadyEnded);
        receipts.create(&receipt)?;
        return Ok(answer(&receipt, false, host.epoch, false));
    }
    let mut receipt = Stored::new(request, key, host.epoch, Phase::Started);
    receipts.create(&receipt)?;
    state.control_stops.push(PendingStop(receipt.clone()));
    if state
        .cancel
        .as_ref()
        .is_some_and(|cancel| cancel.send(true).is_ok())
    {
        return Ok(answer(&receipt, true, host.epoch, false));
    }
    // Nobody listens any more: the turn is over and only not settled yet.
    state.control_stops.retain(|stop| !stop.0.is(key));
    if receipts.settle(&mut receipt, Phase::AlreadyEnded).is_err() {
        tracing::warn!("session host: receipt of a stop not completed");
        receipt.forget();
    }
    Ok(answer(&receipt, false, host.epoch, false))
}

/// Complete the receipts of all stops that waited for this end of a turn. Runs
/// under the slot lock. A failed write leaves the outcome unknown.
pub(super) fn settle_stops(host: &HostInner, state: &mut SlotState, outcome: &TurnOutcome) {
    if state.control_stops.is_empty() {
        return;
    }
    let phase = match outcome {
        TurnOutcome::Interrupted => Phase::Ended,
        TurnOutcome::Completed | TurnOutcome::Failed(_) | TurnOutcome::FailedWith { .. } => {
            Phase::AlreadyEnded
        }
        // The turn is not over, and nothing will stop it later.
        TurnOutcome::AwaitingApproval => Phase::Unknown,
    };
    let receipts = Receipts::new(&host.config.state_dir);
    for PendingStop(mut receipt) in state.control_stops.drain(..) {
        if receipts.settle(&mut receipt, phase).is_err() {
            tracing::warn!("session host: receipt of a stop not completed");
        }
    }
}

#[cfg(test)]
mod tests;
