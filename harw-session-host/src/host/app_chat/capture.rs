use super::super::{DriverEvent, EventSink, SessionEvent, TurnEvent, TurnId, TurnInput, opening_turn};
use harw_protocol::{ContentPart, TurnItem};
use harw_types::{ItemId, MessagePhase};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};

pub(super) struct Candidate {
    pub(super) id: ItemId,
    pub(super) digest: blake3::Hash,
}

impl Candidate {
    pub(super) fn from_item(item: &TurnItem) -> Option<Self> {
        let TurnItem::AssistantMessage(message) = item else { return None; };
        if !matches!(message.phase, Some(MessagePhase::FinalAnswer))
            || message.content.len() > 64 || message.id.as_str().len() > 512
        {
            return None;
        }
        let mut remaining = 65_536_usize;
        let mut present = false;
        for part in &message.content {
            let ContentPart::Text { text } = part else { return None; };
            remaining = remaining.checked_sub(text.len())?;
            present |= !text.trim().is_empty();
        }
        if !present { return None; }
        Some(Self {
            id: message.id.clone(),
            digest: blake3::hash(&serde_json::to_vec(item).ok()?),
        })
    }
}

#[derive(Default)]
struct Events {
    root: Option<TurnId>,
    round: bool,
    answer: Option<Candidate>,
    completed: bool,
}

impl Events {
    fn bind(&mut self, id: &TurnId) -> bool {
        self.root.get_or_insert_with(|| id.clone()) == id
    }

    fn observe(&mut self, event: &DriverEvent) -> bool {
        let event = match event {
            DriverEvent::HistoryReplaced | DriverEvent::Session(SessionEvent::SessionError { .. }) => return false,
            DriverEvent::Session(SessionEvent::TurnStarted { turn_id, .. }) => {
                return !self.completed && self.bind(turn_id);
            }
            DriverEvent::Turn(event) => event,
            _ => return true,
        };
        if let Some(id) = opening_turn(event) && !self.bind(id) {
            return false;
        }
        match event {
            TurnEvent::CompactionApplied { .. } | TurnEvent::TurnFailed { .. }
            | TurnEvent::TurnAborted { .. } => return false,
            TurnEvent::UsageUpdated { final_round: true, .. } => {
                if self.completed { return false; }
                self.answer = None;
                self.round = true;
            }
            TurnEvent::ItemAdded { item, .. } => {
                if self.completed { return false; }
                if let TurnItem::AssistantMessage(message) = item
                    && matches!(message.phase, Some(MessagePhase::FinalAnswer))
                {
                    if !self.round || self.answer.is_some() { return false; }
                    self.answer = Candidate::from_item(item);
                    return self.answer.is_some();
                }
            }
            TurnEvent::TurnCompleted { .. } => {
                if self.completed || self.answer.is_none() { return false; }
                self.completed = true;
            }
            _ => {}
        }
        true
    }
}

// A different sink is installed for each continuation. Late events from a
// previous leg can never supply a candidate for the resumed one.
#[derive(Default)]
pub(super) struct Round {
    events: Mutex<Events>,
    invalid: AtomicBool,
}

impl Round {
    pub(super) fn wrap(self: &Arc<Self>, downstream: Arc<dyn EventSink>) -> Arc<dyn EventSink> {
        Arc::new(Observed { round: Arc::clone(self), downstream })
    }

    pub(super) fn resume(&self) -> Option<Self> {
        let events = self.events.try_lock().ok()?;
        if self.invalid.load(Ordering::Acquire) || events.completed { return None; }
        Some(Self {
            events: Mutex::new(Events { root: Some(events.root.clone()?), ..Events::default() }),
            ..Self::default()
        })
    }

    pub(super) fn completed(&self, root: &TurnId) -> Option<Candidate> {
        let mut events = self.events.try_lock().ok()?;
        if self.invalid.load(Ordering::Acquire) || !events.completed || events.root.as_ref() != Some(root) { return None; }
        events.answer.take()
    }
}

struct Observed {
    round: Arc<Round>,
    downstream: Arc<dyn EventSink>,
}

impl EventSink for Observed {
    fn work_origin(&self, input: &TurnInput) -> Option<crate::host::HostedWorkOrigin> {
        self.downstream.work_origin(input)
    }

    fn work_audit(&self, input: &TurnInput) -> Option<harw_tools::executor::WorkAudit> {
        self.downstream.work_audit(input)
    }

    fn provider_requested(&self, class: Option<harw_protocol::endpoint::ProviderClass>) {
        self.downstream.provider_requested(class);
    }

    fn emit(&self, event: DriverEvent) {
        if !self.round.events.try_lock().is_ok_and(|mut events| events.observe(&event)) {
            self.round.invalid.store(true, Ordering::Release);
        }
        self.downstream.emit(event);
    }
}
