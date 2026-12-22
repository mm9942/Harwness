//! Agents of a hosted session: the chosen agent definition, approvals of child
//! agents, and the turn that continues a session with their results.
//!
//! Lock order: the slot, then the driver's table of child agents. The driver
//! methods called here under the slot lock never call an event sink back.
//!
//! A background turn starts in [`begin_background`] and always ends in
//! `settle`, like a user turn. Before it starts, `background_ready` is cleared,
//! so a failed or interrupted one is not repeated; only new results start
//! another. User input goes first, and its turn delivers the results itself.
//!
//! After a restart [`resume_handoffs`] opens the sessions whose child agents
//! left something behind. It only opens them: their results arrive as
//! `BackgroundResultsReady` like any other and start the one background turn.

use harw_protocol::methods::METHOD_AGENTS_SELECT;
use harw_protocol::session_wire::{AgentDefinition, SelectedAgent};

use super::*;
use crate::driver::CancelSignal;

/// How long a background turn waits before it looks again at a session that
/// is held elsewhere or under maintenance. No other event reports those ends.
const BACKGROUND_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};
/// Longest accepted agent name and `client_msg_id` in bytes.
const MAX_NAME_BYTES: usize = 200;
/// Longest agent name repeated in a message, in characters.
const MAX_SHOWN_NAME: usize = 80;

/// Who resolved an approval whose child agent is gone.
pub(super) const ENDED: &str = "agent ended";
const TIMED_OUT: &str = "approval timeout";

const TEXT_CHOSEN: &str = "Der gewählte Agent gilt ab der nächsten Nachricht";
const TEXT_DEFAULT: &str = "Der Standardagent gilt ab der nächsten Nachricht";
const TEXT_UNCHANGED: &str = "Dieser Agent ist bereits gewählt";
const TEXT_DRAINING: &str = "Der Server wird gerade beendet";
const TEXT_CLOSED: &str = "Die Sitzung ist geschlossen";
const TEXT_INTERRUPTED: &str = "Die Sitzung wurde unterbrochen; bitte zuerst fortsetzen";
const TEXT_UNKNOWN: &str = "Dieser Agent kann hier nicht gestartet werden";
const TEXT_WAITING: &str = "Die Sitzung wartet auf eine Freigabe";
const TEXT_COMPACTING: &str = "Der Verlauf wird gerade verdichtet";
const TEXT_RUNNING: &str = "Es läuft gerade eine Antwort; bitte danach erneut versuchen";
const TEXT_QUEUED: &str = "Es warten noch Nachrichten; bitte danach erneut versuchen";
const TEXT_AGENTS: &str = "Es laufen noch Agenten dieser Sitzung; bitte danach erneut versuchen";
const TEXT_UNSUPPORTED: &str = "Dieser Server kann keinen Agenten für eine Sitzung wählen";

/// An approval a child agent asked for.
pub(super) struct ChildApproval {
    pub(super) request: ApprovalRequest,
    /// The child no longer waits; the timeout is not recorded yet.
    pub(super) closed: bool,
}

/// A background turn that [`begin_background`] started.
pub(super) struct BackgroundTurn {
    settings: Vec<Setting>,
    cancel: CancelSignal,
}

// ---------------------------------------------------------------------------
// Background turn
// ---------------------------------------------------------------------------

/// Occupy an idle session whose child agents have results. After `Some` the
/// caller must run [`run_background`] and then `settle`.
pub(super) fn begin_background(
    host: &Arc<HostInner>,
    slot: &Arc<Slot>,
    state: &mut SlotState,
) -> Option<BackgroundTurn> {
    if !state.background_ready {
        return None;
    }
    if state.arbiter.is_maintaining() {
        schedule_retry(host, slot, state);
        return None;
    }
    if state.arbiter.depth() > 0
        || state.arbiter.is_running()
        || state.parked
        || state.record.state == HostedState::Interrupted
    {
        // Looked at again after that turn or after `session.resume`.
        return None;
    }
    state.background_ready = false;
    if host.is_draining() || state.ephemeral || state.record.state.is_terminal() {
        return None;
    }
    let id = &slot.id;
    if !host.driver.has_background_results(id) {
        // A user turn delivered them already.
        return None;
    }
    let leased_now = state.lease.is_none();
    match host.ensure_lease(id, state) {
        Ok(()) => {}
        Err(HostError::Busy(_)) => {
            // Nothing failed for the user; the results wait.
            state.background_ready = true;
            schedule_retry(host, slot, state);
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, session = %id.as_str(), "session host: background turn not started");
            return None;
        }
    }
    if !state.arbiter.begin_background() {
        if leased_now {
            host.release_lease(id, state, false);
        }
        state.background_ready = true;
        return None;
    }
    state.background_base = Some(state.settled_head());
    let (cancel_tx, cancel) = watch::channel(false);
    state.cancel = Some(cancel_tx);
    state.set_state(HostedState::Running);
    host.save(state);
    Some(BackgroundTurn {
        settings: std::mem::take(&mut state.pending_settings),
        cancel,
    })
}

/// Run a started background turn to its outcome. The work is a task of its
/// own, so that a panic cannot leave the session busy.
pub(super) async fn run_background(
    host: &Arc<HostInner>,
    slot: &Arc<Slot>,
    turn: BackgroundTurn,
) -> TurnOutcome {
    let work = tokio::spawn(background_work(Arc::clone(host), Arc::clone(slot), turn));
    match work.await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => TurnOutcome::Failed(error.to_string()),
        Err(_) => TurnOutcome::Failed("the background turn stopped unexpectedly".into()),
    }
}

async fn background_work(
    host: Arc<HostInner>,
    slot: Arc<Slot>,
    turn: BackgroundTurn,
) -> Result<TurnOutcome, HostError> {
    host.prepare_execution(&slot).await?;
    for setting in turn.settings {
        if let Err(error) = host.driver.apply_setting(&slot.id, setting).await {
            tracing::warn!(%error, "session host: setting failed");
        }
    }
    limits::push_stored_limits(&host, &slot).await;
    let sink: Arc<dyn EventSink> = Arc::new(SlotSink {
        host: Arc::downgrade(&host),
        slot: Arc::clone(&slot),
        rewrite_receipt: None,
    });
    host.driver
        .run_background_turn(&slot.id, turn.cancel, sink)
        .await
}

/// Look at the waiting results again later. At most one task waits per slot,
/// and it keeps neither the host nor the session alive.
fn schedule_retry(host: &Arc<HostInner>, slot: &Arc<Slot>, state: &mut SlotState) {
    if state.background_retry {
        return;
    }
    state.background_retry = true;
    let host = Arc::downgrade(host);
    let slot = Arc::downgrade(slot);
    tokio::spawn(async move {
        tokio::time::sleep(BACKGROUND_RETRY).await;
        let (Some(host), Some(slot)) = (host.upgrade(), slot.upgrade()) else {
            return;
        };
        let ready = {
            let Ok(mut state) = slot.lock() else { return };
            state.background_retry = false;
            state.background_ready
        };
        if ready {
            pump(host, slot);
        }
    });
}

// ---------------------------------------------------------------------------
// Results from before a restart
// ---------------------------------------------------------------------------

/// Which sessions still have to be opened for the results of their earlier
/// child agents. A leaf lock: never held across an `.await` or a slot lock.
#[derive(Default)]
pub(super) struct HandoffSearch {
    /// [`SessionHost::resume_handoffs`] was called.
    asked: bool,
    /// The driver has not named the sessions yet.
    search: bool,
    /// Named by the driver, but not admitted or free yet.
    waiting: Vec<SessionId>,
    /// Resumed after an interruption and not looked up yet.
    resumed: Vec<SessionId>,
    /// The next pass also looks at `search` and `waiting`.
    retry: bool,
    /// A pass runs. At most one does.
    running: bool,
    /// Something was added while it ran.
    again: bool,
}

pub(super) fn resume_handoffs(host: &Arc<HostInner>) {
    {
        let Ok(mut search) = host.handoffs.lock() else {
            return;
        };
        if std::mem::replace(&mut search.asked, true) {
            return;
        }
        search.search = true;
        search.retry = true;
    }
    start_pass(host);
}

/// A client may be the creator that a waiting session needs, so the sessions
/// that were refused before get another look.
pub(super) fn client_arrived(host: &Arc<HostInner>) {
    {
        let Ok(mut search) = host.handoffs.lock() else {
            return;
        };
        if !search.asked
            || (!search.search && search.waiting.is_empty() && search.resumed.is_empty())
        {
            return;
        }
        search.retry = true;
    }
    start_pass(host);
}

/// An interrupted session was passed over; only `session.resume` lets it
/// continue. Looks at no other session.
pub(super) fn session_resumed(host: &Arc<HostInner>, id: &SessionId) {
    {
        let Ok(mut search) = host.handoffs.lock() else {
            return;
        };
        if !search.asked {
            return;
        }
        if !search.resumed.contains(id) {
            search.resumed.push(id.clone());
        }
    }
    start_pass(host);
}

fn start_pass(host: &Arc<HostInner>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        // The wish stays for the next hello.
        return;
    };
    {
        let Ok(mut search) = host.handoffs.lock() else {
            return;
        };
        if search.running {
            search.again = true;
            return;
        }
        search.running = true;
    }
    runtime.spawn(handoff_pass(Arc::downgrade(host)));
}

/// Open the sessions that are due, one after another. Between two of them the
/// task keeps the host alive only weakly.
async fn handoff_pass(host: Weak<HostInner>) {
    loop {
        let Some(due) = due_handoffs(&host).await else {
            return;
        };
        for id in due {
            let Some(strong) = host.upgrade() else { return };
            if strong.is_draining() {
                break;
            }
            // A task of its own, so that a panic does not end the pass.
            let wait = tokio::spawn(open_for_handoffs(strong, id.clone()))
                .await
                .unwrap_or(false);
            let Some(strong) = host.upgrade() else { return };
            let Ok(mut search) = strong.handoffs.lock() else {
                return;
            };
            search.waiting.retain(|waiting| *waiting != id);
            if wait {
                search.waiting.push(id);
            }
        }
        let Some(strong) = host.upgrade() else { return };
        let Ok(mut search) = strong.handoffs.lock() else {
            return;
        };
        if strong.is_draining() || !std::mem::take(&mut search.again) {
            search.running = false;
            return;
        }
    }
}

/// The sessions this pass looks at; `None` when the host is gone.
async fn due_handoffs(host: &Weak<HostInner>) -> Option<Vec<SessionId>> {
    let host = host.upgrade()?;
    if host.is_draining() {
        return Some(Vec::new());
    }
    let (retry, resumed, ask) = {
        let mut search = host.handoffs.lock().ok()?;
        search.again = false;
        let retry = std::mem::take(&mut search.retry);
        let resumed = std::mem::take(&mut search.resumed);
        let ask = (retry && search.search) || !resumed.is_empty();
        (retry, resumed, ask)
    };
    let found = if ask {
        Some(host.driver.sessions_with_handoffs().await)
    } else {
        None
    };
    let mut search = host.handoffs.lock().ok()?;
    let mut due = Vec::new();
    match found {
        None => {}
        Some(Ok(found)) => {
            due.extend(resumed.into_iter().filter(|id| found.contains(id)));
            if retry && std::mem::take(&mut search.search) {
                for id in found {
                    if !search.waiting.contains(&id) {
                        search.waiting.push(id);
                    }
                }
            }
        }
        Some(Err(_)) => {
            // The next hello asks again.
            tracing::warn!("session host: results of earlier child agents could not be looked up");
            for id in resumed {
                if !search.resumed.contains(&id) {
                    search.resumed.push(id);
                }
            }
        }
    }
    if retry {
        for id in &search.waiting {
            if !due.contains(id) {
                due.push(id.clone());
            }
        }
    }
    Some(due)
}

/// Open the core of one session, so that its driver reports what is waiting.
/// `true`: not possible yet, look again after the next hello.
///
/// The session ledger alone never creates a hosted record here, and the only
/// authority is [`HostInner::execution_admission`].
async fn open_for_handoffs(host: Arc<HostInner>, id: SessionId) -> bool {
    match host.records.load(&id) {
        Ok(Some(_)) => {}
        Ok(None) => return false,
        Err(_) => return true,
    }
    if let Some(share) = host.share()
        && !matches!(peek_holder(share.index.sessions_root(), &id), Ok(None))
    {
        return true;
    }
    let slot = match host.slot(&id) {
        Ok(slot) => slot,
        Err(HostError::NotFound) => return false,
        Err(_) => return true,
    };
    match can_open(&host, &slot) {
        Opening::Now => {}
        Opening::Later => return true,
        Opening::Never => return false,
    }
    let Ok(head) = host.transcripts.head(&id) else {
        return true;
    };
    if host.prepare_execution(&slot).await.is_err() {
        // Not repeated: a changed admission would take the core out of service.
        tracing::warn!("session host: a session with earlier agent results was not admitted");
        return false;
    }
    if host.is_draining() {
        return true;
    }
    let sink: Arc<dyn EventSink> = Arc::new(SlotSink {
        host: Arc::downgrade(&host),
        slot: Arc::clone(&slot),
        rewrite_receipt: None,
    });
    if host.driver.watch_handoffs(&id, sink).await.is_err() {
        tracing::warn!("session host: a session with earlier agent results could not be opened");
        return false;
    }
    let Ok(mut state) = slot.lock() else {
        return false;
    };
    if state.record.state.is_terminal() || host.execution_admission(&state.record).is_err() {
        // Closed or revoked meanwhile, when there was no core to stop yet.
        host.driver.stop_all_agents(&id);
    } else if state.driver_head.is_none() && !state.arbiter.is_running() && !state.parked {
        // The core reflects the transcript from before it was opened, so a
        // later record of another process is noticed.
        state.driver_head = Some(head);
    }
    false
}

enum Opening {
    Now,
    Later,
    Never,
}

fn can_open(host: &HostInner, slot: &Slot) -> Opening {
    let Ok(state) = slot.lock() else {
        return Opening::Never;
    };
    if state.ephemeral
        || state.record.state.is_terminal()
        || state.record.state == HostedState::Interrupted
        || state.arbiter.is_running()
        || state.arbiter.depth() > 0
        || state.parked
        || state.driver_head.is_some()
    {
        // A turn opens the core itself, and `session.resume` asks again.
        return Opening::Never;
    }
    match host.execution_admission(&state.record) {
        Ok(_) => Opening::Now,
        Err(_) => Opening::Later,
    }
}

// ---------------------------------------------------------------------------
// Approvals of child agents
// ---------------------------------------------------------------------------

/// Show the approval of a child agent. The root turn does not park for it.
pub(super) fn child_requested(id: &SessionId, state: &mut SlotState, request: ApprovalRequest) {
    if state.record.state.is_terminal() {
        return;
    }
    state
        .child_approvals
        .retain(|child| child.request.id != request.id);
    state.child_approvals.push(ChildApproval {
        request: request.clone(),
        closed: false,
    });
    state.publish_side(id, SessionFrame::ApprovalRequested(request));
}

/// The child agent stopped waiting. Without effect when it was answered.
pub(super) fn child_closed(
    host: &Weak<HostInner>,
    slot: &Arc<Slot>,
    state: &mut SlotState,
    request: &ApprovalId,
) {
    let Some(child) = state
        .child_approvals
        .iter_mut()
        .find(|child| !child.closed && child.request.id == *request)
    else {
        return;
    };
    child.closed = true;
    let request = child.request.clone();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(close_child_approval(
            Weak::clone(host),
            Arc::downgrade(slot),
            request,
        ));
    }
}

/// Whether the host still remembers this request of a child agent.
pub(super) fn is_child_approval(state: &SlotState, request: &ApprovalId) -> bool {
    state
        .child_approvals
        .iter()
        .any(|child| child.request.id == *request)
}

/// Tell the clients that the request is over, and record its timeout once that
/// is reached: nothing earlier may be recorded, and nobody decided. Until then
/// the remembered entry makes a late answer `Expired`.
async fn close_child_approval(host: Weak<HostInner>, slot: Weak<Slot>, request: ApprovalRequest) {
    let mut announced = false;
    let mut retry = Duration::from_secs(1);
    loop {
        let now = jiff::Timestamp::now();
        let due = request.is_expired(now);
        {
            let (Some(host), Some(slot)) = (host.upgrade(), slot.upgrade()) else {
                return;
            };
            let recorded = due.then(|| {
                host.with_approval_epoch(|| host.approvals.expire(&slot.id, &request, now))
            });
            let Ok(mut state) = slot.lock() else { return };
            if !announced {
                announced = true;
                state.publish_side(
                    &slot.id,
                    SessionFrame::ApprovalResolved {
                        request_id: request.id.clone(),
                        decision: ReviewDecision::Rejected,
                        by: if due { TIMED_OUT } else { ENDED }.to_owned(),
                    },
                );
            }
            match recorded {
                None => {}
                Some(Ok(_)) => {
                    state
                        .child_approvals
                        .retain(|child| child.request.id != request.id);
                    return;
                }
                Some(Err(HostError::Revoked)) => return,
                Some(Err(error)) => {
                    tracing::warn!(%error, session = %slot.id.as_str(), "could not record child approval timeout");
                }
            }
        }
        let delay = if due {
            let delay = retry;
            retry = (retry * 2).min(Duration::from_secs(30));
            delay
        } else {
            Duration::try_from(request.timeout_at.duration_since(now)).unwrap_or_default()
        };
        tokio::time::sleep(delay).await;
    }
}

// ---------------------------------------------------------------------------
// Agent choice
// ---------------------------------------------------------------------------

/// Names a session can be started with, best first: the profile's active
/// definition, then root orchestrators, child orchestrators and workers. This
/// is the only place that decides what can be chosen.
fn startable(library: &[AgentDefinition]) -> Vec<String> {
    let mut rows: Vec<(bool, u8, &str)> = library
        .iter()
        .filter_map(|entry| {
            let rank = match entry.role.as_str() {
                "root-orchestrator" => 0,
                "child-orchestrator" => 1,
                "worker" => 2,
                _ => return None,
            };
            Some((!entry.active, rank, entry.name.as_str()))
        })
        .collect();
    rows.sort_unstable();
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter(|(_, _, name)| seen.insert(*name))
        .map(|(_, _, name)| name.to_owned())
        .collect()
}

impl HostInner {
    /// Make the driver use the stored choice, also when it is the default, so
    /// that it always mirrors the record. The same choice has no effect there.
    ///
    /// # Errors
    /// [`HostError::Denied`] with a readable text when the chosen agent is
    /// gone. A session never falls back to the default unnoticed.
    pub(super) fn apply_agent(&self, id: &SessionId, agent: Option<&str>) -> Result<(), HostError> {
        if let Some(name) = agent
            && let Some(overview) = self.overview.get()
            && !startable(&overview.library())
                .iter()
                .any(|known| known == name)
        {
            return Err(HostError::Denied(format!(
                "Der gewählte Agent „{}“ ist nicht mehr vorhanden; bitte einen anderen wählen",
                sanitize_notice(name, MAX_SHOWN_NAME)
            )));
        }
        match self.driver.select_agent(id, agent) {
            Err(HostError::NotImplemented(_)) => Err(HostError::Denied(TEXT_UNSUPPORTED.into())),
            result => result,
        }
    }
}

impl HostConnection {
    /// `startable` and `selected` of `agents.list`; empty without the feature.
    pub(super) fn agent_choices(
        &self,
        library: &[AgentDefinition],
    ) -> Result<(Vec<String>, Vec<SelectedAgent>), HostError> {
        if !self.agent_select.load(Ordering::Acquire)
            || !self.host.driver.supports_agent_selection()
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let selected = self
            .host
            .records
            .list()?
            .into_iter()
            .filter(|record| {
                !record.state.is_terminal()
                    && tenant_admits(self.identity.tenant.as_ref(), record.tenant.as_ref())
            })
            .filter_map(|record| {
                Some(SelectedAgent {
                    session_id: record.session_id,
                    agent: record.agent?,
                })
            })
            .collect();
        Ok((startable(library), selected))
    }

    /// Choose the agent of a session from its next turn on. The owner of the
    /// session needs `steer`, anyone else `control`. It changes neither the
    /// tier nor any other right of the session.
    pub(super) async fn agents_select_inner(
        &self,
        params: AgentSelectParams,
    ) -> Result<CommandRunResult, HostError> {
        let (overview, _tenant) = self.overview_admit(METHOD_AGENTS_SELECT, NEED_STEER)?;
        if !self.agent_select.load(Ordering::Acquire) {
            return Err(HostError::Denied(
                "feature `agent_select_v1` not negotiated".into(),
            ));
        }
        if params.client_msg_id.len() > MAX_NAME_BYTES {
            return Err(HostError::Protocol("invalid client_msg_id".into()));
        }
        let agent = params.agent.as_deref();
        if agent.is_some_and(|name| name.is_empty() || name.len() > MAX_NAME_BYTES) {
            return Err(HostError::Protocol("invalid agent".into()));
        }
        let id = &params.session_id;
        let slot = self.admitted_slot(id, Need::Steer)?;
        let owner = slot.lock()?.record.owner_principal == self.identity.principal.id();
        if !owner {
            Need::Control.require(self.granted()?)?;
        }
        // Read from disk, so not under the slot lock.
        let startable = startable(&overview.library());

        let mut state = slot.lock()?;
        let unavailable = |text: &str| Ok(refused_run(refusal_codes::NOT_AVAILABLE, text));
        if self.host.is_draining() {
            return unavailable(TEXT_DRAINING);
        }
        if state.ephemeral {
            return Ok(refused_run(
                refusal_codes::SESSION_NOT_HOSTED,
                TEXT_SESSION_NOT_HOSTED,
            ));
        }
        if state.record.state.is_terminal() {
            return unavailable(TEXT_CLOSED);
        }
        if state.record.state == HostedState::Interrupted {
            return unavailable(TEXT_INTERRUPTED);
        }
        if state.record.agent.as_deref() == agent {
            return Ok(chosen(CommandEffect::Applied, TEXT_UNCHANGED));
        }
        if agent.is_some_and(|name| !startable.iter().any(|known| known == name)) {
            return Ok(refused_run(refusal_codes::OP_FAILED, TEXT_UNKNOWN));
        }
        if state.parked {
            return unavailable(TEXT_WAITING);
        }
        if state.arbiter.is_maintaining() {
            return unavailable(TEXT_COMPACTING);
        }
        if state.arbiter.is_running() {
            return unavailable(TEXT_RUNNING);
        }
        if state.arbiter.depth() > 0 {
            return unavailable(TEXT_QUEUED);
        }
        if self.host.driver.has_running_agents(id) {
            return unavailable(TEXT_AGENTS);
        }

        let before = (state.record.agent.clone(), state.record.updated_at);
        state.record.agent.clone_from(&params.agent);
        state.record.updated_at = jiff::Timestamp::now();
        if let Err(error) = self.host.records.save(&state.record) {
            (state.record.agent, state.record.updated_at) = before;
            return Err(error);
        }
        if let Err(error) = self.host.driver.select_agent(id, agent) {
            (state.record.agent, state.record.updated_at) = before;
            if let Err(error) = self.host.records.save(&state.record) {
                tracing::warn!(%error, session = %id.as_str(), "session host: agent choice not restored");
            }
            return Ok(refused_run(
                refusal_codes::OP_FAILED,
                &format!(
                    "Der Agent konnte nicht gewählt werden: {}",
                    sanitize_notice(&error.to_string(), MAX_NOTICE_CHARS)
                ),
            ));
        }
        Ok(chosen(
            CommandEffect::Staged,
            if agent.is_some() {
                TEXT_CHOSEN
            } else {
                TEXT_DEFAULT
            },
        ))
    }
}

fn chosen(effect: CommandEffect, text: &str) -> CommandRunResult {
    CommandRunResult {
        ok: true,
        text: text.to_owned(),
        data: None,
        effect,
        reason_code: None,
        stepup: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::PoisonError;
    use std::sync::atomic::AtomicUsize;

    use harw_protocol::approvals::ApprovalKind;
    use harw_protocol::items::TurnItem;
    use harw_protocol::session_wire::ForkFrom;
    use harw_session_store::{RecordKind, TranscriptRecord};
    use harw_types::{PermissionTier, RiskLevel, ThreadRef, WorkId};
    use jiff::SignedDuration;
    use tokio::sync::Notify;

    use super::*;
    use crate::approvals::MemoryApprovals;
    use crate::driver::{DriverFuture, ExecutionAdmission};
    use crate::identity::test_identity::{local, scoped, uia};
    use crate::index::{ProfileIndex, ProfilePage, ProjectPage, ResolvedProject, ShareSettings};
    use crate::overview::Overview;
    use crate::replay::MemoryTranscripts;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How the next turn ends instead of completing.
    #[derive(Clone, Copy)]
    enum Fate {
        Fail,
        Panic,
        Park,
    }

    #[derive(Default)]
    struct Scripted {
        transcripts: Arc<MemoryTranscripts>,
        approvals: Arc<MemoryApprovals>,
        no_selection: AtomicBool,
        refuse_selection: AtomicBool,
        select_calls: AtomicUsize,
        selected: Mutex<HashMap<SessionId, Option<String>>>,
        /// Results of child agents wait.
        results: AtomicBool,
        running_agents: AtomicBool,
        stops: AtomicUsize,
        waiters: Mutex<HashSet<ApprovalId>>,
        answers: Mutex<Vec<(ApprovalId, ReviewDecision)>>,
        turns: Mutex<Vec<String>>,
        resumes: AtomicUsize,
        fate: Mutex<Option<Fate>>,
        /// Turns wait for `release` or their cancel signal.
        hold: AtomicBool,
        release: Notify,
        /// Head up to which the driver knows its own records.
        own: Mutex<Option<u64>>,
        /// Sessions with results from before a restart.
        handoffs: Mutex<Vec<SessionId>>,
        searches: AtomicUsize,
        watched: Mutex<Vec<SessionId>>,
    }

    impl Scripted {
        fn turns(&self) -> Vec<String> {
            lock(&self.turns).clone()
        }

        async fn turn(
            &self,
            id: &SessionId,
            name: String,
            mut cancel: CancelSignal,
            sink: Arc<dyn EventSink>,
        ) -> Result<TurnOutcome, HostError> {
            lock(&self.turns).push(name);
            let turn_id = TurnId::new();
            sink.emit(DriverEvent::Session(SessionEvent::TurnStarted {
                session_id: id.clone(),
                turn_id: turn_id.clone(),
            }));
            self.transcripts.append(TranscriptRecord::new(
                id.clone(),
                ThreadRef::from_str("root"),
                self.transcripts.head(id)?,
                jiff::Timestamp::now(),
                RecordKind::Turn,
                serde_json::Value::Null,
            ));
            sink.emit(DriverEvent::DurableAdvanced);
            let fate = lock(&self.fate).take();
            match fate {
                Some(Fate::Fail) => return Err(HostError::Driver("scripted failure".into())),
                Some(Fate::Panic) => panic!("scripted turn panic"),
                Some(Fate::Park) => {
                    let request = request(SignedDuration::from_mins(5))?;
                    self.approvals.issue(id, request.clone())?;
                    sink.emit(DriverEvent::ApprovalRequested(request));
                    return Ok(TurnOutcome::AwaitingApproval);
                }
                None => {}
            }
            if self.hold.load(Ordering::SeqCst) {
                tokio::select! {
                    () = self.release.notified() => {}
                    _ = cancel.changed() => return Ok(TurnOutcome::Interrupted),
                }
            }
            // Like the core: any completed turn delivers the waiting results.
            self.results.store(false, Ordering::SeqCst);
            sink.emit(DriverEvent::Turn(TurnEvent::TurnCompleted {
                turn_id,
                usage: None,
            }));
            Ok(TurnOutcome::Completed)
        }
    }

    impl TurnDriver for Scripted {
        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn committed_fork_head(
            &self,
            _: &SessionId,
            _: &SessionId,
        ) -> DriverFuture<'_, Option<u64>> {
            Box::pin(async { Ok(Some(0)) })
        }

        fn seed_fork_history(&self, _: &SessionId, _: Vec<TurnItem>) -> DriverFuture<'_, u64> {
            Box::pin(async { Ok(0) })
        }

        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn(
            &self,
            input: TurnInput,
            cancel: CancelSignal,
            sink: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async move {
                let name = format!("user:{}", input.text);
                self.turn(&input.session_id, name, cancel, sink).await
            })
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            self.resumes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }

        fn supports_agent_selection(&self) -> bool {
            !self.no_selection.load(Ordering::SeqCst)
        }

        fn select_agent(&self, id: &SessionId, agent: Option<&str>) -> Result<(), HostError> {
            self.select_calls.fetch_add(1, Ordering::SeqCst);
            if self.refuse_selection.load(Ordering::SeqCst) {
                return Err(HostError::Busy("scripted refusal".into()));
            }
            lock(&self.selected).insert(id.clone(), agent.map(str::to_owned));
            Ok(())
        }

        fn run_background_turn(
            &self,
            id: &SessionId,
            cancel: CancelSignal,
            sink: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            let id = id.clone();
            Box::pin(async move { self.turn(&id, "background".into(), cancel, sink).await })
        }

        fn has_background_results(&self, _: &SessionId) -> bool {
            self.results.load(Ordering::SeqCst)
        }

        fn has_running_agents(&self, _: &SessionId) -> bool {
            self.running_agents.load(Ordering::SeqCst)
        }

        fn own_head_since(&self, _: &SessionId, _: u64) -> Result<Option<u64>, HostError> {
            Ok(*lock(&self.own))
        }

        fn sessions_with_handoffs(&self) -> DriverFuture<'_, Vec<SessionId>> {
            self.searches.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(lock(&self.handoffs).clone()) })
        }

        fn watch_handoffs(
            &self,
            id: &SessionId,
            sink: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, ()> {
            lock(&self.watched).push(id.clone());
            Box::pin(async move {
                if self.results.load(Ordering::SeqCst) {
                    sink.emit(DriverEvent::BackgroundResultsReady);
                }
                Ok(())
            })
        }

        fn stop_all_agents(&self, _: &SessionId) -> usize {
            self.stops.fetch_add(1, Ordering::SeqCst);
            0
        }

        fn child_approval_waiting(&self, _: &SessionId, request: &ApprovalId) -> bool {
            lock(&self.waiters).contains(request)
        }

        fn resolve_child_approval(
            &self,
            _: &SessionId,
            request: &ApprovalId,
            decision: ReviewDecision,
            _: Option<&str>,
        ) -> bool {
            let taken = lock(&self.waiters).remove(request);
            if taken {
                lock(&self.answers).push((request.clone(), decision));
            }
            taken
        }
    }

    /// In-memory transcripts whose sessions can be forked, without items.
    struct Forkable(Arc<MemoryTranscripts>);

    impl TranscriptSource for Forkable {
        fn read_from(
            &self,
            session: &SessionId,
            from_sequence: u64,
            limit: usize,
        ) -> Result<Vec<TranscriptRecord>, HostError> {
            self.0.read_from(session, from_sequence, limit)
        }

        fn fork_prefix(&self, _: &SessionId, _: &str, _: u64) -> Result<Vec<TurnItem>, HostError> {
            Ok(Vec::new())
        }

        fn head(&self, session: &SessionId) -> Result<u64, HostError> {
            self.0.head(session)
        }
    }

    /// A profile without any session of its own.
    struct EmptyIndex(PathBuf);

    impl ProfileIndex for EmptyIndex {
        fn sessions_root(&self) -> &Path {
            &self.0
        }

        fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            Ok(ProjectPage {
                projects: Vec::new(),
                next_cursor: None,
            })
        }

        fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            Ok(ProfilePage {
                rows: Vec::new(),
                next_cursor: None,
            })
        }

        fn row(&self, _: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            Ok(None)
        }

        fn newest(&self, _: usize) -> Result<Vec<ProfileRow>, HostError> {
            Ok(Vec::new())
        }

        fn resolve_project(&self, _: &str) -> Result<Option<ResolvedProject>, HostError> {
            Ok(None)
        }

        fn workdir(&self, _: &SessionId) -> Result<Option<PathBuf>, HostError> {
            Ok(None)
        }
    }

    fn definition(name: &str, role: &str, active: bool) -> AgentDefinition {
        AgentDefinition {
            name: name.into(),
            role: role.into(),
            description: None,
            model: None,
            source: "builtin".into(),
            read_only: false,
            active,
        }
    }

    fn request(lifetime: SignedDuration) -> Result<ApprovalRequest, HostError> {
        let now = jiff::Timestamp::now();
        Ok(ApprovalRequest {
            id: ApprovalId::new(),
            work_id: WorkId::new(),
            kind: ApprovalKind::Exec {
                turn_id: TurnId::new(),
                command: vec!["true".into()],
                cwd: "/".into(),
                reasoning: None,
            },
            summary: "run true".into(),
            risk: RiskLevel::Low,
            requested_at: now,
            timeout_at: now
                .checked_add(lifetime)
                .map_err(|error| HostError::Protocol(error.to_string()))?,
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        })
    }

    struct Fixture {
        state: tempfile::TempDir,
        profile: tempfile::TempDir,
        tenant: TenantId,
        library: Arc<Mutex<Vec<AgentDefinition>>>,
        driver: Arc<Scripted>,
        host: SessionHost,
    }

    fn open(
        state: &Path,
        profile: &Path,
        tenant: &TenantId,
        library: &Arc<Mutex<Vec<AgentDefinition>>>,
        driver: &Arc<Scripted>,
    ) -> TestResult<SessionHost> {
        let host = SessionHost::open_with_profile(
            HostConfig::new(state.to_path_buf()),
            Arc::clone(driver) as Arc<dyn TurnDriver>,
            Arc::new(Forkable(Arc::clone(&driver.transcripts))),
            Arc::clone(&driver.approvals) as Arc<dyn ApprovalBackend>,
            ToolHost::disabled(),
            ProfileShare {
                settings: ShareSettings {
                    mode: ShareMode::Continue,
                    tenant: tenant.clone(),
                    legacy_rows: 100,
                    listener_tier: PermissionTier::Operator,
                },
                index: Arc::new(EmptyIndex(profile.to_path_buf())),
            },
        )?;
        let library = Arc::clone(library);
        host.install_overview(Arc::new(Overview::new(
            None,
            Some(Arc::new(move || lock(&library).clone())),
        )))?;
        Ok(host)
    }

    fn fixture() -> TestResult<Fixture> {
        let state = tempfile::tempdir()?;
        let profile = tempfile::tempdir()?;
        let tenant = TenantId::try_from_str("tenant-a")?;
        let library = Arc::new(Mutex::new(vec![
            definition("coder", "worker", false),
            definition("lead", "root-orchestrator", false),
        ]));
        let driver = Arc::new(Scripted::default());
        let host = open(state.path(), profile.path(), &tenant, &library, &driver)?;
        Ok(Fixture {
            state,
            profile,
            tenant,
            library,
            driver,
            host,
        })
    }

    async fn hello(connection: &HostConnection, names: &[&str]) -> TestResult<bool> {
        let ack = connection
            .hello(HelloParams {
                client_label: "agent test".into(),
                wire_minor: MANAGE_WIRE_MINOR,
                features: names.iter().map(|name| (*name).to_owned()).collect(),
                requested_caps: None,
            })
            .await?;
        Ok(ack
            .features
            .iter()
            .any(|name| name == features::AGENT_SELECT_V1))
    }

    const BOTH: &[&str] = &[features::OVERVIEW, features::AGENT_SELECT_V1];

    async fn connect(host: &SessionHost, identity: ClientIdentity) -> TestResult<HostConnection> {
        let connection = host.connect(identity)?;
        hello(&connection, BOTH).await?;
        Ok(connection)
    }

    fn operator() -> ClientIdentity {
        local(1, PermissionTier::Operator)
    }

    async fn choose(
        connection: &HostConnection,
        id: &SessionId,
        agent: Option<&str>,
    ) -> Result<CommandRunResult, PortError> {
        connection
            .agents_select(AgentSelectParams {
                session_id: id.clone(),
                agent: agent.map(str::to_owned),
                client_msg_id: "choice".into(),
            })
            .await
    }

    async fn drained(stream: &mut Box<dyn FrameSource>) -> TestResult<Vec<SessionFrame>> {
        let mut frames = Vec::new();
        while let Ok(next) = tokio::time::timeout(Duration::from_millis(50), stream.next()).await {
            let Some(envelope) = next? else { break };
            frames.push(envelope.frame);
        }
        Ok(frames)
    }

    fn asked(frames: &[SessionFrame]) -> HashSet<ApprovalId> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                SessionFrame::ApprovalRequested(request) => Some(request.id.clone()),
                _ => None,
            })
            .collect()
    }

    fn resolved_by(frames: &[SessionFrame], id: &ApprovalId) -> Vec<String> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                SessionFrame::ApprovalResolved { request_id, by, .. } if request_id == id => {
                    Some(by.clone())
                }
                _ => None,
            })
            .collect()
    }

    impl Fixture {
        /// The same files under a new host and a new driver.
        fn restarted(self) -> TestResult<Self> {
            let Self {
                state,
                profile,
                tenant,
                library,
                host,
                ..
            } = self;
            drop(host);
            let driver = Arc::new(Scripted::default());
            let host = open(state.path(), profile.path(), &tenant, &library, &driver)?;
            Ok(Self {
                state,
                profile,
                tenant,
                library,
                driver,
                host,
            })
        }

        /// The search for earlier results has nothing to do any more.
        async fn searched(&self) -> TestResult {
            for _ in 0..400 {
                let busy = {
                    let search = lock(&self.host.inner.handoffs);
                    search.running || search.retry
                };
                if !busy {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err("the search never ended".into())
        }

        fn watched(&self) -> Vec<SessionId> {
            lock(&self.driver.watched).clone()
        }

        fn still_waiting(&self) -> Vec<SessionId> {
            lock(&self.host.inner.handoffs).waiting.clone()
        }

        fn set_state(&self, id: &SessionId, state: HostedState) -> TestResult {
            self.host.inner.slot(id)?.lock()?.record.state = state;
            Ok(())
        }

        /// The owner's connection and a new session of theirs.
        async fn session(&self) -> TestResult<(HostConnection, SessionId)> {
            let connection = connect(&self.host, operator()).await?;
            let id = connection.create(CreateParams::default()).await?.session_id;
            Ok((connection, id))
        }

        fn read<T>(&self, id: &SessionId, read: impl FnOnce(&SlotState) -> T) -> TestResult<T> {
            let slot = self.host.inner.slot(id)?;
            let state = slot.lock()?;
            Ok(read(&state))
        }

        fn stored(&self, id: &SessionId) -> TestResult<Option<String>> {
            let record = self.host.inner.records.load(id)?;
            Ok(record.ok_or("record missing")?.agent)
        }

        async fn until(&self, id: &SessionId, reached: impl Fn(&SlotState) -> bool) -> TestResult {
            for _ in 0..400 {
                if self.read(id, &reached)? {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err("the session never got there".into())
        }

        async fn until_turns(&self, expected: &[&str]) -> TestResult {
            for _ in 0..400 {
                if self.driver.turns() == expected {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(format!("turns: {:?}", self.driver.turns()).into())
        }

        async fn settled(&self, id: &SessionId) -> TestResult {
            self.until(id, |state| {
                !state.arbiter.is_running()
                    && state.arbiter.depth() == 0
                    && !state.background_ready
                    && state.lease.is_none()
                    && state.record.state == HostedState::Idle
            })
            .await
        }

        fn emit(&self, id: &SessionId, event: DriverEvent) -> TestResult {
            SlotSink {
                host: Arc::downgrade(&self.host.inner),
                slot: self.host.inner.slot(id)?,
                rewrite_receipt: None,
            }
            .emit(event);
            Ok(())
        }

        fn results_ready(&self, id: &SessionId) -> TestResult {
            self.driver.results.store(true, Ordering::SeqCst);
            self.emit(id, DriverEvent::BackgroundResultsReady)
        }

        /// A child agent of `id` asks and waits.
        fn ask(&self, id: &SessionId, lifetime: SignedDuration) -> TestResult<ApprovalId> {
            let request = request(lifetime)?;
            let request_id = request.id.clone();
            self.driver.approvals.issue(id, request.clone())?;
            lock(&self.driver.waiters).insert(request_id.clone());
            self.emit(id, DriverEvent::ChildApprovalRequested(request))?;
            Ok(request_id)
        }

        /// The child agent stops waiting without an answer.
        fn give_up(&self, id: &SessionId, request: &ApprovalId) -> TestResult {
            lock(&self.driver.waiters).remove(request);
            self.emit(
                id,
                DriverEvent::ChildApprovalClosed {
                    request: request.clone(),
                },
            )
        }

        fn message(&self, id: &SessionId, text: &str) -> TestResult<SubmitParams> {
            Ok(SubmitParams {
                files: Vec::new(),
                session_id: id.clone(),
                text: text.into(),
                expect_head: self.read(id, SlotState::head_cursor)?,
                client_msg_id: format!("msg-{text}"),
                force: false,
                images: Vec::new(),
                rewind_before: None,
            })
        }

        async fn attach(
            &self,
            connection: &HostConnection,
            id: &SessionId,
        ) -> TestResult<Box<dyn FrameSource>> {
            let (_, stream) = connection
                .attach(AttachParams {
                    session_id: id.clone(),
                    from: None,
                    profile: StreamProfile::Full,
                    tail_items: 200,
                })
                .await?;
            Ok(stream)
        }
    }

    fn respond(request: &ApprovalId, decision: ReviewDecision) -> ApprovalRespondParams {
        ApprovalRespondParams {
            request_id: request.clone(),
            decision,
            reason: None,
        }
    }

    // -- choice ---------------------------------------------------------

    #[test]
    fn startable_puts_the_active_agent_first_and_leaves_other_roles_out() {
        let library = [
            definition("w-b", "worker", false),
            definition("w-a", "worker", false),
            definition("steward", "agent-steward", true),
            definition("sub", "child-orchestrator", true),
            definition("root", "root-orchestrator", false),
            definition("uia", "user-interface", false),
            definition("root", "worker", false),
        ];
        assert_eq!(startable(&library), ["sub", "root", "w-a", "w-b"]);
    }

    #[tokio::test]
    async fn the_feature_needs_overview_driver_support_steer_and_a_human() -> TestResult {
        let fx = fixture()?;
        let full = fx.host.connect(operator())?;
        assert!(hello(&full, BOTH).await?);
        let alone = fx.host.connect(operator())?;
        assert!(!hello(&alone, &[features::AGENT_SELECT_V1]).await?);
        let silent = fx.host.connect(operator())?;
        assert!(!hello(&silent, &[features::OVERVIEW]).await?);
        let observer = fx.host.connect(local(1, PermissionTier::Observer))?;
        assert!(!hello(&observer, BOTH).await?);
        let mut agent = fx.host.connect(operator())?;
        let principal = uia(1, &[]);
        agent.identity.agent = principal.agent;
        agent.identity.caps = principal.caps;
        assert!(!hello(&agent, BOTH).await?);

        // A client without the feature sees nothing new and cannot choose.
        let list = silent.agents_list(AgentsListParams {}).await?;
        assert_eq!(list.library.len(), 2);
        assert!(list.startable.is_empty() && list.selected.is_empty());
        let id = full.create(CreateParams::default()).await?.session_id;
        assert!(matches!(
            choose(&silent, &id, Some("lead")).await,
            Err(PortError::Denied(_))
        ));

        fx.driver.no_selection.store(true, Ordering::SeqCst);
        let unsupported = fx.host.connect(operator())?;
        assert!(!hello(&unsupported, BOTH).await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_choice_is_stored_listed_and_repeated_without_effect() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let result = choose(&owner, &id, Some("lead")).await?;
        assert!(result.ok);
        assert_eq!(result.effect, CommandEffect::Staged);
        assert_eq!(fx.stored(&id)?.as_deref(), Some("lead"));
        let list = owner.agents_list(AgentsListParams {}).await?;
        assert_eq!(list.startable, ["lead", "coder"]);
        assert_eq!(
            list.selected,
            [SelectedAgent {
                session_id: id.clone(),
                agent: "lead".into(),
            }]
        );

        let calls = fx.driver.select_calls.load(Ordering::SeqCst);
        assert!(choose(&owner, &id, Some("lead")).await?.ok);
        assert_eq!(fx.driver.select_calls.load(Ordering::SeqCst), calls);

        assert!(choose(&owner, &id, None).await?.ok);
        assert_eq!(fx.stored(&id)?, None);
        assert_eq!(lock(&fx.driver.selected).get(&id), Some(&None));
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_agent_and_a_busy_session_are_refused() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let unknown = choose(&owner, &id, Some("nobody")).await?;
        assert_eq!(
            unknown.reason_code.as_deref(),
            Some(refusal_codes::OP_FAILED)
        );
        assert!(matches!(
            choose(&owner, &id, Some("")).await,
            Err(PortError::Protocol(_))
        ));

        let busy = |result: &CommandRunResult| {
            !result.ok && result.reason_code.as_deref() == Some(refusal_codes::NOT_AVAILABLE)
        };
        fx.driver.running_agents.store(true, Ordering::SeqCst);
        assert!(busy(&choose(&owner, &id, Some("lead")).await?));
        fx.driver.running_agents.store(false, Ordering::SeqCst);

        fx.driver.hold.store(true, Ordering::SeqCst);
        owner.submit(fx.message(&id, "hi")?).await?;
        fx.until_turns(&["user:hi"]).await?;
        assert!(busy(&choose(&owner, &id, Some("lead")).await?));
        fx.driver.release.notify_one();
        fx.settled(&id).await?;
        assert_eq!(fx.stored(&id)?, None);
        assert!(choose(&owner, &id, Some("lead")).await?.ok);

        owner.close(id.clone()).await?;
        assert!(busy(&choose(&owner, &id, None).await?));
        Ok(())
    }

    #[tokio::test]
    async fn only_admitted_callers_choose() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        assert!(choose(&owner, &id, Some("lead")).await?.ok);

        let foreign = connect(&fx.host, scoped(2, PermissionTier::Owner, &fx.tenant)).await?;
        assert!(matches!(
            choose(&foreign, &id, None).await,
            Err(PortError::NotFound)
        ));
        let list = foreign.agents_list(AgentsListParams {}).await?;
        assert!(list.selected.is_empty() && !list.startable.is_empty());

        let observer = connect(&fx.host, local(1, PermissionTier::Observer)).await?;
        assert!(choose(&observer, &id, None).await.is_err());
        // Someone else's session needs `control`.
        let other = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
        assert!(matches!(
            choose(&other, &id, None).await,
            Err(PortError::Denied(_))
        ));
        assert_eq!(fx.stored(&id)?.as_deref(), Some("lead"));
        let maintainer = connect(&fx.host, local(2, PermissionTier::Maintainer)).await?;
        assert!(choose(&maintainer, &id, None).await?.ok);
        Ok(())
    }

    #[tokio::test]
    async fn a_driver_refusal_keeps_the_earlier_choice() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        assert!(choose(&owner, &id, Some("coder")).await?.ok);
        fx.driver.refuse_selection.store(true, Ordering::SeqCst);
        let refused = choose(&owner, &id, Some("lead")).await?;
        assert_eq!(
            refused.reason_code.as_deref(),
            Some(refusal_codes::OP_FAILED)
        );
        assert_eq!(fx.stored(&id)?.as_deref(), Some("coder"));
        let kept = fx.read(&id, |state| state.record.agent.clone())?;
        assert_eq!(kept.as_deref(), Some("coder"));
        Ok(())
    }

    #[tokio::test]
    async fn the_choice_survives_a_restart_and_a_fork() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        assert!(choose(&owner, &id, Some("lead")).await?.ok);
        let fork = owner
            .create(CreateParams {
                fork_from: Some(ForkFrom {
                    session_id: id.clone(),
                    before_item: "item-1".into(),
                    displayed: None,
                }),
                ..CreateParams::default()
            })
            .await?
            .session_id;
        assert_eq!(fx.stored(&fork)?.as_deref(), Some("lead"));
        assert_eq!(
            lock(&fx.driver.selected).get(&fork),
            Some(&Some("lead".to_owned()))
        );
        drop(owner);

        let Fixture {
            state,
            profile,
            tenant,
            library,
            host,
            ..
        } = fx;
        drop(host);
        let driver = Arc::new(Scripted::default());
        let host = open(state.path(), profile.path(), &tenant, &library, &driver)?;
        let fx = Fixture {
            state,
            profile,
            tenant,
            library,
            driver,
            host,
        };
        let owner = connect(&fx.host, operator()).await?;
        owner.submit(fx.message(&id, "hi")?).await?;
        fx.until_turns(&["user:hi"]).await?;
        assert_eq!(
            lock(&fx.driver.selected).get(&id),
            Some(&Some("lead".to_owned()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_agent_fails_the_turn_and_never_becomes_the_default() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        assert!(choose(&owner, &id, Some("lead")).await?.ok);
        lock(&fx.library).retain(|entry| entry.name != "lead");
        let mut stream = fx.attach(&owner, &id).await?;
        owner.submit(fx.message(&id, "hi")?).await?;
        fx.settled(&id).await?;
        assert!(fx.driver.turns().is_empty());
        assert!(drained(&mut stream).await?.iter().any(|frame| matches!(
            frame,
            SessionFrame::Session(SessionEvent::SessionError { message, .. })
                if message.contains("lead") && message.contains("nicht mehr vorhanden")
        )));
        // The way out is another choice.
        assert!(choose(&owner, &id, Some("coder")).await?.ok);
        owner.submit(fx.message(&id, "again")?).await?;
        fx.until_turns(&["user:again"]).await
    }

    // -- approvals of child agents ----------------------------------------

    #[tokio::test]
    async fn child_approvals_are_shown_and_answered_once_each() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let mut live = fx.attach(&owner, &id).await?;
        let first = fx.ask(&id, SignedDuration::from_mins(5))?;
        let second = fx.ask(&id, SignedDuration::from_mins(5))?;
        let both: HashSet<_> = [first.clone(), second.clone()].into();
        assert_eq!(asked(&drained(&mut live).await?), both);
        assert!(fx.read(&id, |state| !state.parked
            && state.driver_approval.is_none())?);

        let other = connect(&fx.host, operator()).await?;
        let mut replay = fx.attach(&other, &id).await?;
        assert_eq!(asked(&drained(&mut replay).await?), both);

        let approve = respond(&first, ReviewDecision::Approved);
        assert_eq!(
            owner.respond(approve.clone()).await?,
            RespondResult::Resolved
        );
        assert!(matches!(
            other.respond(approve).await?,
            RespondResult::AlreadyResolved { .. }
        ));
        // The late report of the finished wait changes nothing.
        fx.give_up(&id, &first)?;
        assert_eq!(resolved_by(&drained(&mut live).await?, &first).len(), 1);

        let reject = respond(&second, ReviewDecision::Rejected);
        assert_eq!(other.respond(reject).await?, RespondResult::Resolved);
        assert_eq!(
            *lock(&fx.driver.answers),
            [
                (first, ReviewDecision::Approved),
                (second, ReviewDecision::Rejected),
            ]
        );
        assert_eq!(fx.driver.resumes.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn an_ended_child_makes_late_answers_expired() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let mut live = fx.attach(&owner, &id).await?;
        let ended = fx.ask(&id, SignedDuration::from_mins(5))?;
        fx.give_up(&id, &ended)?;
        assert_eq!(resolved_by(&drained(&mut live).await?, &ended), [ENDED]);
        assert_eq!(
            owner
                .respond(respond(&ended, ReviewDecision::Approved))
                .await?,
            RespondResult::Expired
        );
        // Not recorded before its time, but no longer offered.
        assert_eq!(fx.driver.approvals.pending(&id)?.len(), 1);
        let mut replay = fx.attach(&owner, &id).await?;
        assert!(asked(&drained(&mut replay).await?).is_empty());

        let overdue = fx.ask(&id, SignedDuration::ZERO)?;
        fx.give_up(&id, &overdue)?;
        assert_eq!(
            resolved_by(&drained(&mut replay).await?, &overdue),
            [TIMED_OUT]
        );
        fx.until(&id, |state| !is_child_approval(state, &overdue))
            .await?;
        assert_eq!(
            owner
                .respond(respond(&overdue, ReviewDecision::Approved))
                .await?,
            RespondResult::Expired
        );
        assert!(lock(&fx.driver.answers).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_child_answer_does_not_resume_the_parked_root() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        *lock(&fx.driver.fate) = Some(Fate::Park);
        owner.submit(fx.message(&id, "hi")?).await?;
        fx.until(&id, |state| state.parked).await?;
        let root = fx
            .read(&id, |state| state.driver_approval.clone())?
            .ok_or("root approval missing")?
            .id;
        let child = fx.ask(&id, SignedDuration::from_mins(5))?;
        let mut stream = fx.attach(&owner, &id).await?;
        let both: HashSet<_> = [root.clone(), child.clone()].into();
        assert_eq!(asked(&drained(&mut stream).await?), both);

        assert_eq!(
            owner
                .respond(respond(&child, ReviewDecision::Approved))
                .await?,
            RespondResult::Resolved
        );
        assert!(fx.read(&id, |state| state.parked
            && state.approval_deadline.is_some())?);
        assert_eq!(fx.driver.resumes.load(Ordering::SeqCst), 0);
        assert_eq!(
            owner
                .respond(respond(&root, ReviewDecision::Approved))
                .await?,
            RespondResult::Resolved
        );
        fx.settled(&id).await?;
        assert_eq!(fx.driver.resumes.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_resume_does_not_strand_what_waited_for_it() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        assert!(choose(&owner, &id, Some("lead")).await?.ok);
        *lock(&fx.driver.fate) = Some(Fate::Park);
        owner.submit(fx.message(&id, "hi")?).await?;
        fx.until(&id, |state| state.parked).await?;
        let root = fx
            .read(&id, |state| state.driver_approval.clone())?
            .ok_or("root approval missing")?
            .id;
        assert_eq!(
            owner.submit(fx.message(&id, "later")?).await?,
            SubmitResult::Accepted { position: 1 }
        );
        fx.results_ready(&id)?;
        assert!(fx.read(&id, |state| state.background_ready)?);

        lock(&fx.library).retain(|entry| entry.name != "lead");
        assert_eq!(
            owner
                .respond(respond(&root, ReviewDecision::Approved))
                .await?,
            RespondResult::Resolved
        );
        // Each of them fails visibly for the missing agent; nothing stays behind.
        fx.settled(&id).await?;
        assert_eq!(fx.driver.resumes.load(Ordering::SeqCst), 0);
        assert_eq!(fx.driver.turns(), ["user:hi"]);
        Ok(())
    }

    // -- background turn ----------------------------------------------------

    #[tokio::test]
    async fn waiting_results_start_exactly_one_turn() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let mut stream = fx.attach(&owner, &id).await?;
        fx.results_ready(&id)?;
        fx.emit(&id, DriverEvent::BackgroundResultsReady)?;
        fx.until_turns(&["background"]).await?;
        fx.settled(&id).await?;
        let frames = drained(&mut stream).await?;
        let ends = frames
            .iter()
            .filter(|frame| matches!(frame, SessionFrame::Turn(TurnEvent::TurnCompleted { .. })))
            .count();
        assert_eq!(ends, 1);
        assert!(frames.iter().any(|f| matches!(f, SessionFrame::Heartbeat)));
        assert_eq!(fx.driver.turns(), ["background"]);
        assert_eq!(fx.read(&id, |state| state.background_base)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_user_turn_goes_first_and_delivers_the_results() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        fx.driver.hold.store(true, Ordering::SeqCst);
        owner.submit(fx.message(&id, "hi")?).await?;
        fx.until_turns(&["user:hi"]).await?;
        fx.results_ready(&id)?;
        assert!(fx.read(&id, |state| state.background_ready)?);
        fx.driver.release.notify_one();
        fx.settled(&id).await?;
        assert_eq!(fx.driver.turns(), ["user:hi"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_message_written_before_the_background_turn_is_queued() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let message = fx.message(&id, "hi")?;
        fx.driver.hold.store(true, Ordering::SeqCst);
        fx.results_ready(&id)?;
        fx.until_turns(&["background"]).await?;
        fx.until(&id, |state| {
            state.durable_head > message.expect_head.durable
        })
        .await?;
        assert_eq!(
            owner.submit(message).await?,
            SubmitResult::Accepted { position: 1 }
        );
        fx.driver.hold.store(false, Ordering::SeqCst);
        fx.driver.release.notify_one();
        fx.until_turns(&["background", "user:hi"]).await?;
        fx.settled(&id).await
    }

    #[tokio::test]
    async fn a_failed_or_broken_background_turn_is_not_repeated() -> TestResult {
        for fate in [Fate::Fail, Fate::Panic] {
            let fx = fixture()?;
            let (owner, id) = fx.session().await?;
            let mut stream = fx.attach(&owner, &id).await?;
            *lock(&fx.driver.fate) = Some(fate);
            fx.results_ready(&id)?;
            fx.until_turns(&["background"]).await?;
            fx.settled(&id).await?;
            let frames = drained(&mut stream).await?;
            assert!(frames.iter().any(|frame| matches!(
                frame,
                SessionFrame::Session(SessionEvent::SessionError { .. })
            )));
            assert!(
                frames
                    .iter()
                    .any(|frame| matches!(frame, SessionFrame::Turn(TurnEvent::TurnFailed { .. })))
            );
            tokio::time::sleep(BACKGROUND_RETRY * 2).await;
            assert_eq!(fx.driver.turns(), ["background"]);
            // Only new results start another.
            fx.results_ready(&id)?;
            fx.until_turns(&["background", "background"]).await?;
            fx.settled(&id).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_lease_held_elsewhere_delays_the_turn_without_an_error() -> TestResult {
        use std::io::Write as _;

        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let mut stream = fx.attach(&owner, &id).await?;
        // flock is per open file description, so this acts like another process.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(harw_session_store::lease_path(fx.profile.path(), &id)?)?;
        fs4::FileExt::try_lock(&file).map_err(|_| "lease already locked")?;
        file.write_all(br#"{"holder":"tui","pid":4242,"since":"2026-11-22T10:00:00Z"}"#)?;

        fx.results_ready(&id)?;
        fx.until(&id, |state| state.background_retry).await?;
        assert!(fx.driver.turns().is_empty());
        assert!(fx.read(&id, |state| state.record.state == HostedState::Idle)?);
        assert!(!drained(&mut stream).await?.iter().any(|frame| matches!(
            frame,
            SessionFrame::Session(SessionEvent::SessionError { .. })
        )));
        drop(file);
        fx.until_turns(&["background"]).await?;
        fx.settled(&id).await
    }

    #[tokio::test]
    async fn records_about_agents_do_not_make_a_queued_message_stale() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        let message = fx.message(&id, "hi")?;
        // A turn ended, then a child agent reported its state.
        fx.host.inner.slot(&id)?.lock()?.driver_head = Some(0);
        fx.driver.transcripts.append(TranscriptRecord::new(
            id.clone(),
            ThreadRef::from_str("root"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Lifecycle,
            serde_json::Value::Null,
        ));
        *lock(&fx.driver.own) = Some(1);

        fx.driver.hold.store(true, Ordering::SeqCst);
        fx.results_ready(&id)?;
        fx.until_turns(&["background"]).await?;
        fx.until(&id, |state| state.durable_head == 2).await?;
        assert_eq!(fx.read(&id, |state| state.background_base)?, Some(0));
        assert_eq!(
            owner.submit(message).await?,
            SubmitResult::Accepted { position: 1 }
        );
        fx.driver.hold.store(false, Ordering::SeqCst);
        fx.driver.release.notify_one();
        fx.until_turns(&["background", "user:hi"]).await?;
        fx.settled(&id).await
    }

    // -- results from before a restart --------------------------------------

    #[tokio::test]
    async fn a_restarted_host_opens_a_waiting_session_once() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        drop(owner);
        let fx = fx.restarted()?;
        let _owner = connect(&fx.host, operator()).await?;
        *lock(&fx.driver.handoffs) = vec![id.clone()];
        fx.driver.results.store(true, Ordering::SeqCst);
        assert_eq!(fx.driver.searches.load(Ordering::SeqCst), 0);

        fx.host.resume_handoffs();
        fx.host.resume_handoffs();
        fx.until_turns(&["background"]).await?;
        fx.settled(&id).await?;
        fx.searched().await?;
        connect(&fx.host, operator()).await?;
        fx.searched().await?;
        assert_eq!(fx.watched(), [id]);
        assert_eq!(fx.driver.searches.load(Ordering::SeqCst), 1);
        assert_eq!(fx.driver.turns(), ["background"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_session_without_a_record_never_gets_one_from_the_ledger() -> TestResult {
        let fx = fixture()?;
        let unknown = SessionId::new();
        *lock(&fx.driver.handoffs) = vec![unknown.clone()];
        fx.host.resume_handoffs();
        fx.searched().await?;
        assert_eq!(fx.driver.searches.load(Ordering::SeqCst), 1);
        assert!(fx.host.inner.records.load(&unknown)?.is_none());
        assert!(fx.host.inner.loaded_slot(&unknown).is_none());
        assert!(fx.watched().is_empty() && fx.still_waiting().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn closed_interrupted_held_and_drained_sessions_are_not_opened() -> TestResult {
        let fx = fixture()?;
        let (owner, closed) = fx.session().await?;
        owner.close(closed.clone()).await?;
        let create = || owner.create(CreateParams::default());
        let interrupted = create().await?.session_id;
        fx.set_state(&interrupted, HostedState::Interrupted)?;
        let used = create().await?.session_id;
        fx.host.inner.slot(&used)?.lock()?.driver_head = Some(0);
        let held = create().await?.session_id;
        // flock is per open file description, so this acts like another process.
        let lease = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(harw_session_store::lease_path(fx.profile.path(), &held)?)?;
        fs4::FileExt::try_lock(&lease).map_err(|_| "lease already locked")?;
        *lock(&fx.driver.handoffs) = vec![closed, interrupted, used, held.clone()];

        fx.host.resume_handoffs();
        fx.searched().await?;
        assert!(fx.watched().is_empty());
        assert_eq!(fx.still_waiting(), [held.clone()]);

        drop(lease);
        connect(&fx.host, operator()).await?;
        fx.searched().await?;
        assert_eq!(fx.watched(), [held.clone()]);
        // A foreign record is noticed by the first turn of the opened core.
        assert_eq!(fx.read(&held, |state| state.driver_head)?, Some(0));

        let fx = fixture()?;
        let (_owner, id) = fx.session().await?;
        *lock(&fx.driver.handoffs) = vec![id];
        fx.host.drain(100);
        fx.host.resume_handoffs();
        fx.searched().await?;
        assert!(fx.watched().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_session_continues_once_after_the_hello_of_its_creator() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        drop(owner);
        let fx = fx.restarted()?;
        *lock(&fx.driver.handoffs) = vec![id.clone()];
        fx.driver.results.store(true, Ordering::SeqCst);
        fx.host.resume_handoffs();
        fx.searched().await?;
        assert!(fx.watched().is_empty());
        assert_eq!(fx.still_waiting(), [id.clone()]);

        let _other = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
        fx.searched().await?;
        assert!(fx.watched().is_empty(), "nobody else can admit it");

        let _owner = connect(&fx.host, operator()).await?;
        fx.until_turns(&["background"]).await?;
        fx.settled(&id).await?;
        let _again = connect(&fx.host, operator()).await?;
        fx.searched().await?;
        assert_eq!(fx.watched(), [id]);
        assert_eq!(fx.driver.turns(), ["background"]);
        assert_eq!(fx.driver.searches.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn resuming_a_session_looks_only_at_that_one() -> TestResult {
        let fx = fixture()?;
        let (owner, first) = fx.session().await?;
        let second = owner.create(CreateParams::default()).await?.session_id;
        let plain = owner.create(CreateParams::default()).await?.session_id;
        for id in [&first, &second, &plain] {
            fx.set_state(id, HostedState::Interrupted)?;
        }
        *lock(&fx.driver.handoffs) = vec![first.clone(), second];
        fx.host.resume_handoffs();
        fx.searched().await?;
        assert!(fx.watched().is_empty() && fx.still_waiting().is_empty());

        // One without earlier results is not opened.
        for id in [&plain, &first, &first] {
            owner.resume(id.clone()).await?;
            fx.searched().await?;
        }
        assert_eq!(fx.watched(), [first]);
        Ok(())
    }

    #[test]
    fn without_a_runtime_the_search_waits_for_the_next_hello() -> TestResult {
        let fx = fixture()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (_owner, id) = runtime.block_on(fx.session())?;
        *lock(&fx.driver.handoffs) = vec![id.clone()];
        fx.host.resume_handoffs();
        assert_eq!(fx.driver.searches.load(Ordering::SeqCst), 0);
        runtime.block_on(async {
            connect(&fx.host, operator()).await?;
            fx.searched().await
        })?;
        assert_eq!(fx.watched(), [id]);
        Ok(())
    }

    // -- stop ---------------------------------------------------------------

    #[tokio::test]
    async fn an_interrupt_ends_the_turn_but_not_the_agents() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        fx.driver.hold.store(true, Ordering::SeqCst);
        fx.results_ready(&id)?;
        fx.until_turns(&["background"]).await?;
        owner
            .interrupt(InterruptParams {
                session_id: id.clone(),
                turn_id: None,
            })
            .await?;
        fx.settled(&id).await?;
        assert_eq!(fx.driver.turns(), ["background"]);
        assert_eq!(fx.driver.stops.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn close_drain_and_revoke_stop_the_agents_of_an_idle_session() -> TestResult {
        let fx = fixture()?;
        let (owner, id) = fx.session().await?;
        owner.close(id.clone()).await?;
        assert_eq!(fx.driver.stops.load(Ordering::SeqCst), 1);
        fx.results_ready(&id)?;
        assert!(!fx.read(&id, |state| state.background_ready)?);

        let fx = fixture()?;
        let (_owner, _) = fx.session().await?;
        fx.host.inner.drain(10);
        assert!(fx.driver.stops.load(Ordering::SeqCst) >= 1);

        let fx = fixture()?;
        let (owner, _) = fx.session().await?;
        fx.host.inner.revoke_connection(owner.identity.connection);
        assert_eq!(fx.driver.stops.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
