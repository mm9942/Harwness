//! An opt-in native model connection to actual live context-ledger activity.
//! This is an observation and advisory interface, never a fact verifier,
//! context disclosure, permission grant or automatic memory update.

/// Revision-bound sparse inputs for an approved local specialist.
pub mod memory_features;

/// A single admitted turn and WorkDriver decision.
#[cfg(feature = "work-state")]
pub mod round;

use harw_context_ledger::TurnActivity;
use harw_core::session::{AgentSession, SessionState, TurnHandle};
use harw_digest::ContentDigest;
use harw_native_model::{Engine, Error as ModelError, NativeModel};
use harw_types::{SessionId, TurnId};

/// A model can propose reviewing context selection or abstain. A host must
/// separately review and authorize any effect; neither answer proves a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextAdvice {
    Abstain,
    ReviewContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextRefusal {
    #[cfg(feature = "os-lifecycle")]
    Host(crate::os_lifecycle::Error),
    Denied,
    Stale,
    Model(ModelError),
}

/// Fence the exact running session/turn and its host-selected execution scope.
/// The fields are not a grant. Only an independently authenticated owner
/// admission may authorize access; use the mandatory callback below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextAdmission {
    scope: ContentDigest,
    session: SessionId,
    turn: TurnId,
}
impl ContextAdmission {
    pub fn new(scope: ContentDigest, session: &AgentSession, handle: &TurnHandle) -> Option<Self> {
        let binding = Self {
            scope,
            session: handle.session_id.clone(),
            turn: handle.turn_id.clone(),
        };
        binding.matches(session, handle).then_some(binding)
    }
    pub fn scope(&self) -> ContentDigest {
        self.scope
    }
    pub fn session_id(&self) -> &SessionId {
        &self.session
    }
    pub fn turn_id(&self) -> &TurnId {
        &self.turn
    }
    fn matches(&self, session: &AgentSession, handle: &TurnHandle) -> bool {
        session.state() == &SessionState::Running
            && session.id() == &self.session
            && handle.session_id == self.session
            && handle.turn_id == self.turn
            && session.current_turn() == Some(&self.turn)
    }
}

/// Read from the actual admitted session's ledger, call the already started
/// statically linked model on three recent record counts, and recheck both the
/// live admission and observation before returning any advisory answer.
///
/// The trusted host must implement `current` against its real owner/session
/// and current lease or grant. A model-supplied digest or boolean is not
/// authority. Counts are not an evidence revision, a unique fragment count or
/// a complete history; even matching counts cannot prove that a fact is true.
/// No labels, text, history or fabricated zeroes are delivered. The caller
/// must use the existing isolated worker rather than the UI/renderer thread.
pub fn infer_context_advice<E: Engine<Request = TurnActivity, Response = ContextAdvice>>(
    model: &NativeModel<E>,
    session: &AgentSession,
    handle: &TurnHandle,
    binding: &ContextAdmission,
    current: impl FnMut(&ContextAdmission) -> bool,
) -> Result<Option<ContextAdvice>, ContextRefusal> {
    review_activity(session, handle, binding, current, |activity| {
        model.infer(binding.scope, activity).map_err(ContextRefusal::Model)
    })
}

/// No ledger sequence, identity or grant crosses the engine interface.
/// Equal counters after eviction cannot validate the previous observation.
pub(crate) fn review_activity(
    session: &AgentSession,
    handle: &TurnHandle,
    binding: &ContextAdmission,
    mut current: impl FnMut(&ContextAdmission) -> bool,
    dispatch: impl FnOnce(TurnActivity) -> Result<ContextAdvice, ContextRefusal>,
) -> Result<Option<ContextAdvice>, ContextRefusal> {
    if !binding.matches(session, handle) || !current(binding) {
        return Err(ContextRefusal::Denied);
    }
    let Some(row) = session.native_context_snapshot(handle) else {
        return Ok(None);
    };
    let advice = dispatch(row.0)?;
    if !binding.matches(session, handle) || !current(binding) {
        return Err(ContextRefusal::Denied);
    }
    if session.native_context_snapshot(handle) != Some(row) {
        return Err(ContextRefusal::Stale);
    }
    Ok(Some(advice))
}

#[cfg(test)]
mod tests;
