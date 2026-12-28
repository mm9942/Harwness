//! Opt-in, bounded metadata-only training capture at the live event boundary.
//! No content, args, results, hidden reasoning, attachment references or raw
//! provider blocks are copied. The owner must seal consent/review separately.
use harw_protocol::{
    TurnEvent,
    items::{ToolPlacement, TurnItem},
};
use harw_types::{ItemId, SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
mod source;
pub mod trajectory;
pub use source::DurableCaptureSource;
use source::{ArchiveCursor, UserAnchor};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const MAX_QUEUE: usize = 4096;
const MAX_TOOLS: usize = 512;
const MAX_CONSENTS: usize = 128;
const MAX_CLOSED_TURNS: usize = 256;
const MAX_CONSENT_TTL: Duration = Duration::from_secs(3600);
const ACTIVE: u8 = 0;
const REVOKED: u8 = 1;
const INCOMPLETE: u8 = 2;

pub use harw_protocol::training::{Placement, Shape, Terminal, ToolClass};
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

/// Exact local review subject. No deserializer or implicit account-wide
/// consent. The authenticated owner must obtain a review receipt for this
/// complete binding from the independent authorization/source-rights owner.
#[derive(Clone, PartialEq, Eq)]
pub struct ConsentBinding {
    pub tenant: TenantId,
    pub workspace: WorkspaceId,
    pub subject: [u8; 32],
    pub session: SessionId,
    pub dataset: [u8; 32],
    pub generation: u64,
    pub source_revision: u64,
    pub registry: [u8; 32],
    pub recipient: [u8; 32],
    pub review_receipt: [u8; 32],
}

impl ConsentBinding {
    fn valid(&self) -> bool {
        [
            self.tenant.as_str(),
            self.workspace.as_str(),
            self.session.as_str(),
        ]
        .iter()
        .all(|id| !id.trim().is_empty() && id.len() <= 255)
            && self.generation > 0
            && self.source_revision > 0
            && ![
                self.subject,
                self.dataset,
                self.registry,
                self.recipient,
                self.review_receipt,
            ]
            .contains(&[0; 32])
    }
}

struct ConsentEntry {
    binding: ConsentBinding,
    classes: BTreeMap<String, ToolClass>,
    deadline: Instant,
    revoked: bool,
    state: Option<Arc<AtomicU8>>,
}

impl ConsentEntry {
    fn revoke(&mut self) {
        self.revoked = true;
        if let Some(state) = &self.state {
            state.store(REVOKED, Ordering::Release);
        }
    }
}

/// In-memory owner consent fence. Default-off, one mount per generation,
/// bounded lifetime, no implicit renewal, and no reconstruction on restart.
/// An authenticated owner must independently establish the full review proof;
/// this type neither authenticates a principal nor persists approvals.
#[derive(Default)]
pub struct ConsentLedger {
    entries: HashMap<SessionId, ConsentEntry>,
}

impl ConsentLedger {
    /// Register only after independently authenticating the user, source rights,
    /// purpose and receipt. The verifier belongs to the trusted owner boundary;
    /// never derive it from a caller's boolean, model output or request payload.
    pub fn register(
        &mut self,
        binding: ConsentBinding,
        classes: BTreeMap<String, ToolClass>,
        ttl: Duration,
        verify_review: impl FnOnce(&ConsentBinding, &BTreeMap<String, ToolClass>, Duration) -> bool,
    ) -> Result<(), MountError> {
        if !binding.valid()
            || ttl.is_zero()
            || ttl > MAX_CONSENT_TTL
            || classes.len() > MAX_TOOLS
            || classes
                .keys()
                .any(|name| name.is_empty() || name.len() > 128)
        {
            return Err(MountError::Invalid);
        }
        let deadline = Instant::now().checked_add(ttl).ok_or(MountError::Invalid)?;
        if let Some(old) = self.entries.get(&binding.session) {
            if binding.generation <= old.binding.generation
                || binding.review_receipt == old.binding.review_receipt
            {
                return Err(MountError::Invalid);
            }
        } else if self.entries.len() >= MAX_CONSENTS {
            return Err(MountError::Invalid);
        }
        if !verify_review(&binding, &classes, ttl) || Instant::now() >= deadline {
            return Err(MountError::Invalid);
        }
        if let Some(old) = self.entries.get_mut(&binding.session) {
            old.revoke();
        }
        self.entries.insert(
            binding.session.clone(),
            ConsentEntry {
                binding,
                classes,
                deadline,
                revoked: false,
                state: None,
            },
        );
        Ok(())
    }

    /// Use the frozen class map from the exact reviewed registry, never a
    /// model- or mount-caller-selected replacement. One mount per generation.
    pub fn mount(
        &mut self,
        binding: &ConsentBinding,
        capacity: usize,
    ) -> Result<(TrainingEventTap, TrainingCapture), MountError> {
        let entry = self
            .entries
            .get_mut(&binding.session)
            .ok_or(MountError::Invalid)?;
        if entry.revoked
            || entry.state.is_some()
            || &entry.binding != binding
            || Instant::now() >= entry.deadline
        {
            return Err(MountError::Invalid);
        }
        let (tap, capture) = TrainingEventTap::new_until(
            binding.session.clone(),
            binding.generation,
            binding.registry,
            binding.recipient,
            entry.classes.clone(),
            capacity,
            entry.deadline,
        )?;
        entry.state = Some(tap.state.clone());
        Ok((tap, capture))
    }

    /// Owner-side fence for consumption/publication. Supply the independently
    /// resolved *current* binding and still verify durable source/effect
    /// receipts. Queue completeness and consent do not prove execution.
    pub fn current(&self, binding: &ConsentBinding, capture: &TrainingCapture) -> bool {
        self.entries.get(&binding.session).is_some_and(|entry| {
            !entry.revoked
                && entry.binding == *binding
                && Instant::now() < entry.deadline
                && entry
                    .state
                    .as_ref()
                    .is_some_and(|state| Arc::ptr_eq(state, &capture.state))
                && capture.state() == CaptureState::Active
        })
    }

    /// Consume one complete, ordered turn directly from the live receiver.
    /// A caller-provided vector is deliberately not accepted. The owner still
    /// needs independently verified durable evidence before staging or export.
    pub fn next_closed_turn(
        &self,
        binding: &ConsentBinding,
        capture: &mut TrainingCapture,
    ) -> Result<Option<ClosedCapture>, MountError> {
        if !self.current(binding, capture) {
            return Err(MountError::Invalid);
        }
        if capture.legacy_used {
            capture.invalidate();
            return Err(MountError::Invalid);
        }
        capture.closed_mode = true;
        while let Some(row) = capture.receive_row() {
            if capture.pending.rows.len() >= MAX_QUEUE || !capture.pending.push(row) {
                capture.invalidate();
                return Err(MountError::Invalid);
            }
            if capture.pending.terminal() {
                let pending = std::mem::take(&mut capture.pending);
                let Some(turn) = pending.turn else {
                    capture.invalidate();
                    return Err(MountError::Invalid);
                };
                if capture.closed_turns.len() >= MAX_CLOSED_TURNS
                    || !capture.closed_turns.insert(turn.clone())
                {
                    capture.invalidate();
                    return Err(MountError::Invalid);
                }
                if !self.current(binding, capture) {
                    return Err(MountError::Invalid);
                }
                return Ok(Some(ClosedCapture {
                    binding: binding.clone(),
                    turn,
                    rows: pending.rows,
                    user_source: pending.user_source,
                    assistant_ids: pending.assistant_ids,
                    source_end: pending.source_end,
                    tool_names: pending.tool_names,
                    state: capture.state.clone(),
                }));
            }
        }
        if !self.current(binding, capture) {
            return Err(MountError::Invalid);
        }
        Ok(None)
    }

    /// Recheck the exact mounted generation, not merely an equal session ID.
    /// This is live metadata provenance, never an execution or export receipt.
    pub fn closed_shapes<'a>(
        &self,
        binding: &ConsentBinding,
        closed: &'a ClosedCapture,
    ) -> Option<&'a [Shape]> {
        self.entries
            .get(&binding.session)
            .filter(|entry| {
                !entry.revoked
                    && entry.binding == *binding
                    && closed.binding == *binding
                    && Instant::now() < entry.deadline
                    && entry
                        .state
                        .as_ref()
                        .is_some_and(|state| Arc::ptr_eq(state, &closed.state))
                    && effective_state(&closed.state, entry.deadline) == ACTIVE
            })
            .map(|_| closed.rows.as_slice())
    }

    pub fn revoke(&mut self, session: &SessionId) {
        if let Some(entry) = self.entries.get_mut(session) {
            entry.revoke();
        }
    }
}

impl Drop for ConsentLedger {
    fn drop(&mut self) {
        for entry in self.entries.values_mut() {
            entry.revoke();
        }
    }
}

fn effective_state(state: &AtomicU8, deadline: Instant) -> u8 {
    if Instant::now() >= deadline {
        let _ = state.compare_exchange(ACTIVE, REVOKED, Ordering::AcqRel, Ordering::Acquire);
    }
    state.load(Ordering::Acquire)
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
    deadline: Instant,
    tx: mpsc::Sender<CaptureRow>,
}
/// A live, nonserializable owner-local turn issued only by the actual capture
/// receiver. No public constructor or clone, and no implication of durable
/// execution, effects, or permission to train/export.
pub struct ClosedCapture {
    binding: ConsentBinding,
    turn: TurnId,
    rows: Vec<Shape>,
    user_source: Option<UserAnchor>,
    assistant_ids: Vec<Option<ItemId>>,
    source_end: Option<ArchiveCursor>,
    tool_names: HashMap<ToolCallId, String>,
    state: Arc<AtomicU8>,
}
impl ClosedCapture {
    pub fn turn(&self) -> &TurnId {
        &self.turn
    }
}
enum CaptureRow {
    Event(Shape, Option<UserAnchor>, Option<ItemId>, Option<String>),
    End(TurnId, ArchiveCursor),
}
#[derive(Default)]
struct PendingCapture {
    turn: Option<TurnId>,
    user: bool,
    calls: HashMap<ToolCallId, bool>,
    rows: Vec<Shape>,
    user_source: Option<UserAnchor>,
    assistant_ids: Vec<Option<ItemId>>,
    source_end: Option<ArchiveCursor>,
    tool_names: HashMap<ToolCallId, String>,
}
impl PendingCapture {
    fn push(&mut self, row: CaptureRow) -> bool {
        let (row, user_source, assistant, tool_name) = match row {
            CaptureRow::Event(row, user_source, assistant, tool_name) => {
                (row, user_source, assistant, tool_name)
            }
            CaptureRow::End(turn, cursor) => {
                if self.turn.as_ref() != Some(&turn)
                    || !self.user
                    || self.source_end.is_some()
                    || self.terminal()
                {
                    return false;
                }
                self.source_end = Some(cursor);
                return true;
            }
        };
        if self.source_end.is_some()
            && !matches!(
                &row,
                Shape::Terminal {
                    state: Terminal::Completed,
                    ..
                }
            )
        {
            return false;
        }
        let id = match &row {
            Shape::Started { turn }
            | Shape::UserMessage { turn }
            | Shape::AssistantMessage { turn }
            | Shape::Requested { turn, .. }
            | Shape::Completed { turn, .. }
            | Shape::Terminal { turn, .. } => turn,
        };
        if self.turn.as_ref().is_some_and(|turn| turn != id) || self.terminal() {
            return false;
        }
        let valid = match &row {
            Shape::Started { turn } if self.turn.is_none() => {
                self.turn = Some(turn.clone());
                true
            }
            Shape::UserMessage { .. } if self.turn.is_some() && !self.user => {
                self.user = true;
                true
            }
            Shape::AssistantMessage { .. } if self.user => assistant.as_ref().is_none_or(|id| {
                !self
                    .assistant_ids
                    .iter()
                    .any(|old| old.as_ref() == Some(id))
            }),
            Shape::Requested { call, .. } if self.user && self.calls.len() < MAX_TOOLS => {
                if self.calls.contains_key(call) {
                    false
                } else {
                    self.calls.insert(call.clone(), false);
                    true
                }
            }
            Shape::Completed { call, .. } if self.user => match self.calls.get_mut(call) {
                Some(closed) if !*closed => {
                    *closed = true;
                    true
                }
                _ => false,
            },
            Shape::Terminal { state, .. } if self.user => {
                *state != Terminal::Completed || self.calls.values().all(|closed| *closed)
            }
            _ => false,
        };
        if valid {
            match &row {
                Shape::UserMessage { .. } => self.user_source = user_source,
                Shape::AssistantMessage { .. } => self.assistant_ids.push(assistant),
                Shape::Requested { call, .. } => {
                    if let Some(name) = tool_name {
                        self.tool_names.insert(call.clone(), name);
                    }
                }
                _ => {}
            }
            self.rows.push(row);
        }
        valid
    }
    fn terminal(&self) -> bool {
        matches!(self.rows.last(), Some(Shape::Terminal { .. }))
    }
}
/// Receiver and lifetime control remain with the authenticated owner. A queue
/// gap invalidates the entire capture, even if a terminal event is present.
pub struct TrainingCapture {
    session: SessionId,
    generation: u64,
    registry: [u8; 32],
    recipient: [u8; 32],
    state: Arc<AtomicU8>,
    deadline: Instant,
    rx: mpsc::Receiver<CaptureRow>,
    pending: PendingCapture,
    closed_turns: HashSet<TurnId>,
    legacy_used: bool,
    closed_mode: bool,
}
impl std::fmt::Debug for TrainingCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrainingCapture")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}
impl TrainingCapture {
    pub fn binding(&self) -> (&SessionId, u64, [u8; 32], [u8; 32]) {
        (
            &self.session,
            self.generation,
            self.registry,
            self.recipient,
        )
    }
    pub fn state(&self) -> CaptureState {
        match effective_state(&self.state, self.deadline) {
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
        if self.closed_mode {
            return None;
        }
        self.legacy_used = true;
        while let Some(row) = self.receive_row() {
            if let CaptureRow::Event(shape, _, _, _) = row {
                return Some(shape);
            }
        }
        None
    }
    fn invalidate(&mut self) {
        let _ =
            self.state
                .compare_exchange(ACTIVE, INCOMPLETE, Ordering::AcqRel, Ordering::Acquire);
        self.pending = PendingCapture::default();
    }
    fn receive_row(&mut self) -> Option<CaptureRow> {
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
    // Only the existing synthetic core tests may bypass the owner ledger.
    #[cfg(test)]
    pub(crate) fn new_owner_mount(
        session: SessionId,
        generation: u64,
        registry: [u8; 32],
        recipient: [u8; 32],
        classes: BTreeMap<String, ToolClass>,
        capacity: usize,
    ) -> Result<(Self, TrainingCapture), MountError> {
        Self::new_until(
            session,
            generation,
            registry,
            recipient,
            classes,
            capacity,
            Instant::now() + Duration::from_secs(60),
        )
    }

    fn new_until(
        session: SessionId,
        generation: u64,
        registry: [u8; 32],
        recipient: [u8; 32],
        classes: BTreeMap<String, ToolClass>,
        capacity: usize,
        deadline: Instant,
    ) -> Result<(Self, TrainingCapture), MountError> {
        if Instant::now() >= deadline
            || session.as_str().trim().is_empty()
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
                deadline,
                tx,
            },
            TrainingCapture {
                session,
                generation,
                registry,
                recipient,
                state,
                deadline,
                rx,
                pending: PendingCapture::default(),
                closed_turns: HashSet::new(),
                legacy_used: false,
                closed_mode: false,
            },
        ))
    }
    pub fn matches_session(&self, session: &SessionId) -> bool {
        self.session == *session && effective_state(&self.state, self.deadline) == ACTIVE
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
        self.send_row(CaptureRow::Event(value, None, None, None));
    }
    fn send_row(&self, value: CaptureRow) {
        if effective_state(&self.state, self.deadline) == ACTIVE && self.tx.try_send(value).is_err()
        {
            self.invalidate();
        }
    }
    pub(crate) fn record_start(&self, turn: &TurnId) {
        self.send_shape(Shape::Started { turn: turn.clone() });
    }
    #[cfg(test)]
    pub(crate) fn record_user(&self, turn: &TurnId) {
        self.send_shape(Shape::UserMessage { turn: turn.clone() });
    }
    pub(crate) fn record_user_committed(
        &self,
        turn: &TurnId,
        item: &ItemId,
        store: &dyn crate::state_store::StateStore,
    ) {
        let anchor = ArchiveCursor::capture(store, &self.session).map(|cursor| UserAnchor {
            item: item.clone(),
            cursor,
        });
        self.send_row(CaptureRow::Event(
            Shape::UserMessage { turn: turn.clone() },
            anchor,
            None,
            None,
        ));
    }
    pub(crate) fn record_source_end(
        &self,
        turn: &TurnId,
        store: &dyn crate::state_store::StateStore,
    ) {
        if let Some(cursor) = ArchiveCursor::capture(store, &self.session) {
            self.send_row(CaptureRow::End(turn.clone(), cursor));
        }
    }
    /// Synchronous cheap projection; try_send is never a wait. Unknown tool or
    /// channel full/closed invalidates capture instead of silently losing rows.
    pub fn observe(&self, event: &TurnEvent) {
        if effective_state(&self.state, self.deadline) != ACTIVE {
            return;
        }
        let value = match event {
            // The session FSM is the only authoritative start boundary.
            TurnEvent::TurnStarted { .. } => return,
            TurnEvent::ItemAdded { turn_id, item } => match item {
                // User messages are recorded only after canonical persistence.
                TurnItem::UserMessage(_) => return,
                TurnItem::AssistantMessage(item) => {
                    self.send_row(CaptureRow::Event(
                        Shape::AssistantMessage {
                            turn: turn_id.clone(),
                        },
                        None,
                        Some(item.id.clone()),
                        None,
                    ));
                    return;
                }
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
                self.send_row(CaptureRow::Event(
                    Shape::Requested {
                        turn: turn_id.clone(),
                        call: call_id.clone(),
                        class,
                    },
                    None,
                    None,
                    Some(tool_name.clone()),
                ));
                return;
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
    use harw_types::ToolCallId;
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
    fn closed_capture_is_issued_only_from_its_own_queue() {
        let session = SessionId::from_str("fixture-session");
        let binding = ConsentBinding {
            tenant: TenantId::from_str("tenant"),
            workspace: WorkspaceId::from_str("workspace"),
            subject: [1; 32],
            session: session.clone(),
            dataset: [4; 32],
            generation: 1,
            source_revision: 1,
            registry: [2; 32],
            recipient: [3; 32],
            review_receipt: [5; 32],
        };
        let mut ledger = ConsentLedger::default();
        ledger
            .register(
                binding.clone(),
                BTreeMap::from([("fs.read".into(), ToolClass::Read)]),
                Duration::from_secs(60),
                |_, _, _| true,
            )
            .unwrap();
        let (tap, mut capture) = ledger.mount(&binding, 16).unwrap();
        let turn = TurnId::from_str("turn");
        tap.record_start(&turn);
        tap.record_user(&turn);
        assert!(
            ledger
                .next_closed_turn(&binding, &mut capture)
                .unwrap()
                .is_none()
        );
        tap.observe(&request("fs.read"));
        tap.observe(&TurnEvent::ToolCallCompleted {
            turn_id: turn.clone(),
            call_id: ToolCallId::from_str("call"),
            result: harw_protocol::items::ToolCallResult::success(
                serde_json::json!({"synthetic":true}),
            ),
            duration_ms: 1,
            placement: Some(ToolPlacement::Host),
        });
        tap.observe(&TurnEvent::TurnCompleted {
            turn_id: turn.clone(),
            usage: None,
        });
        let closed = ledger
            .next_closed_turn(&binding, &mut capture)
            .unwrap()
            .unwrap();
        assert_eq!(closed.turn(), &turn);
        assert_eq!(ledger.closed_shapes(&binding, &closed).unwrap().len(), 5);
        assert!(
            ledger
                .next_closed_turn(&binding, &mut capture)
                .unwrap()
                .is_none()
        );
        let mut other = binding.clone();
        other.recipient = [8; 32];
        assert!(ledger.closed_shapes(&other, &closed).is_none());
        ledger.revoke(&session);
        assert!(ledger.closed_shapes(&binding, &closed).is_none());
    }

    #[test]
    fn incomplete_success_and_legacy_drains_cannot_issue_closed_turns() {
        let session = SessionId::from_str("fixture-session");
        let binding = ConsentBinding {
            tenant: TenantId::from_str("tenant"),
            workspace: WorkspaceId::from_str("workspace"),
            subject: [1; 32],
            session: session.clone(),
            dataset: [4; 32],
            generation: 1,
            source_revision: 1,
            registry: [2; 32],
            recipient: [3; 32],
            review_receipt: [5; 32],
        };
        let mut ledger = ConsentLedger::default();
        ledger
            .register(
                binding.clone(),
                BTreeMap::from([("fs.read".into(), ToolClass::Read)]),
                Duration::from_secs(60),
                |_, _, _| true,
            )
            .unwrap();
        let (tap, mut capture) = ledger.mount(&binding, 16).unwrap();
        let turn = TurnId::from_str("turn");
        tap.record_start(&turn);
        tap.record_user(&turn);
        tap.observe(&request("fs.read"));
        tap.observe(&TurnEvent::TurnCompleted {
            turn_id: turn.clone(),
            usage: None,
        });
        assert!(ledger.next_closed_turn(&binding, &mut capture).is_err());
        assert_eq!(capture.state(), CaptureState::Incomplete);
        let mut next = binding.clone();
        next.generation = 2;
        next.review_receipt = [6; 32];
        ledger
            .register(
                next.clone(),
                BTreeMap::new(),
                Duration::from_secs(60),
                |_, _, _| true,
            )
            .unwrap();
        let (tap, mut capture) = ledger.mount(&next, 16).unwrap();
        tap.record_start(&turn);
        tap.record_user(&turn);
        assert!(capture.try_recv().is_some());
        tap.observe(&TurnEvent::TurnCompleted {
            turn_id: turn,
            usage: None,
        });
        assert!(ledger.next_closed_turn(&next, &mut capture).is_err());
    }

    #[test]
    fn owner_consent_is_exact_one_mount_and_revocable() {
        let session = SessionId::from_str("fixture-session");
        let binding = ConsentBinding {
            tenant: TenantId::from_str("tenant"),
            workspace: WorkspaceId::from_str("workspace"),
            subject: [1; 32],
            session: session.clone(),
            dataset: [4; 32],
            generation: 1,
            source_revision: 1,
            registry: [2; 32],
            recipient: [3; 32],
            review_receipt: [5; 32],
        };
        let ttl = Duration::from_secs(60);
        let classes = BTreeMap::from([("fs.read".into(), ToolClass::Read)]);
        let mut ledger = ConsentLedger::default();
        assert!(
            ledger
                .register(binding.clone(), classes.clone(), ttl, |_, _, _| false)
                .is_err()
        );
        assert!(
            ledger
                .register(
                    binding.clone(),
                    classes.clone(),
                    Duration::ZERO,
                    |_, _, _| true
                )
                .is_err()
        );
        assert!(
            ledger
                .register(
                    binding.clone(),
                    classes.clone(),
                    ttl,
                    |actual, map, time| actual == &binding && map == &classes && time == ttl
                )
                .is_ok()
        );
        let mut foreign = binding.clone();
        foreign.recipient = [8; 32];
        assert!(ledger.mount(&foreign, 8).is_err());
        let (tap, mut capture) = ledger.mount(&binding, 8).unwrap();
        assert!(ledger.current(&binding, &capture));
        assert!(!ledger.current(&foreign, &capture));
        assert!(ledger.mount(&binding, 8).is_err());
        tap.observe(&request("fs.read"));
        assert!(matches!(
            capture.try_recv(),
            Some(Shape::Requested {
                class: ToolClass::Read,
                ..
            })
        ));
        tap.record_start(&TurnId::from_str("turn"));
        ledger.revoke(&session);
        assert_eq!(capture.state(), CaptureState::Revoked);
        assert!(!ledger.current(&binding, &capture));
        assert!(capture.try_recv().is_none());
        assert!(!tap.matches_session(&session));
        assert!(
            ledger
                .register(binding.clone(), classes.clone(), ttl, |_, _, _| true)
                .is_err()
        );
        let mut next = binding.clone();
        next.generation = 2;
        assert!(
            ledger
                .register(next.clone(), classes.clone(), ttl, |_, _, _| true)
                .is_err()
        );
        next.review_receipt = [6; 32];
        assert!(
            ledger
                .register(next.clone(), classes, ttl, |_, _, _| true)
                .is_ok()
        );
        let (tap2, mut cap2) = ledger.mount(&next, 8).unwrap();
        assert!(!ledger.current(&binding, &cap2));
        assert!(ledger.current(&next, &cap2));
        drop(ledger);
        assert_eq!(cap2.state(), CaptureState::Revoked);
        assert!(cap2.try_recv().is_none());
        assert!(!tap2.matches_session(&session));
    }

    #[test]
    fn expired_capture_rejects_already_queued_rows() {
        let (mut tap, mut capture) = tap(4);
        tap.record_start(&TurnId::from_str("turn"));
        let deadline = Instant::now();
        tap.deadline = deadline;
        capture.deadline = deadline;
        assert_eq!(capture.state(), CaptureState::Revoked);
        assert!(capture.try_recv().is_none());
        assert!(!tap.matches_session(&SessionId::from_str("fixture-session")));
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
