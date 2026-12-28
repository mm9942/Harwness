//! Opt-in, bounded metadata-only training capture at the live event boundary.
//! No content, args, results, hidden reasoning, attachment references or raw
//! provider blocks are copied. The owner must seal consent/review separately.
use harw_protocol::{
    TurnEvent,
    items::{ToolPlacement, TurnItem},
};
use harw_types::{SessionId, ToolCallId, TurnId};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::sync::mpsc;

const MAX_QUEUE: usize = 4096;
const MAX_TOOLS: usize = 512;
const ACTIVE: u8 = 0;
const REVOKED: u8 = 1;
const INCOMPLETE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolClass {
    Read,
    Search,
    Edit,
    Test,
    Plan,
    Delegate,
    Other,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Host,
    Sandbox,
    Gateway,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    Completed,
    Failed,
    Aborted,
}

/// Private owner-side metadata. Never serialize the raw IDs into a training
/// example. A durable owner reconciles turn/call IDs to authenticated receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    Started {
        turn: TurnId,
    },
    UserMessage {
        turn: TurnId,
    },
    AssistantMessage {
        turn: TurnId,
    },
    Requested {
        turn: TurnId,
        call: ToolCallId,
        class: ToolClass,
    },
    Completed {
        turn: TurnId,
        call: ToolCallId,
        success: bool,
        placement: Placement,
    },
    Terminal {
        turn: TurnId,
        state: Terminal,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureState {
    Active,
    Revoked,
    Incomplete,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountError {
    Invalid,
    WrongSession,
    TurnActive,
}

/// Owner-resolved consent handle. Creating one in Rust is NOT a user approval:
/// the authenticated owner must first verify subject, tenant, workspace,
/// purpose, source rights, consent generation, expiry and exact registry.
/// No wire/Serde constructor, no default and no automatic inheritance.
#[derive(Clone, Debug)]
pub struct TrainingEventTap {
    session: SessionId,
    generation: u64,
    registry: [u8; 32],
    recipient: [u8; 32],
    classes: Arc<BTreeMap<String, ToolClass>>,
    state: Arc<AtomicU8>,
    tx: mpsc::Sender<Shape>,
}
/// Receiver and lifetime control remain with the authenticated owner. A queue
/// gap invalidates the entire capture, even if a terminal event is present.
#[derive(Debug)]
pub struct TrainingCapture {
    pub session: SessionId,
    pub generation: u64,
    pub registry: [u8; 32],
    pub recipient: [u8; 32],
    state: Arc<AtomicU8>,
    rx: mpsc::Receiver<Shape>,
}
impl TrainingCapture {
    pub fn state(&self) -> CaptureState {
        match self.state.load(Ordering::Acquire) {
            ACTIVE => CaptureState::Active,
            REVOKED => CaptureState::Revoked,
            _ => CaptureState::Incomplete,
        }
    }
    pub fn revoke(&self) {
        self.state.store(REVOKED, Ordering::Release);
    }
    /// Owner must verify state and fresh consent both before consumption and
    /// publication under its authority fence. This method refuses after revoke.
    pub fn try_recv(&mut self) -> Option<Shape> {
        if self.state() != CaptureState::Active {
            return None;
        }
        let item = self.rx.try_recv().ok()?;
        (self.state() == CaptureState::Active).then_some(item)
    }
}
impl Drop for TrainingCapture {
    fn drop(&mut self) {
        self.revoke();
    }
}
impl TrainingEventTap {
    pub fn new_owner_mount(
        session: SessionId,
        generation: u64,
        registry: [u8; 32],
        recipient: [u8; 32],
        classes: BTreeMap<String, ToolClass>,
        capacity: usize,
    ) -> Result<(Self, TrainingCapture), MountError> {
        if session.as_str().trim().is_empty()
            || generation == 0
            || registry == [0; 32]
            || recipient == [0; 32]
            || classes.len() > MAX_TOOLS
            || classes.keys().any(|k| k.is_empty() || k.len() > 128)
            || !(1..=MAX_QUEUE).contains(&capacity)
        {
            return Err(MountError::Invalid);
        }
        let (tx, rx) = mpsc::channel(capacity);
        let state = Arc::new(AtomicU8::new(ACTIVE));
        Ok((
            Self {
                session: session.clone(),
                generation,
                registry,
                recipient,
                classes: Arc::new(classes),
                state: state.clone(),
                tx,
            },
            TrainingCapture {
                session,
                generation,
                registry,
                recipient,
                state,
                rx,
            },
        ))
    }
    pub fn matches_session(&self, session: &SessionId) -> bool {
        self.session == *session && self.state.load(Ordering::Acquire) == ACTIVE
    }
    pub fn revoke(&self) {
        self.state.store(REVOKED, Ordering::Release);
    }
    pub fn binding(&self) -> (u64, [u8; 32], [u8; 32]) {
        (self.generation, self.registry, self.recipient)
    }
    fn invalidate(&self) {
        let _ =
            self.state
                .compare_exchange(ACTIVE, INCOMPLETE, Ordering::AcqRel, Ordering::Acquire);
    }
    fn send_shape(&self, value: Shape) {
        if self.state.load(Ordering::Acquire) == ACTIVE && self.tx.try_send(value).is_err() {
            self.invalidate();
        }
    }
    pub(crate) fn record_start(&self, turn: &TurnId) {
        self.send_shape(Shape::Started { turn: turn.clone() });
    }
    pub(crate) fn record_user(&self, turn: &TurnId) {
        self.send_shape(Shape::UserMessage { turn: turn.clone() });
    }
    /// Synchronous cheap projection; try_send is never a wait. Unknown tool or
    /// channel full/closed invalidates capture instead of silently losing rows.
    pub fn observe(&self, event: &TurnEvent) {
        if self.state.load(Ordering::Acquire) != ACTIVE {
            return;
        }
        let value = match event {
            // The session FSM is the only authoritative start boundary.
            TurnEvent::TurnStarted { .. } => return,
            TurnEvent::ItemAdded { turn_id, item } => match item {
                // User messages are recorded only after canonical persistence.
                TurnItem::UserMessage(_) => return,
                TurnItem::AssistantMessage(_) => Shape::AssistantMessage {
                    turn: turn_id.clone(),
                },
                _ => return,
            },
            TurnEvent::ToolCallRequested {
                turn_id,
                call_id,
                tool_name,
                ..
            } => {
                let Some(class) = self.classes.get(tool_name).copied() else {
                    self.invalidate();
                    return;
                };
                Shape::Requested {
                    turn: turn_id.clone(),
                    call: call_id.clone(),
                    class,
                }
            }
            TurnEvent::ToolCallCompleted {
                turn_id,
                call_id,
                result,
                placement,
                ..
            } => Shape::Completed {
                turn: turn_id.clone(),
                call: call_id.clone(),
                success: result.is_success(),
                placement: match placement {
                    Some(ToolPlacement::Host) => Placement::Host,
                    Some(ToolPlacement::Sandbox) => Placement::Sandbox,
                    Some(ToolPlacement::Gateway { .. }) => Placement::Gateway,
                    _ => Placement::Unknown,
                },
            },
            TurnEvent::TurnCompleted { turn_id, .. } => Shape::Terminal {
                turn: turn_id.clone(),
                state: Terminal::Completed,
            },
            TurnEvent::TurnFailed { turn_id, .. } => Shape::Terminal {
                turn: turn_id.clone(),
                state: Terminal::Failed,
            },
            TurnEvent::TurnAborted { turn_id } => Shape::Terminal {
                turn: turn_id.clone(),
                state: Terminal::Aborted,
            },
            // Usage, streaming deltas and reasoning are intentionally excluded.
            _ => return,
        };
        self.send_shape(value);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn tap(cap: usize) -> (TrainingEventTap, TrainingCapture) {
        TrainingEventTap::new_owner_mount(
            SessionId::from_str("fixture-session"),
            1,
            [2; 32],
            [3; 32],
            BTreeMap::from([("fs.read".into(), ToolClass::Read)]),
            cap,
        )
        .unwrap()
    }
    fn request(name: &str) -> TurnEvent {
        TurnEvent::ToolCallRequested {
            turn_id: TurnId::from_str("turn"),
            call_id: ToolCallId::from_str("call"),
            tool_name: name.into(),
            arguments: serde_json::json!({"private":"not copied"}),
        }
    }
    #[test]
    fn projection_is_closed_and_revocable() {
        let (tap, mut capture) = tap(4);
        assert!(tap.matches_session(&SessionId::from_str("fixture-session")));
        assert!(!tap.matches_session(&SessionId::from_str("other")));
        tap.record_start(&TurnId::from_str("turn"));
        tap.observe(&request("fs.read"));
        tap.observe(&TurnEvent::ReasoningDelta {
            turn_id: TurnId::from_str("turn"),
            text: "not copied".into(),
        });
        assert!(matches!(capture.try_recv(), Some(Shape::Started { .. })));
        assert!(matches!(
            capture.try_recv(),
            Some(Shape::Requested {
                class: ToolClass::Read,
                ..
            })
        ));
        assert!(capture.try_recv().is_none());
        capture.revoke();
        tap.record_start(&TurnId::from_str("turn"));
        assert_eq!(capture.state(), CaptureState::Revoked);
        assert!(capture.try_recv().is_none());
    }
    #[test]
    fn overflow_and_unknown_are_not_silent() {
        let (tap1, mut cap) = tap(1);
        tap1.record_start(&TurnId::from_str("turn"));
        tap1.observe(&request("fs.read"));
        assert_eq!(cap.state(), CaptureState::Incomplete);
        assert!(cap.try_recv().is_none());
        let (tap2, mut cap2) = tap(4);
        tap2.observe(&request("unknown"));
        assert_eq!(cap2.state(), CaptureState::Incomplete);
        assert!(cap2.try_recv().is_none());
    }
}
