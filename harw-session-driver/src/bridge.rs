//! The `TurnDriver` bridge over `harw-core` (S03).
//!
//! # Shape
//! ```text
//! SessionHost --TurnDriver--> CoreTurnDriver --CoreRuntime--> HarwCoreRuntime --> harw-core
//!                               |  events -> EventSink          (AgentSession, run_turn_durable,
//!                               |  cancel -> CancelToken         resume_after_approval)
//!                               |  approvals <-> ApprovalStore
//! ```
//!
//! [`CoreTurnDriver`] owns everything the host contract needs (event
//! mapping, cancel, outcome mapping, the approval round trip);
//! [`CoreRuntime`] is the narrow port to the core, so tests drive the driver
//! with a scripted fake core and production plugs in [`HarwCoreRuntime`].
//!
//! # Approvals
//! The host resolves an approval in its `ApprovalBackend` (first writer wins)
//! *before* it calls [`TurnDriver::resume_after_approval`]. The core's
//! `resume_after_approval_durable` would try to consume the request a second
//! time and fail with `ApprovalAlreadyResolved`, so the driver instead reads
//! the durable resolution record and resumes through the non-consuming
//! `resume_after_approval` entry point. That entry point does not record
//! approvals the resumed turn parks on again; the driver therefore issues the
//! missing durable record itself whenever a leg parks.
//!
//! When the core attributes the ask to the DoD taint of the turn (PL-100
//! decision O1), the parked request's `summary` carries that reason; the
//! wire shape of `ApprovalRequest` is unchanged. Surfaces that render
//! `summary` show the reason; `harw_session_client::describe` keeps it, and the
//! remote SDK passes it on as the reason.
//!
//! What the parked tool says about its call
//! ([`CoreRuntime::approval_question`]) follows from the second line of
//! `summary` on. It is asked for once, when the request is first saved, and
//! never while the session is locked.
//!
//! # Settings
//! [`HarwCoreRuntime`] records an operator's model, mode or effort selection
//! and applies it at the start of the next `run_turn`, never to a running or
//! parked turn. An idle selection writes nothing: only the holder of the turn
//! may append to the transcript. Selections outlive the cached session, so a
//! rehydration before that turn does not lose them.
//!
//! - The mode is part of the durable session state. It is written when it
//!   differs from the last durable one: before the turn, or after it when the
//!   transcript has no user message yet or the turn rewrites the transcript.
//!   If it is still not durable when the turn is over, the selection is
//!   recorded again for the next turn.
//! - Model and effort are **not** part of the durable snapshot. They hold for
//!   the life of the process and fall back to the factory's values after a
//!   restart.
//! - The user's limits are held the same way; the host keeps them durable and
//!   hands them in again. They only narrow what the factory set, and hold from
//!   the next turn on.
//!
//! [`CoreRuntime::session_limits`] answers from its own table and never waits
//! for a running turn.
//!
//! # Titles
//! A factory may hand in a [`TitleJob`]. [`HarwCoreRuntime`] calls it at most
//! once per core: after the first completed turn of a chat that began with a
//! person's message ([`CoreRuntime::note_prompt_origin`]). A core of a chat
//! that already has messages never calls it. The job runs on its own; no turn
//! waits for it.
//!
//! # Child agents
//! Only the core that is published for a session records its spawner, gets the
//! approval broker and the result watcher, and opens the recovery of its child
//! jobs. A core that lost the race or failed the last check does none of this.
//!
//! Every way of dropping a published core goes through
//! `HarwCoreRuntime::retire`: it stops the child agents, refuses what they wait
//! for and keeps their finished results for the next turn.
//!
//! A result that no core delivered is found again in the job ledger (see
//! `handoffs`). The transcript decides whether it was delivered: `run_turn`
//! compares every carried result with it once more, under the slot.
//!
//! Lock order: admissions, slots, then one of the other tables. Those are leaf
//! locks. The synchronous methods run under the host's slot lock, which the
//! sinks take too, so they never emit.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use harw_core::cancel::{CancelReason, CancelToken};
use harw_core::child_controller::RootOrderLimits;
use harw_core::dod_taint::pending_ask_reason;
use harw_core::mode::InteractionMode;
use harw_core::model::ModelRetryProgress;
use harw_core::turn_loop::{
    TurnControl, TurnLimits, find_executor, resume_after_resolved_approval,
    resume_after_resolved_question,
};
use harw_core::{
    AgentEvent, AgentEventKind, AgentSession, ApprovalResolution, AutoCompactPolicy, CoreError,
    ModelError, ModelProvider, StateStore, TurnInput as CoreTurnInput, TurnOutcome as CoreOutcome,
    TurnTokenBudget, compact_session_now, run_turn_durable,
};
use harw_protocol::approvals::ApprovalKind;
use harw_protocol::items::{ContentPart, TurnItem};
use harw_protocol::{AgentOrchestrationStatus, ApprovalRequest, SessionEvent, TurnEvent};
use harw_session_host::HostError;
use harw_session_host::driver::{
    CancelSignal, CompactionEnd, DriverEvent, DriverFuture, EventSink, ExecutionAdmission,
    FailureCause, LastCompaction, LiveAgent, SessionLimits, SessionLimitsView, Setting, TurnDriver,
    TurnInput, TurnOutcome,
};
use harw_session_host::host::{OpenRightRequest, RightGrant, RightGrants};
use harw_session_store::{
    ApprovalRecord, ApprovalResolutionRecord, ApprovalStore, JobStore, SessionStoreError,
};
use harw_types::{
    ApprovalActor, ApprovalId, ItemId, ModelId, ReasoningEffort, ReviewDecision, RiskLevel,
    SessionId, ToolCallId, TurnId, WorkId,
};
use tokio::sync::mpsc;

use crate::DriverBridgeError;
use crate::children::{self, ChildApprovals, ChildLink, HostedApprovalBroker};
use crate::handoffs::{self, Carried, ChildLedger, Handoff};
use crate::retry::{POLL_INTERVAL, RetryNotices};

/// What the bridge needs to assemble a core runtime.
#[derive(Clone, Debug)]
pub struct CoreDriverConfig {
    /// Session store root (transcripts, meta, approvals).
    pub sessions_root: PathBuf,
}

impl CoreDriverConfig {
    /// Config for `sessions_root`.
    #[must_use]
    pub fn new(sessions_root: PathBuf) -> Self {
        Self { sessions_root }
    }
}

// ---------------------------------------------------------------------------
// Port to the core
// ---------------------------------------------------------------------------

/// Boxed future of a core call.
pub type CoreFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, DriverBridgeError>> + Send + 'a>>;

/// One event the core reported while a leg ran.
#[derive(Clone, Debug)]
pub enum CoreEvent {
    /// A turn event of the session.
    Turn(TurnEvent),
    /// A session lifecycle event.
    Session(SessionEvent),
    /// The model call of the leg starts.
    ProviderRequest(Option<harw_protocol::endpoint::ProviderClass>),
}

/// Channel a [`CoreRuntime`] pushes its events into during one leg.
pub type CoreEvents = mpsc::UnboundedSender<CoreEvent>;

/// The approval a core session is parked on.
#[derive(Clone, Debug)]
pub struct ParkedApproval {
    /// Wire form shown to clients. The driver overrides `id` with the core's
    /// request id so durable record and wire request always agree.
    pub request: ApprovalRequest,
    /// The actor bound to the request (only it may resolve it).
    pub actor: ApprovalActor,
}

/// The agent runtime as the driver sees it.
///
/// [`HarwCoreRuntime`] implements it over `harw-core`; tests implement it
/// with a scripted fake. All calls are per session; the driver guarantees one
/// leg (turn or resume) at a time per session (host arbiter).
pub trait CoreRuntime: Send + Sync + 'static {
    /// Only a runtime retaining the live execution admission can attest a turn.
    fn work_execution(
        &self,
        _session: &SessionId,
    ) -> Option<(std::num::NonZeroU64, ExecutionAdmission)> {
        None
    }

    fn archive_state_store(&self) -> Option<&dyn StateStore> {
        None
    }

    /// Trusted host admission; production runtimes must use it in assembly.
    fn prepare_execution(
        &self,
        _session_id: &SessionId,
        _admission: ExecutionAdmission,
    ) -> Result<(), DriverBridgeError> {
        Err(DriverBridgeError::Runtime(
            "runtime does not support creator execution admission".into(),
        ))
    }

    /// Roll back an unpublished creation's process-local state.
    fn discard_unpublished_session(
        &self,
        _session_id: &SessionId,
    ) -> Result<(), DriverBridgeError> {
        Ok(())
    }

    /// Drop the cached core of an established session; the next leg hydrates from the transcript again. No tombstone, admission stays.
    fn forget_session(&self, _session_id: &SessionId) -> Result<(), DriverBridgeError> {
        Ok(())
    }

    /// Actual completed-write cursor of the same host's source transcript.
    fn committed_fork_head<'a>(
        &'a self,
        _new: &'a SessionId,
        _source: &'a SessionId,
    ) -> CoreFuture<'a, Option<u64>> {
        Box::pin(async { Ok(None) })
    }

    /// Install a verified visible prefix into a new runtime.
    fn seed_fork_history<'a>(
        &'a self,
        _new: &'a SessionId,
        _items: Vec<harw_protocol::items::TurnItem>,
    ) -> CoreFuture<'a, u64> {
        Box::pin(async {
            Err(DriverBridgeError::Runtime(
                "runtime does not support fork".into(),
            ))
        })
    }

    /// Prepare the session (idempotent).
    fn open_session<'a>(
        &'a self,
        session_id: &'a SessionId,
        title: Option<&'a str>,
    ) -> CoreFuture<'a, ()>;

    /// Run one turn. `input.control` carries the cancel token: the runtime
    /// must observe it and return [`CoreOutcome::Cancelled`] when it flips.
    /// Events go to `events` while the turn runs.
    fn run_turn<'a>(
        &'a self,
        session_id: &'a SessionId,
        input: CoreTurnInput,
        events: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome>;

    /// Continue a parked turn with the (already durably resolved) decision.
    fn resume_after_approval<'a>(
        &'a self,
        session_id: &'a SessionId,
        actor: ApprovalActor,
        resolution: ApprovalResolution,
        events: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome>;

    /// Continue the exact parked question from an answer the host has validated.
    fn resume_after_question<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _actor: ApprovalActor,
        _decision: &'a ApprovalResolutionRecord,
        _result: serde_json::Value,
        _events: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome> {
        Box::pin(async {
            Err(DriverBridgeError::Runtime(
                "runtime does not support structured questions".into(),
            ))
        })
    }

    /// The approval the session is parked on, if any.
    fn parked_approval<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> CoreFuture<'a, Option<ParkedApproval>>;

    /// What the tool of the parked call says about it, complete, for the
    /// person who decides. `None` when it says nothing.
    fn approval_question<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> CoreFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    /// Apply a setting at a turn boundary.
    fn apply_setting<'a>(
        &'a self,
        session_id: &'a SessionId,
        setting: Setting,
    ) -> CoreFuture<'a, ()>;

    /// Compact the idle session's history. No turn: neither the approval
    /// state nor a waiting mode selection is touched.
    fn compact_session<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _cancel: CancelToken,
        _events: CoreEvents,
    ) -> CoreFuture<'a, CompactionEnd> {
        Box::pin(async { Err(DriverBridgeError::NotImplemented("session compaction")) })
    }

    /// Limits, ceilings and usage of a session; must not wait for a running
    /// turn. `Ok(None)` = the session was not loaded in this process.
    fn session_limits(
        &self,
        _session_id: &SessionId,
    ) -> Result<Option<SessionLimitsView>, DriverBridgeError> {
        Err(DriverBridgeError::NotImplemented("session limits"))
    }

    /// Model name for summaries, when known.
    fn model_name(&self, session_id: &SessionId) -> Option<String>;

    /// Destination for live events of the session's child agents and agent
    /// jobs, also between legs. The driver calls it at the start of every leg
    /// with that leg's sink; the runtime keeps using the most recent sink
    /// until the next call. Default: ignored.
    fn bind_live_sink(&self, _session_id: &SessionId, _sink: Arc<dyn EventSink>) {}

    /// Whether a person wrote the message of the turn that starts next. The
    /// driver says it before every user turn, never for a background turn.
    /// Default: ignored.
    fn note_prompt_origin(&self, _session_id: &SessionId, _human: bool) {}

    /// Child agents admitted below any hosted session. Default: none.
    fn live_agents(&self) -> Vec<LiveAgent> {
        Vec::new()
    }

    /// Requests cancellation of a child agent below `session_id`; `true` when
    /// a running agent was signalled. Default: no agent known.
    fn stop_agent(&self, _session_id: &SessionId, _agent_id: &str) -> bool {
        false
    }

    /// See [`TurnDriver::right_grants`]. Default: not supported.
    fn right_grants(
        &self,
        _session_id: &SessionId,
    ) -> Result<Option<RightGrants>, DriverBridgeError> {
        Err(DriverBridgeError::NotImplemented("temporary rights"))
    }

    /// See [`TurnDriver::revoke_right_grant`]; never called under the slot
    /// lock. Default: not supported.
    fn revoke_right_grant(
        &self,
        _session_id: &SessionId,
        _right: &str,
        _note: Option<&str>,
    ) -> Result<Option<usize>, DriverBridgeError> {
        Err(DriverBridgeError::NotImplemented("temporary rights"))
    }

    // The methods below follow the contract of the same methods of
    // [`TurnDriver`]: they may run under the host's slot lock and never emit.

    /// Whether [`Self::select_agent`] can start sessions with a definition.
    fn supports_agent_selection(&self) -> bool {
        false
    }

    /// Use this agent definition from the next turn on, `None` for the default.
    ///
    /// # Errors
    /// Refuses a change that is not possible now; the earlier choice stays.
    fn select_agent(
        &self,
        _session_id: &SessionId,
        agent: Option<&str>,
    ) -> Result<(), DriverBridgeError> {
        match agent {
            None => Ok(()),
            Some(_) => Err(DriverBridgeError::NotImplemented("agent selection")),
        }
    }

    /// Results of finished child agents that no turn has delivered yet.
    fn has_background_results(&self, _session_id: &SessionId) -> bool {
        false
    }

    /// Whether child agents of the session still run.
    fn has_running_agents(&self, _session_id: &SessionId) -> bool {
        false
    }

    /// Request cancellation of every child agent below the session; returns
    /// how many were signalled.
    fn stop_all_agents(&self, _session_id: &SessionId) -> usize {
        0
    }

    /// Whether a live child agent waits for exactly this request.
    fn child_approval_waiting(&self, _session_id: &SessionId, _request: &ApprovalId) -> bool {
        false
    }

    /// Hand the recorded decision to the waiting child agent, at most once.
    fn resolve_child_approval(
        &self,
        _session_id: &SessionId,
        _request: &ApprovalId,
        _decision: ReviewDecision,
        _reason: Option<&str>,
    ) -> bool {
        false
    }

    /// Sessions whose child agents left an open job or a recent result that no
    /// turn has delivered. For the start of a host. Default: none known.
    fn sessions_with_handoffs(&self) -> CoreFuture<'_, Vec<SessionId>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Open the session so that its open child jobs are recovered and `sink`
    /// hears of their results. The caller has restored the execution admission
    /// and the agent choice before: both shape the core that is opened here.
    fn watch_handoffs<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _sink: Arc<dyn EventSink>,
    ) -> CoreFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Runtime of a driver built by [`CoreTurnDriver::new`]: nothing composed
/// yet, every call answers a typed error.
#[derive(Debug)]
struct UnconfiguredRuntime;

const UNCONFIGURED: &str =
    "no core runtime composed: build the driver with CoreTurnDriver::with_runtime/with_factory";

impl CoreRuntime for UnconfiguredRuntime {
    fn open_session<'a>(&'a self, _: &'a SessionId, _: Option<&'a str>) -> CoreFuture<'a, ()> {
        Box::pin(async { Err(DriverBridgeError::Runtime(UNCONFIGURED.to_owned())) })
    }

    fn run_turn<'a>(
        &'a self,
        _: &'a SessionId,
        _: CoreTurnInput,
        _: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome> {
        Box::pin(async { Err(DriverBridgeError::Runtime(UNCONFIGURED.to_owned())) })
    }

    fn resume_after_approval<'a>(
        &'a self,
        _: &'a SessionId,
        _: ApprovalActor,
        _: ApprovalResolution,
        _: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome> {
        Box::pin(async { Err(DriverBridgeError::Runtime(UNCONFIGURED.to_owned())) })
    }

    fn parked_approval<'a>(&'a self, _: &'a SessionId) -> CoreFuture<'a, Option<ParkedApproval>> {
        Box::pin(async { Err(DriverBridgeError::Runtime(UNCONFIGURED.to_owned())) })
    }

    fn apply_setting<'a>(&'a self, _: &'a SessionId, _: Setting) -> CoreFuture<'a, ()> {
        Box::pin(async { Err(DriverBridgeError::Runtime(UNCONFIGURED.to_owned())) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------------------
// The driver
// ---------------------------------------------------------------------------

/// What the driver keeps of a leg beyond an approval park.
struct LegControl {
    control: TurnControl,
    /// Observer installed in `control`; a resumed leg reports through it too.
    retry: ModelRetryProgress,
}

/// Production [`TurnDriver`] wrapping the `harw-core` durable turn loop.
pub struct CoreTurnDriver {
    runtime: Arc<dyn CoreRuntime>,
    approvals: ApprovalStore,
    /// Control block of the leg that is (or was last) running per session;
    /// kept across an approval park so a resumed leg stays cancellable.
    controls: Mutex<HashMap<SessionId, LegControl>>,
    /// Request id each parked session waits on (set when a leg parks).
    parked: Mutex<HashMap<SessionId, ItemId>>,
    /// Where prompt images are checked and stored; `None` = images refused.
    media: Option<Arc<harw_media::MediaStore>>,
    /// Optional host-owned CPU resource pool for this specific encoding purpose.
    command_evidence: Option<command_evidence::Pool>,
    goal_history:Option<local_history::Pool>,
    plan_history:Option<local_history::Pool>,
    hosted_work_visitor:Option<Arc<harw_core::turn_loop::work_turn::HostedWorkVisitor>>,
}

impl std::fmt::Debug for CoreTurnDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreTurnDriver").finish_non_exhaustive()
    }
}

mod work_turn;
mod command_evidence;
mod local_history;
pub use local_history::{GoalHistoryBudget,PlanHistoryBudget,GoalHistoryReservation,PlanHistoryReservation};
pub use command_evidence::{CommandEvidenceBudget,CommandEvidenceReservation,ReservationRefusal};

impl CoreTurnDriver {
    /// Build the driver from `config`.
    ///
    /// The result has no core runtime composed: its calls answer a typed
    /// [`DriverBridgeError::Runtime`]. The gateway composition (S05) uses
    /// [`Self::with_factory`] (production) or [`Self::with_runtime`].
    ///
    /// # Errors
    /// [`DriverBridgeError::Runtime`] when `sessions_root` cannot be created.
    pub fn new(config: CoreDriverConfig) -> Result<Self, DriverBridgeError> {
        Self::with_runtime(config, Arc::new(UnconfiguredRuntime))
    }

    /// Build the driver over an explicit [`CoreRuntime`].
    ///
    /// # Errors
    /// [`DriverBridgeError::Runtime`] when `sessions_root` cannot be created.
    pub fn with_runtime(
        config: CoreDriverConfig,
        runtime: Arc<dyn CoreRuntime>,
    ) -> Result<Self, DriverBridgeError> {
        std::fs::create_dir_all(&config.sessions_root).map_err(|error| {
            DriverBridgeError::Runtime(format!(
                "sessions root {}: {error}",
                config.sessions_root.display()
            ))
        })?;
        Ok(Self {
            runtime,
            approvals: ApprovalStore::new(&config.sessions_root),
            controls: Mutex::new(HashMap::new()),
            parked: Mutex::new(HashMap::new()),
            media: None,
            command_evidence: None,
            goal_history:None,
            plan_history:None,
            hosted_work_visitor:None,
        })
    }

    /// Keep prompt images (`turn.submit` `images`) in `store`; the host puts
    /// them there before it accepts a message. The caller installs the same
    /// store as the process media source so the provider can read the images
    /// back.
    #[must_use]
    pub fn with_media_store(mut self, store: Arc<harw_media::MediaStore>) -> Self {
        self.media = Some(store);
        self
    }

    /// Open (creating) the media store at `root` (`<home>/media`), install it
    /// as the process media source and use it for prompt images.
    ///
    /// # Errors
    /// [`DriverBridgeError::Runtime`] when the store cannot be opened.
    pub fn with_media_root(self, root: &std::path::Path) -> Result<Self, DriverBridgeError> {
        let store = Arc::new(harw_media::MediaStore::open(root).map_err(|error| {
            DriverBridgeError::Runtime(format!("media store {}: {error}", root.display()))
        })?);
        harw_core::install_media_source(Arc::clone(&store) as _);
        Ok(self.with_media_store(store))
    }

    /// Build the production driver: [`HarwCoreRuntime`] over `factory`.
    ///
    /// # Errors
    /// See [`Self::with_runtime`].
    pub fn with_factory(
        config: CoreDriverConfig,
        factory: Arc<dyn CoreSessionFactory>,
    ) -> Result<Self, DriverBridgeError> {
        let runtime = HarwCoreRuntime::new(factory, &config.sessions_root);
        Self::with_runtime(config, Arc::new(runtime))
    }

    /// Sessions the host should pass to [`Self::watch_handoffs`] when it
    /// starts (see [`CoreRuntime::sessions_with_handoffs`]). The host decides
    /// which of them it may open.
    pub fn sessions_with_handoffs(&self) -> DriverFuture<'_, Vec<SessionId>> {
        Box::pin(async move {
            self.runtime
                .sessions_with_handoffs()
                .await
                .map_err(HostError::from)
        })
    }

    /// Open `session_id` for the results of its earlier child agents (see
    /// [`CoreRuntime::watch_handoffs`]).
    pub fn watch_handoffs(
        &self,
        session_id: &SessionId,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, ()> {
        let session_id = session_id.clone();
        Box::pin(async move {
            self.runtime
                .watch_handoffs(&session_id, sink)
                .await
                .map_err(HostError::from)
        })
    }

    fn controls(
        &self,
    ) -> Result<MutexGuard<'_, HashMap<SessionId, LegControl>>, DriverBridgeError> {
        self.controls
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("turn control table poisoned".to_owned()))
    }

    fn remember_control(
        &self,
        session: &SessionId,
        control: LegControl,
    ) -> Result<(), DriverBridgeError> {
        self.controls()?.insert(session.clone(), control);
        Ok(())
    }

    /// Drop the per-session leg state (control block, parked request).
    fn forget_control(&self, session: &SessionId) {
        if let Ok(mut controls) = self.controls() {
            controls.remove(session);
        }
        if let Ok(mut parked) = self.parked.lock() {
            parked.remove(session);
        }
    }

    fn remember_parked(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> Result<(), DriverBridgeError> {
        self.parked
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("parked table poisoned".to_owned()))?
            .insert(session.clone(), request.clone());
        Ok(())
    }

    fn remembered_parked(&self, session: &SessionId) -> Option<ItemId> {
        self.parked.lock().ok()?.get(session).cloned()
    }

    /// Run one leg to its end, streaming events and honouring `cancel`.
    async fn pump<T>(
        runtime_leg: CoreFuture<'_, T>,
        mut events: mpsc::UnboundedReceiver<CoreEvent>,
        cancel: &mut CancelSignal,
        token: &CancelToken,
        retry: ModelRetryProgress,
        sink: &Arc<dyn EventSink>,
    ) -> Result<T, DriverBridgeError> {
        let mut notices = RetryNotices::new(retry.clone());
        // Summary calls of a compaction, in a turn or manual, report here too.
        let mut leg = std::pin::pin!(retry.observe_compactions(runtime_leg));
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut watching = true;
        let mut open = true;
        if *cancel.borrow() {
            token.cancel(CancelReason::User);
            watching = false;
        }
        let result = loop {
            tokio::select! {
                biased;
                event = events.recv(), if open => match event {
                    Some(event) => forward(sink, event),
                    None => open = false,
                },
                changed = cancel.changed(), if watching => {
                    watching = false;
                    // A dropped sender means "no cancel will ever come".
                    if changed.is_ok() && *cancel.borrow_and_update() {
                        token.cancel(CancelReason::User);
                    } else if changed.is_ok() {
                        watching = true;
                    }
                }
                _ = poll.tick() => notices.poll(sink),
                result = &mut leg => break result,
            }
        };
        notices.clear(sink);
        while let Ok(event) = events.try_recv() {
            forward(sink, event);
        }
        sink.emit(DriverEvent::DurableAdvanced);
        result
    }

    /// Map the core's outcome onto the host's, parking durably on approvals.
    async fn settle(
        &self,
        session: &SessionId,
        sink: &Arc<dyn EventSink>,
        result: Result<CoreOutcome, DriverBridgeError>,
    ) -> Result<TurnOutcome, DriverBridgeError> {
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.forget_control(session);
                return match error {
                    DriverBridgeError::Model { cause, reason } => {
                        Ok(TurnOutcome::FailedWith { cause, reason })
                    }
                    other => Err(other),
                };
            }
        };
        match outcome {
            CoreOutcome::Completed => {
                self.forget_control(session);
                Ok(TurnOutcome::Completed)
            }
            CoreOutcome::Cancelled { .. } => {
                self.forget_control(session);
                Ok(TurnOutcome::Interrupted)
            }
            CoreOutcome::AwaitingApproval { call_id, request } => {
                match self.park(session, sink, &call_id, &request).await {
                    Ok(()) => Ok(TurnOutcome::AwaitingApproval),
                    Err(error) => {
                        self.forget_control(session);
                        Err(error)
                    }
                }
            }
            // A hosted root gets a background handoff or a refusal, never an
            // inline child. Nobody would resume this turn, so it must fail.
            CoreOutcome::AwaitingChild { role, .. } => {
                self.forget_control(session);
                Ok(TurnOutcome::Failed(format!(
                    "turn parked on a child handoff to '{role}', which the session host does not resume; nothing was repeated"
                )))
            }
            CoreOutcome::Truncated => {
                self.forget_control(session);
                Ok(TurnOutcome::Failed("model output was truncated".to_owned()))
            }
            CoreOutcome::Refused { detail } => {
                self.forget_control(session);
                Ok(TurnOutcome::Failed(match detail {
                    Some(detail) => format!("model refused: {detail}"),
                    None => "model refused".to_owned(),
                }))
            }
            CoreOutcome::Failed { reason } => {
                self.forget_control(session);
                Ok(TurnOutcome::Failed(reason))
            }
        }
    }

    /// Make the parked approval durable and announce it to the host.
    async fn park(
        &self,
        session: &SessionId,
        sink: &Arc<dyn EventSink>,
        call_id: &ToolCallId,
        request: &ItemId,
    ) -> Result<(), DriverBridgeError> {
        let parked = self
            .runtime
            .parked_approval(session)
            .await?
            .ok_or_else(|| {
                DriverBridgeError::Approval(
                    "core reported a parked approval but holds no pending request".to_owned(),
                )
            })?;
        let mut wire = parked.request;
        if matches!(&wire.kind, ApprovalKind::DynamicTool { tool_name, .. } if tool_name == "ask_user")
            && wire.id.as_str() != request.as_str()
        {
            return Err(DriverBridgeError::Approval(
                "core outcome does not match the parked question".into(),
            ));
        }
        wire.id = ApprovalId::from_str(request.as_str());
        let mut reused = false;
        match self.approvals.pending(session, request) {
            Ok(record) => {
                if record.call_id != *call_id || record.actor != parked.actor {
                    return Err(DriverBridgeError::Approval(
                        "stored approval does not match the parked call".into(),
                    ));
                }
                if let Some(saved) = self.stored_wire(session, request)? {
                    require_same_wire_request(&saved, &wire)?;
                    wire = saved;
                    reused = true;
                }
                Ok(())
            }
            Err(SessionStoreError::ApprovalNotFound { .. }) => {
                self.approvals.issue(&ApprovalRecord {
                    request: request.clone(),
                    session: session.clone(),
                    call_id: call_id.clone(),
                    actor: parked.actor,
                    issued_at: wire.requested_at,
                    tenant: None,
                })
            }
            Err(error) => Err(error),
        }
        .map_err(|error| DriverBridgeError::Store(error.to_string()))?;
        // A saved request is shown again as it was; its text never changes.
        if !reused && let Some(question) = self.question(session, &wire).await {
            wire.summary = format!("{}\n{question}", wire.summary);
        }
        let payload = wire_value(&wire)?;
        self.approvals
            .mark_hosted_turn(session, request)
            .and_then(|()| {
                self.approvals
                    .bind_pending_payload(session, request, &payload)
            })
            .map_err(|error| DriverBridgeError::Store(error.to_string()))?;
        self.remember_parked(session, request)?;
        sink.emit(DriverEvent::ApprovalRequested(wire));
        Ok(())
    }

    /// The text of the parked tool about its call. A failure only means that
    /// there is none; the request is shown without it.
    async fn question(&self, session: &SessionId, wire: &ApprovalRequest) -> Option<String> {
        // These two have a question of their own.
        if matches!(
            &wire.kind,
            ApprovalKind::DynamicTool { tool_name, .. }
                if tool_name == "ask_user" || tool_name == "agent.grant"
        ) {
            return None;
        }
        self.runtime.approval_question(session).await.ok().flatten()
    }

    /// The durable decision of the approval `session` is parked on.
    async fn resolved_decision(
        &self,
        session: &SessionId,
    ) -> Result<ApprovalResolutionRecord, DriverBridgeError> {
        let request = match self.remembered_parked(session) {
            Some(request) => request,
            // Host restart between park and resume: ask the core.
            None => {
                let parked = self
                    .runtime
                    .parked_approval(session)
                    .await?
                    .ok_or_else(|| {
                        DriverBridgeError::Approval(
                            "session is not parked on an approval".to_owned(),
                        )
                    })?;
                ItemId::from_str(parked.request.id.as_str())
            }
        };
        self.approvals
            .resolution(session, &request)
            .map_err(|error| DriverBridgeError::Store(error.to_string()))?
            .ok_or_else(|| {
                DriverBridgeError::Approval(format!(
                    "approval {} is not resolved yet",
                    request.as_str()
                ))
            })
    }

    fn stored_wire(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> Result<Option<ApprovalRequest>, DriverBridgeError> {
        self.approvals
            .payload(session, request)
            .map_err(|error| DriverBridgeError::Store(error.to_string()))?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| DriverBridgeError::Store(error.to_string()))
    }
}

pub(crate) fn wire_value(value: &ApprovalRequest) -> Result<serde_json::Value, DriverBridgeError> {
    serde_json::to_value(value).map_err(|error| DriverBridgeError::Store(error.to_string()))
}

fn require_same_wire_request(
    saved: &ApprovalRequest,
    parked: &ApprovalRequest,
) -> Result<(), DriverBridgeError> {
    let kind = |request: &ApprovalRequest| {
        serde_json::to_value(&request.kind)
            .map_err(|error| DriverBridgeError::Store(error.to_string()))
    };
    if saved.id != parked.id
        || kind(saved)? != kind(parked)?
        || saved.requested_at != parked.requested_at
        || saved.timeout_at != parked.timeout_at
        || saved.decisions != parked.decisions
    {
        return Err(DriverBridgeError::Approval(
            "saved approval does not match the parked request".into(),
        ));
    }
    Ok(())
}

fn forward(sink: &Arc<dyn EventSink>, event: CoreEvent) {
    match event {
        CoreEvent::Turn(event) => sink.emit(DriverEvent::Turn(event)),
        CoreEvent::Session(event) => sink.emit(DriverEvent::Session(event)),
        CoreEvent::ProviderRequest(class) => sink.provider_requested(class),
    }
}

/// Shared cell holding the sink of the most recent leg of one session.
pub(crate) type LiveSink = Arc<Mutex<Option<Arc<dyn EventSink>>>>;

/// Aborts its task when its owner is dropped.
pub(crate) struct LiveForwarder(pub(crate) tokio::task::AbortHandle);

impl Drop for LiveForwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Wire state name of an orchestration status; `None` for pure progress.
fn job_state(status: AgentOrchestrationStatus) -> Option<&'static str> {
    match status {
        AgentOrchestrationStatus::Progress => None,
        AgentOrchestrationStatus::Admitted => Some("admitted"),
        AgentOrchestrationStatus::Running => Some("running"),
        AgentOrchestrationStatus::Paused => Some("paused"),
        AgentOrchestrationStatus::Completed => Some("completed"),
        AgentOrchestrationStatus::Failed => Some("failed"),
        AgentOrchestrationStatus::Cancelled => Some("cancelled"),
    }
}

/// Maps a hub event of the session tree rooted at `root` to a live driver
/// event. Root turn events already arrive through the leg's channel.
fn live_driver_event(root: &SessionId, event: AgentEvent) -> Option<DriverEvent> {
    match event.kind {
        AgentEventKind::Turn(ev) if event.agent != *root => Some(DriverEvent::Child {
            agent: event.agent,
            parent: event.parent,
            role: event.role,
            event: ev,
        }),
        AgentEventKind::Turn(_) => None,
        AgentEventKind::Orchestration(o) => job_state(o.status).map(|state| DriverEvent::Job {
            work_id: o.child_session_id.as_str().to_owned(),
            kind: "agent".to_owned(),
            state: state.to_owned(),
            summary: Some(o.role),
        }),
        _ => None,
    }
}

/// Forwards hub events into the currently bound sink (dropped while none).
async fn forward_live(
    mut rx: tokio::sync::broadcast::Receiver<AgentEvent>,
    root: SessionId,
    sink: LiveSink,
) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                if let Some(mapped) = live_driver_event(&root, event) {
                    let bound = sink.lock().ok().and_then(|cell| cell.clone());
                    if let Some(bound) = bound {
                        bound.emit(mapped);
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(skipped, "session driver: live agent events lagged");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Human-readable summary of a parked tool approval.
///
/// # Description
/// `reason` is the core's attribution of the ask, today only the DoD taint
/// (PL-100 decision O1, `harw_core::dod_taint::pending_ask_reason`, already
/// escaped). It is appended to the summary because the wire
/// `ApprovalRequest` denies unknown fields: older peers keep parsing the
/// request and simply show the longer text.
///
/// # Arguments
/// - `tool` (`&str`): the parked tool's name.
/// - `reason` (`Option<&str>`): the attributed reason, if any.
///
/// # Returns
/// `tool '<tool>' requires approval`, plus `; <reason>` when a reason exists.
pub(crate) fn approval_summary(tool: &str, reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("tool '{tool}' requires approval; {reason}"),
        None => format!("tool '{tool}' requires approval"),
    }
}

/// How long a tool may take to describe its parked call.
const QUESTION_WAIT: Duration = Duration::from_secs(20);

/// Longest description a request carries. A longer one is left out, never cut.
const MAX_QUESTION_BYTES: usize = 64 * 1024;

/// Wait for the text of a tool about its call: what it does, or why it cannot
/// be done.
async fn bounded_question(
    question: impl Future<Output = Result<String, String>>,
) -> Option<String> {
    let (Ok(text) | Err(text)) = tokio::time::timeout(QUESTION_WAIT, question).await.ok()?;
    (text.len() <= MAX_QUESTION_BYTES).then_some(text)
}

fn resolution_of(record: &ApprovalResolutionRecord) -> ApprovalResolution {
    match record.decision {
        ReviewDecision::Approved | ReviewDecision::ApprovedOnce => ApprovalResolution::Approve,
        ReviewDecision::Rejected => ApprovalResolution::Reject {
            reason: record
                .comment
                .clone()
                .unwrap_or_else(|| "rejected by user".to_owned()),
        },
    }
}

impl TurnDriver for CoreTurnDriver {
    fn supports_archive_checkpoints(&self) -> bool {
        self.runtime.archive_state_store().is_some()
    }

    fn supports_exact_rewind(&self) -> bool {
        self.runtime.archive_state_store().is_some()
    }

    fn archive_published_head(
        &self,
        source: &SessionId,
    ) -> Result<Option<std::num::NonZeroU64>, HostError> {
        let Some(store) = self.runtime.archive_state_store() else {
            return Ok(None);
        };
        store
            .committed_fork_head(source)
            .map(|head| head.and_then(std::num::NonZeroU64::new))
            .map_err(|_| HostError::Storage("archive clock is unavailable".into()))
    }

    fn own_head_since(&self, session_id: &SessionId, seen: u64) -> Result<Option<u64>, HostError> {
        let Some(store) = self.runtime.archive_state_store() else {
            return Ok(None);
        };
        store
            .own_head_since(session_id, seen)
            .map_err(|_| HostError::Storage("transcript writer state is unavailable".into()))
    }

    fn sessions_with_handoffs(&self) -> DriverFuture<'_, Vec<SessionId>> {
        CoreTurnDriver::sessions_with_handoffs(self)
    }

    fn watch_handoffs(
        &self,
        session_id: &SessionId,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, ()> {
        CoreTurnDriver::watch_handoffs(self, session_id, sink)
    }

    fn archive_journal_binding(
        &self,
        target: &SessionId,
    ) -> Result<harw_session_host::driver::ArchiveJournalBinding, HostError> {
        let (root, thread) = self
            .runtime
            .archive_state_store()
            .and_then(|store| store.archive_journal_binding(target))
            .ok_or(HostError::NotImplemented("archive journal binding"))?;
        Ok(harw_session_host::driver::ArchiveJournalBinding { root, thread })
    }

    fn archive_media_store(&self) -> Option<&harw_media::MediaStore> {
        self.media.as_deref()
    }

    fn prepare_execution(
        &self,
        session_id: &SessionId,
        admission: ExecutionAdmission,
    ) -> DriverFuture<'_, ()> {
        let result = self
            .runtime
            .prepare_execution(session_id, admission)
            .map_err(HostError::from);
        Box::pin(async move { result })
    }

    fn discard_unpublished_session(&self, session_id: &SessionId) -> Result<(), HostError> {
        self.controls()?.remove(session_id);
        self.parked
            .lock()
            .map_err(|_| HostError::Driver("parked approval table poisoned".into()))?
            .remove(session_id);
        self.runtime
            .discard_unpublished_session(session_id)
            .map_err(HostError::from)
    }

    fn forget_session(&self, session_id: &SessionId) -> Result<(), HostError> {
        self.runtime
            .forget_session(session_id)
            .map_err(HostError::from)
    }

    fn committed_fork_head(
        &self,
        new: &SessionId,
        source: &SessionId,
    ) -> DriverFuture<'_, Option<u64>> {
        let new = new.clone();
        let source = source.clone();
        Box::pin(async move {
            self.runtime
                .committed_fork_head(&new, &source)
                .await
                .map_err(HostError::from)
        })
    }

    fn seed_fork_history(
        &self,
        new: &SessionId,
        items: Vec<harw_protocol::items::TurnItem>,
    ) -> DriverFuture<'_, u64> {
        let new = new.clone();
        Box::pin(async move {
            self.runtime
                .seed_fork_history(&new, items)
                .await
                .map_err(HostError::from)
        })
    }

    fn create_session(&self, session_id: &SessionId, title: Option<&str>) -> DriverFuture<'_, ()> {
        let session_id = session_id.clone();
        let title = title.map(str::to_owned);
        Box::pin(async move {
            self.runtime
                .open_session(&session_id, title.as_deref())
                .await
                .map_err(HostError::from)
        })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            tracing::debug!(
                session = %input.session_id.as_str(),
                client_msg_id = %input.client_msg_id,
                submitted_by = %input.submitted_by,
                "session driver: turn start"
            );
            let rewrite_sink = Arc::clone(&sink);
            let media = self.media.clone();
            let retry = ModelRetryProgress::default();
            let control = TurnControl::new()
                .with_retry_progress(retry.clone())
                .with_work_audit(sink.work_audit(&input))
                .with_work_turn(self.work_origin(&input, sink.as_ref()))
                .with_hosted_title_source(input.title_seed_human)
                .with_rewrite_replacement_id(input.rewrite_replacement_id.clone())
                .with_history_replaced(Arc::new(move || {
                    rewrite_sink.emit(DriverEvent::HistoryReplaced);
                }))
                .with_rewind_media_check(Arc::new(move |reference| {
                    media
                        .as_ref()
                        .is_some_and(|store| store.contains(reference))
                }));
            let token = control.cancel_token().clone();
            self.remember_control(
                &input.session_id,
                LegControl {
                    control: control.clone(),
                    retry: retry.clone(),
                },
            )?;
            let (tx, rx) = mpsc::unbounded_channel();
            let mut core_input = CoreTurnInput::user(input.text)
                .with_images(input.images)
                .with_rewind_before(input.rewind_before.clone())
                .with_control(control);
            core_input.files = input.files;
            core_input.file_context = input.file_context;
            self.runtime
                .bind_live_sink(&input.session_id, Arc::clone(&sink));
            self.runtime
                .note_prompt_origin(&input.session_id, input.title_seed_human);
            let leg = self.runtime.run_turn(&input.session_id, core_input, tx);
            let result = Self::pump(leg, rx, &mut cancel, &token, retry, &sink).await;
            self.settle(&input.session_id, &sink, result)
                .await
                .map_err(HostError::from)
        })
    }

    fn resume_after_approval(
        &self,
        session_id: &SessionId,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        let session_id = session_id.clone();
        Box::pin(async move {
            let record = self.resolved_decision(&session_id).await?;
            let resolution = resolution_of(&record);
            let (token, retry) = match self.controls()?.get(&session_id) {
                Some(leg) => (leg.control.cancel_token().clone(), leg.retry.clone()),
                // Host restart between park and resume: no live token.
                None => (CancelToken::new(), ModelRetryProgress::default()),
            };
            // The core only accepts the actor bound when it parked; the
            // resolver (`record.actor`) stays in the durable record as audit.
            // Who may resolve is decided by the host (caps), not here.
            let parked = self.runtime.parked_approval(&session_id).await?;
            if record.session != session_id {
                return Err(DriverBridgeError::Approval(
                    "approval decision belongs to another parked request".into(),
                )
                .into());
            }
            let answer = if let Some(parked) = &parked
                && resolution == ApprovalResolution::Approve
                && matches!(&parked.request.kind, ApprovalKind::DynamicTool { tool_name, .. } if tool_name == "ask_user")
            {
                let request = self
                    .stored_wire(&session_id, &record.request)?
                    .ok_or_else(|| {
                        DriverBridgeError::Approval("resolved question has no saved payload".into())
                    })?;
                require_same_wire_request(&request, &parked.request)?;
                if request.id.as_str() != record.request.as_str() {
                    return Err(DriverBridgeError::Approval(
                        "question decision belongs to another request".into(),
                    )
                    .into());
                }
                Some(
                    harw_session_host::approvals::question_result(
                        &request,
                        record.comment.as_deref(),
                    )?
                    .ok_or_else(|| {
                        DriverBridgeError::Approval(
                            "saved approval is not a structured question".into(),
                        )
                    })?,
                )
            } else {
                None
            };
            let bound = parked.map_or_else(|| record.actor.clone(), |parked| parked.actor);
            let (tx, rx) = mpsc::unbounded_channel();
            self.runtime.bind_live_sink(&session_id, Arc::clone(&sink));
            let leg = if let Some(result) = answer {
                self.runtime
                    .resume_after_question(&session_id, bound, &record, result, tx)
            } else {
                self.runtime
                    .resume_after_approval(&session_id, bound, resolution, tx)
            };
            let result = Self::pump(leg, rx, &mut cancel, &token, retry, &sink).await;
            self.settle(&session_id, &sink, result)
                .await
                .map_err(HostError::from)
        })
    }

    fn apply_setting(&self, session_id: &SessionId, setting: Setting) -> DriverFuture<'_, ()> {
        let session_id = session_id.clone();
        Box::pin(async move {
            self.runtime
                .apply_setting(&session_id, setting)
                .await
                .map_err(HostError::from)
        })
    }

    fn compact_session(
        &self,
        session_id: &SessionId,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, CompactionEnd> {
        let session_id = session_id.clone();
        Box::pin(async move {
            let token = CancelToken::new();
            let (tx, rx) = mpsc::unbounded_channel();
            self.runtime.bind_live_sink(&session_id, Arc::clone(&sink));
            let leg = self.runtime.compact_session(&session_id, token.clone(), tx);
            let retry = ModelRetryProgress::default();
            Self::pump(leg, rx, &mut cancel, &token, retry, &sink)
                .await
                .map_err(HostError::from)
        })
    }

    fn session_limits(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionLimitsView>, HostError> {
        self.runtime
            .session_limits(session_id)
            .map_err(HostError::from)
    }

    fn model_name(&self, session_id: &SessionId) -> Option<String> {
        self.runtime.model_name(session_id)
    }

    fn live_agents(&self) -> Vec<LiveAgent> {
        self.runtime.live_agents()
    }

    fn stop_agent(&self, session_id: &SessionId, agent_id: &str) -> DriverFuture<'_, bool> {
        let stopped = self.runtime.stop_agent(session_id, agent_id);
        Box::pin(async move { Ok(stopped) })
    }

    fn right_grants(&self, session_id: &SessionId) -> Result<Option<RightGrants>, HostError> {
        self.runtime
            .right_grants(session_id)
            .map_err(HostError::from)
    }

    fn revoke_right_grant(
        &self,
        session_id: &SessionId,
        right: &str,
        note: Option<&str>,
    ) -> Result<Option<usize>, HostError> {
        self.runtime
            .revoke_right_grant(session_id, right, note)
            .map_err(HostError::from)
    }

    fn supports_agent_selection(&self) -> bool {
        self.runtime.supports_agent_selection()
    }

    fn select_agent(&self, session_id: &SessionId, agent: Option<&str>) -> Result<(), HostError> {
        self.runtime
            .select_agent(session_id, agent)
            .map_err(HostError::from)
    }

    fn run_background_turn(
        &self,
        session_id: &SessionId,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        let session_id = session_id.clone();
        Box::pin(async move {
            if !self.runtime.has_background_results(&session_id) {
                return Ok(TurnOutcome::Completed);
            }
            let retry = ModelRetryProgress::default();
            let control = TurnControl::new().with_retry_progress(retry.clone());
            let token = control.cancel_token().clone();
            self.remember_control(
                &session_id,
                LegControl {
                    control: control.clone(),
                    retry: retry.clone(),
                },
            )?;
            let (tx, rx) = mpsc::unbounded_channel();
            let mut core_input = CoreTurnInput::default().with_control(control);
            core_input.background_only = true;
            self.runtime.bind_live_sink(&session_id, Arc::clone(&sink));
            let leg = self.runtime.run_turn(&session_id, core_input, tx);
            let result = Self::pump(leg, rx, &mut cancel, &token, retry, &sink).await;
            self.settle(&session_id, &sink, result)
                .await
                .map_err(HostError::from)
        })
    }

    fn has_background_results(&self, session_id: &SessionId) -> bool {
        self.runtime.has_background_results(session_id)
    }

    fn has_running_agents(&self, session_id: &SessionId) -> bool {
        self.runtime.has_running_agents(session_id)
    }

    fn stop_all_agents(&self, session_id: &SessionId) -> usize {
        self.runtime.stop_all_agents(session_id)
    }

    fn child_approval_waiting(&self, session_id: &SessionId, request: &ApprovalId) -> bool {
        self.runtime.child_approval_waiting(session_id, request)
    }

    fn resolve_child_approval(
        &self,
        session_id: &SessionId,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<&str>,
    ) -> bool {
        self.runtime
            .resolve_child_approval(session_id, request, decision, reason)
    }
}

// ---------------------------------------------------------------------------
// Production runtime over harw-core
// ---------------------------------------------------------------------------

/// Channels and choices a factory must wire into the session it builds.
#[derive(Debug)]
pub struct SessionWiring {
    /// Pass to `AgentSession::new_with_id` (session lifecycle events).
    pub event_tx: mpsc::UnboundedSender<SessionEvent>,
    /// Pass to `AgentSession::with_turn_event_sink` (turn events).
    pub turn_tx: mpsc::UnboundedSender<TurnEvent>,
    /// Agent definition the user chose as root of the session; `None` = the
    /// default root. It selects a definition and never widens a right.
    pub agent: Option<String>,
}

/// What a title job gets after the first completed turn. No `Debug`: it holds
/// chat text.
pub struct TitlePrompt {
    /// Text of the first user message, without files and images.
    pub first_message: String,
    /// Model selected inside the session; `None` = the provider's own.
    pub model: Option<String>,
}

/// Starts the title job of one session. It must not block.
pub type TitleJob = Box<dyn FnOnce(TitlePrompt) + Send + Sync>;

/// One assembled core session.
pub struct CoreSession {
    /// The session, built with the id and [`SessionWiring`] it was given.
    pub session: AgentSession,
    /// Model provider for its turns.
    pub model: Arc<dyn ModelProvider>,
    /// Durable state store (transcript) for its turns.
    pub store: Arc<dyn StateStore>,
    /// The session's child-agent spawner, when the assembly has one. Lets the
    /// driver list and stop child agents across sessions.
    pub spawner: Option<Arc<harw_core::ManagedAgentSpawner>>,
    /// Ledger of the session's child jobs, if it has one.
    pub agent_jobs: Option<Arc<JobStore>>,
    /// Names the chat after its first completed turn; `None` = the chat never
    /// names itself.
    pub title_job: Option<TitleJob>,
}

/// Gateway-supplied assembly of one core session (registry, sandbox,
/// approval actor in the spawn context, provider, transcript store).
///
/// The approval actor in the session's spawn context is what the durable
/// approval record binds; the responding connection's actor must match it.
pub trait CoreSessionFactory: Send + Sync + 'static {
    /// Authoritative factory-wide store used by source and future target.
    /// A factory with per-core storage must not claim this capability.
    fn archive_state_store(&self) -> Option<&dyn StateStore> {
        None
    }

    /// Shared ledger of the sessions' child jobs. It only serves the search
    /// for unfinished work when a host starts. A project with its own memory
    /// keeps its jobs in its own ledger, which is found once such a session is
    /// opened ([`CoreSession::agent_jobs`]).
    fn agent_job_store(&self) -> Option<Arc<JobStore>> {
        None
    }

    /// Build using the host's current, authenticated creator ceiling. An
    /// effectful factory must override this instead of discarding authority.
    fn build_with_execution(
        &self,
        _session_id: &SessionId,
        _title: Option<&str>,
        _wiring: SessionWiring,
        _admission: &ExecutionAdmission,
    ) -> Result<CoreSession, DriverBridgeError> {
        Err(DriverBridgeError::Runtime(
            "factory does not support creator execution admission".into(),
        ))
    }

    /// Build the session `session_id`.
    ///
    /// # Errors
    /// [`DriverBridgeError::Runtime`] when the session cannot be assembled.
    fn build(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
        wiring: SessionWiring,
    ) -> Result<CoreSession, DriverBridgeError>;
}

/// Per-session slots, keyed by host session id.
type SlotMap = HashMap<SessionId, Arc<tokio::sync::Mutex<Slot>>>;

struct Slot {
    core: CoreSession,
    session_events: mpsc::UnboundedReceiver<SessionEvent>,
    turn_events: mpsc::UnboundedReceiver<TurnEvent>,
    _live: Option<LiveForwarder>,
    /// Reports finished child agents to the host.
    _results: Option<LiveForwarder>,
    /// Looks for undelivered results in the job ledger.
    _handoffs: Option<LiveForwarder>,
    /// Announces carried results again that a turn could not check.
    _recheck: Option<LiveForwarder>,
    /// Mode of the last durable session state (as hydrated or persisted).
    persisted_mode: InteractionMode,
    /// Mode selection taken by the current turn, until that turn ends.
    taken_mode: Option<InteractionMode>,
    /// Model selection this core already received.
    applied_model: Option<ModelId>,
    /// Effort selection this core already received.
    applied_effort: Option<ReasoningEffort>,
    /// Turn limits the factory set; the user's limits only narrow them.
    ceiling: Option<TurnLimits>,
    /// Compaction threshold in percent the factory set.
    factory_percent: Option<u8>,
    /// The user's limits this core works with.
    limits: SessionLimits,
    /// The chat began with a person's message and no turn has completed yet.
    title_due: bool,
}

/// Operator selections of this process, waiting for the next turn start.
#[derive(Default)]
struct Selection {
    model: Option<ModelId>,
    effort: Option<ReasoningEffort>,
    mode: Option<InteractionMode>,
    /// `None`: the user's limits were never handed in.
    limits: Option<SessionLimits>,
}

/// What one session's limits looked like when its core last reported. A
/// running turn holds the slot, so this lives outside of it.
#[derive(Clone)]
struct LimitsSnapshot {
    /// `None`: the core never compacts by itself, its window is unknown.
    policy: Option<AutoCompactPolicy>,
    factory_percent: Option<u8>,
    ceiling: Option<TurnLimits>,
    usage: TurnUsage,
    last_compaction: Option<LastCompaction>,
    delegation: bool,
    /// The current core counts its child agents since a turn began.
    order_begun: bool,
}

#[derive(Clone)]
enum TurnUsage {
    /// No turn since the session was loaded.
    Unknown,
    /// A running or parked turn; its counters are shared with the core.
    Live {
        control: Box<TurnControl>,
        started: Instant,
    },
    /// Only the numbers: a control block would keep the turn's sink alive.
    Ended {
        rounds: u32,
        tokens: u64,
        took: Duration,
    },
}

impl TurnUsage {
    fn ended(self) -> Self {
        match self {
            Self::Live { control, started } => Self::Ended {
                rounds: control.model_rounds(),
                tokens: control.fresh_tokens_used(),
                took: started.elapsed(),
            },
            other => other,
        }
    }
}

impl LimitsSnapshot {
    /// Show the user's compaction threshold before the core has it.
    fn narrow(&mut self, limits: &SessionLimits) {
        let percent = limits.compact_percent.or(self.factory_percent);
        self.policy = self
            .policy
            .map(|policy| policy.with_user_threshold_percent(percent));
    }

    /// Follow the numbers the core announces while a leg runs.
    fn observe(&mut self, event: &TurnEvent) {
        match event {
            TurnEvent::ContextUpdated {
                window_tokens,
                reserve_tokens,
                ..
            } if *window_tokens > 0 => {
                self.policy = self.policy.map(|policy| {
                    let policy = policy.rescaled(*window_tokens);
                    match reserve_tokens {
                        Some(reserve) => policy.with_output_reserve(*reserve),
                        None => policy,
                    }
                });
            }
            TurnEvent::CompactionApplied {
                tokens_before: Some(tokens_before),
                tokens_after: Some(tokens_after),
                summarized,
                ..
            } => {
                self.last_compaction = Some(LastCompaction {
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                    summarized: *summarized,
                });
            }
            _ => {}
        }
    }

    fn view(self, agents_tokens: Option<u64>) -> SessionLimitsView {
        let policy = self
            .policy
            .filter(|policy| policy.context_window_tokens() > 0);
        // The largest value of a type means "no limit".
        let ceiling = self.ceiling;
        let (used_rounds, used_tokens, used_seconds) = match self.usage.ended() {
            TurnUsage::Ended {
                rounds,
                tokens,
                took,
            } => (Some(rounds), Some(tokens), Some(took.as_secs())),
            _ => (None, None, None),
        };
        SessionLimitsView {
            window_tokens: policy.map(|policy| policy.context_window_tokens()),
            threshold_tokens: policy.map(|policy| policy.effective_compact_threshold_tokens()),
            default_threshold_tokens: policy
                .map(|policy| policy.default_compact_threshold_tokens()),
            reserve_tokens: policy.map(|policy| policy.output_reserve_tokens()),
            ceiling_rounds: ceiling
                .map(|limits| limits.max_model_rounds)
                .filter(|rounds| *rounds != u32::MAX),
            ceiling_tokens: ceiling
                .map(|limits| limits.max_output_tokens_total)
                .filter(|tokens| *tokens != u64::MAX),
            // Never 0: a ceiling below a minute still admits the smallest
            // value, and the shorter time wins anyway.
            ceiling_minutes: ceiling
                .and_then(|limits| u32::try_from(limits.wall_time.as_secs() / 60).ok())
                .map(|minutes| minutes.max(1)),
            used_rounds,
            used_tokens,
            used_seconds,
            used_agents_tokens: agents_tokens,
            last_compaction: self.last_compaction,
            delegation: Some(self.delegation),
        }
    }
}

/// The factory's turn limits narrowed by the user's: per field the lower one
/// holds. Without a user value the ceiling stays exactly as it is.
fn narrowed_limits(ceiling: Option<TurnLimits>, user: &SessionLimits) -> Option<TurnLimits> {
    if user.turn_rounds.is_none() && user.turn_tokens.is_none() && user.turn_minutes.is_none() {
        return ceiling;
    }
    let mut limits = ceiling.unwrap_or_else(TurnLimits::unlimited);
    if let Some(rounds) = user.turn_rounds {
        limits.max_model_rounds = limits.max_model_rounds.min(rounds);
    }
    if let Some(tokens) = user.turn_tokens {
        limits.max_output_tokens_total = limits.max_output_tokens_total.min(tokens);
    }
    if let Some(minutes) = user.turn_minutes {
        let wall_time = Duration::from_secs(u64::from(minutes).saturating_mul(60));
        limits.wall_time = limits.wall_time.min(wall_time);
    }
    Some(limits)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AdmissionState {
    generation: u64,
    admission: Option<ExecutionAdmission>,
}

/// [`CoreRuntime`] over `harw-core`: `run_turn_durable` for turns,
/// `resume_after_approval` for resumes.
pub struct HarwCoreRuntime {
    factory: Arc<dyn CoreSessionFactory>,
    admissions: Mutex<HashMap<SessionId, AdmissionState>>,
    approvals: ApprovalStore,
    slots: Mutex<SlotMap>,
    models: Mutex<HashMap<SessionId, String>>,
    /// Live sink of every session and what its child agents reported there.
    /// Leaf lock, like the tables below.
    links: Mutex<HashMap<SessionId, Arc<ChildLink>>>,
    /// Child-agent spawner of every built session (global agent views).
    spawners: Mutex<HashMap<SessionId, Arc<harw_core::ManagedAgentSpawner>>>,
    /// Job ledger of every published session that has one, reachable without
    /// waiting for its slot.
    ledgers: Mutex<HashMap<SessionId, Arc<ChildLedger>>>,
    /// Settings for the next turn start; they outlive the cached slot.
    selections: Mutex<HashMap<SessionId, Selection>>,
    /// Leaf lock: never held across an await or while taking another lock.
    /// An entry outlives the cached slot.
    limits_view: Mutex<HashMap<SessionId, LimitsSnapshot>>,
    /// Approvals the child agents of all sessions wait for.
    child_approvals: Arc<ChildApprovals>,
    /// Agent definition chosen per session; no entry = the default root.
    /// Written only under the admission lock.
    agents: Mutex<HashMap<SessionId, String>>,
    /// Finished results outside the current mailboxes, until a turn has taken
    /// them.
    carried: Arc<Carried>,
    /// Sessions whose next turn starts with a person's message. Leaf lock.
    human_prompts: Mutex<HashSet<SessionId>>,
}

impl std::fmt::Debug for HarwCoreRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarwCoreRuntime").finish_non_exhaustive()
    }
}

impl HarwCoreRuntime {
    /// Runtime over `factory`; approvals are recorded under `sessions_root`.
    #[must_use]
    pub fn new(factory: Arc<dyn CoreSessionFactory>, sessions_root: &std::path::Path) -> Self {
        Self {
            factory,
            admissions: Mutex::new(HashMap::new()),
            approvals: ApprovalStore::new(sessions_root),
            slots: Mutex::new(HashMap::new()),
            models: Mutex::new(HashMap::new()),
            links: Mutex::new(HashMap::new()),
            spawners: Mutex::new(HashMap::new()),
            ledgers: Mutex::new(HashMap::new()),
            selections: Mutex::new(HashMap::new()),
            limits_view: Mutex::new(HashMap::new()),
            child_approvals: Arc::default(),
            agents: Mutex::new(HashMap::new()),
            carried: Arc::default(),
            human_prompts: Mutex::new(HashSet::new()),
        }
    }

    /// Whether a person wrote the message of the turn that starts now. The
    /// note holds for one turn.
    fn take_prompt_origin(&self, session: &SessionId) -> bool {
        self.human_prompts
            .lock()
            .is_ok_and(|mut prompts| prompts.remove(session))
    }

    fn note_spawner(
        &self,
        session: &SessionId,
        spawner: Option<Arc<harw_core::ManagedAgentSpawner>>,
    ) {
        if let Ok(mut spawners) = self.spawners.lock() {
            match spawner {
                Some(spawner) => {
                    spawners.insert(session.clone(), spawner);
                }
                None => {
                    spawners.remove(session);
                }
            }
        }
    }

    fn note_ledger(&self, session: &SessionId, ledger: Option<Arc<ChildLedger>>) {
        if let Ok(mut ledgers) = self.ledgers.lock() {
            match ledger {
                Some(ledger) => {
                    ledgers.insert(session.clone(), ledger);
                }
                None => {
                    ledgers.remove(session);
                }
            }
        }
    }

    /// Check the existing in-memory child lease under the specified hosted
    /// session. Ingress must never hydrate a controller from peer data.
    #[must_use]
    pub fn admits_sealed_child_info(
        &self,
        session: &SessionId,
        child: &SessionId,
        parent: &SessionId,
    ) -> bool {
        self.spawners.lock().is_ok_and(|spawners| {
            spawners
                .get(session)
                .is_some_and(|spawner| spawner.admits_sealed_child_info(session, child, parent))
        })
    }

    /// The caller holds the matching owner, attempt and channel grants.
    /// Route only to a currently admitted direct parent in this runtime.
    pub fn begin_attempt_question(
        &self,
        session: &SessionId,
        child: &SessionId,
        parent: &SessionId,
        text: &str,
    ) -> Option<harw_core::child_comms::AttemptQuestion> {
        self.spawners
            .lock()
            .ok()?
            .get(session)?
            .begin_attempt_question(session, child, parent, text)
    }

    pub fn sealed_child_info_digest(
        &self,
        session: &SessionId,
        child: &SessionId,
        parent: &SessionId,
        info: &harw_protocol::e2ee::child_info::SealedChildInfo<'_>,
    ) -> Option<harw_types::ContentDigest> {
        self.spawners
            .lock()
            .ok()?
            .get(session)?
            .sealed_child_info_digest(session, child, parent, info)
    }

    /// Commit authenticated information to the hosted session's current
    /// controller. Runtime replacement and forgetting share this lock.
    pub fn post_sealed_child_info(
        &self,
        session: &SessionId,
        child: &SessionId,
        parent: &SessionId,
        info: &harw_protocol::e2ee::child_info::SealedChildInfo<'_>,
        expected_digest: harw_types::ContentDigest,
    ) -> bool {
        self.spawners.lock().is_ok_and(|spawners| {
            spawners.get(session).is_some_and(|spawner| {
                spawner.post_sealed_child_info(session, child, parent, info, expected_digest)
            })
        })
    }

    /// Read exact committed recipient evidence from the configured archive.
    /// A live mailbox or session projection cannot satisfy this check.
    pub async fn has_committed_child_info(
        &self,
        child: &SessionId,
        parent: &SessionId,
        id: &ItemId,
        expected_digest: harw_types::ContentDigest,
    ) -> Result<bool, DriverBridgeError> {
        let store = self.factory.archive_state_store().ok_or_else(|| {
            DriverBridgeError::Runtime("sealed child information archive unavailable".into())
        })?;
        store
            .has_archived_child_info(parent, child, id, expected_digest)
            .await
            .map_err(|error| {
                DriverBridgeError::Runtime(format!("sealed child information archive: {error}"))
            })
    }

    /// The hosted session whose subtree the child agent `agent` belongs to.
    #[must_use]
    pub fn root_of_agent(&self, agent: &SessionId) -> Option<SessionId> {
        let spawners: Vec<_> = self
            .spawners
            .lock()
            .ok()?
            .iter()
            .map(|(session, spawner)| (session.clone(), Arc::clone(spawner)))
            .collect();
        spawners
            .into_iter()
            .find(|(session, spawner)| spawner.owns_descendant(session, agent))
            .map(|(session, _)| session)
    }

    fn spawner_of(&self, session: &SessionId) -> Option<Arc<harw_core::ManagedAgentSpawner>> {
        self.spawners.lock().ok()?.get(session).cloned()
    }

    /// The shared live-sink cell of `session` and its child reports (fresh and
    /// unshared when the table is poisoned).
    fn link(&self, session: &SessionId) -> Arc<ChildLink> {
        match self.links.lock() {
            Ok(mut table) => Arc::clone(table.entry(session.clone()).or_default()),
            Err(_) => Arc::default(),
        }
    }

    fn agent_choice(&self, session: &SessionId) -> Result<Option<String>, DriverBridgeError> {
        Ok(self
            .agents
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("agent table poisoned".into()))?
            .get(session)
            .cloned())
    }

    /// Take the cached core of `session` out of service: stop its child
    /// agents, refuse what they wait for and keep their finished results for
    /// the next turn. Without a cached core only waiting approvals are left.
    /// The agents stopped here are marked first, so that their end is recorded
    /// as part of the replacement and wakes nobody.
    ///
    /// The caller holds the admission table and has made an in-flight
    /// hydration unpublishable.
    fn retire(&self, session: &SessionId) -> Result<(), DriverBridgeError> {
        let retired = self.slots()?.remove(session);
        let spawner = self
            .spawners
            .lock()
            .ok()
            .and_then(|mut spawners| spawners.remove(session));
        let ledger = self
            .ledgers
            .lock()
            .ok()
            .and_then(|mut ledgers| ledgers.remove(session));
        if let Some(spawner) = spawner {
            spawner.detach_child_approval_broker();
            if let Some(ledger) = ledger {
                ledger.mark_replaced(&spawner);
            }
            children::cancel_descendants(&spawner, session, CancelReason::Parent);
            self.carried.keep(
                session,
                handoffs::retired(
                    spawner.background_children(),
                    spawner.child_comms(),
                    session,
                ),
            );
        }
        let refused = self.child_approvals.reject_all(session);
        // Not from here: this runs under the host's slot lock.
        if !refused.is_empty()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let sink = Arc::clone(&self.link(session).sink);
            runtime.spawn(async move {
                let sink = sink.lock().ok().and_then(|cell| cell.clone());
                if let Some(sink) = sink {
                    for request in refused {
                        sink.emit(DriverEvent::ChildApprovalClosed { request });
                    }
                }
            });
        }
        drop(retired);
        // The next core announces what still waits, so that the chat goes on.
        if self.carried.wakes(session) {
            self.link(session).forget_reported();
        }
        Ok(())
    }

    fn carried_results(&self, session: &SessionId) -> Vec<Handoff> {
        self.carried.waiting(session)
    }

    fn slots(&self) -> Result<MutexGuard<'_, SlotMap>, DriverBridgeError> {
        self.slots
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("session table poisoned".to_owned()))
    }

    fn note_model(&self, session: &SessionId, model: Option<&ModelId>) {
        if let (Some(model), Ok(mut models)) = (model, self.models.lock()) {
            models.insert(session.clone(), model.as_str().to_owned());
        }
    }

    fn selections(
        &self,
    ) -> Result<MutexGuard<'_, HashMap<SessionId, Selection>>, DriverBridgeError> {
        self.selections
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("selection table poisoned".into()))
    }

    /// Change the limits snapshot of a loaded session.
    fn note_limits(&self, session: &SessionId, change: impl FnOnce(&mut LimitsSnapshot)) {
        if let Ok(mut views) = self.limits_view.lock()
            && let Some(view) = views.get_mut(session)
        {
            change(view);
        }
    }

    /// Start the snapshot of a newly built core. What is known about earlier
    /// turns stays; the count of child tokens belonged to the old core.
    fn publish_limits(
        &self,
        session: &SessionId,
        policy: Option<AutoCompactPolicy>,
        ceiling: Option<TurnLimits>,
        delegation: bool,
    ) {
        let factory_percent = policy.and_then(|policy| policy.user_threshold_percent());
        if let Ok(mut views) = self.limits_view.lock() {
            let (usage, last_compaction) = match views.remove(session) {
                Some(old) => (old.usage.ended(), old.last_compaction),
                None => (TurnUsage::Unknown, None),
            };
            views.insert(
                session.clone(),
                LimitsSnapshot {
                    policy,
                    factory_percent,
                    ceiling,
                    usage,
                    last_compaction,
                    delegation,
                    order_begun: false,
                },
            );
        }
    }

    /// Record one setting of `session` for its next turn start.
    fn select(
        &self,
        session: &SessionId,
        record: impl FnOnce(&mut Selection),
    ) -> Result<(), DriverBridgeError> {
        record(self.selections()?.entry(session.clone()).or_default());
        Ok(())
    }

    /// The selections without the mode, which waits for a turn.
    fn sticky_selection(&self, session: &SessionId) -> Result<Selection, DriverBridgeError> {
        Ok(self
            .selections()?
            .get(session)
            .map(|selection| Selection {
                model: selection.model.clone(),
                effort: selection.effort,
                mode: None,
                limits: selection.limits,
            })
            .unwrap_or_default())
    }

    /// The selections for a turn that starts now. Model, effort and limits
    /// stay recorded for a later rehydrated slot; the mode is handed out once.
    fn take_selection(&self, session: &SessionId) -> Result<Selection, DriverBridgeError> {
        Ok(self
            .selections()?
            .get_mut(session)
            .map(|selection| Selection {
                model: selection.model.clone(),
                effort: selection.effort,
                mode: selection.mode.take(),
                limits: selection.limits,
            })
            .unwrap_or_default())
    }

    /// Bring model, effort and limits of `selection` into `slot`.
    fn apply_selection(&self, session_id: &SessionId, slot: &mut Slot, selection: Selection) {
        let Selection {
            model,
            effort,
            limits,
            mode: _,
        } = selection;
        // Only a new selection is applied: repeating the old one every turn
        // would overwrite a change made inside the session.
        if model.is_some() && model != slot.applied_model {
            slot.core.session.set_active_model(model.clone());
            slot.applied_model = model;
        }
        if effort.is_some() && effort != slot.applied_effort {
            slot.core.session.set_reasoning_effort(effort);
            slot.applied_effort = effort;
        }
        if let Some(limits) = limits {
            let session = &mut slot.core.session;
            // Always from the ceiling, so a raised limit is not kept down by
            // the one before.
            session.set_default_turn_limits(narrowed_limits(slot.ceiling, &limits));
            if let Some(policy) = session.auto_compact().copied() {
                let percent = limits.compact_percent.or(slot.factory_percent);
                session.set_auto_compact(Some(policy.with_user_threshold_percent(percent)));
            }
            slot.limits = limits;
        }
        self.note_policy(session_id, slot);
    }

    fn note_policy(&self, session_id: &SessionId, slot: &Slot) {
        let policy = slot.core.session.auto_compact().copied();
        self.note_limits(session_id, |view| view.policy = policy);
    }

    /// Put the user's token limit on the turn, start the shared budget of its
    /// child agents and count from here. Only for a new user turn: a resumed
    /// one keeps its budgets.
    fn begin_turn_budget(
        &self,
        session_id: &SessionId,
        slot: &Slot,
        mut control: TurnControl,
    ) -> TurnControl {
        if let Some(tokens) = slot.limits.turn_tokens {
            control = control.with_token_budget(TurnTokenBudget::new(tokens, 0));
        }
        let started = Instant::now();
        if let Some(spawner) = &slot.core.spawner {
            // Without limits too: the order of the turn before must not go on.
            spawner.begin_root_order(
                session_id,
                RootOrderLimits {
                    max_tokens: slot.limits.agents_tokens,
                    deadline: slot
                        .core
                        .session
                        .default_turn_limits()
                        .and_then(|limits| started.checked_add(limits.wall_time)),
                },
            );
        }
        let usage = TurnUsage::Live {
            control: Box::new(control.clone()),
            started,
        };
        let order_begun = slot.core.spawner.is_some();
        self.note_limits(session_id, |view| {
            view.usage = usage;
            view.order_begun = order_begun;
        });
        control
    }

    /// Give back a mode that did not become durable, unless a newer one was
    /// selected meanwhile.
    fn return_mode(&self, session: &SessionId, mode: InteractionMode) {
        if let Ok(mut selections) = self.selections()
            && let Some(selection) = selections.get_mut(session)
        {
            selection.mode.get_or_insert(mode);
        }
    }

    /// Bring the recorded selections into `slot` before a turn starts and make
    /// a changed mode durable. Only for `run_turn`: a parked turn is not a
    /// turn boundary.
    ///
    /// # Errors
    /// [`DriverBridgeError::Core`] when the mode could not be persisted. The
    /// turn must not start then; the next one tries again.
    async fn start_turn(
        &self,
        session_id: &SessionId,
        slot: &mut Slot,
        rewrites_history: bool,
    ) -> Result<(), DriverBridgeError> {
        let selection = self.take_selection(session_id)?;
        let mode = selection.mode;
        self.apply_selection(session_id, slot, selection);
        if let Some(mode) = mode
            && mode != slot.core.session.mode()
        {
            slot.core.session.set_mode(mode);
        }
        slot.taken_mode = mode;
        let current = slot.core.session.mode();
        // A transcript must not start with a state record, and an exact
        // rewrite owns the transcript shape: both wait for the turn's end.
        let has_user_message = has_user_message(&slot.core.session);
        if current == slot.persisted_mode || rewrites_history || !has_user_message {
            return Ok(());
        }
        if let Err(error) = slot
            .core
            .session
            .persist_state(slot.core.store.as_ref())
            .await
        {
            // The slot keeps the mode, but may be forgotten before the retry.
            if let Some(mode) = slot.taken_mode.take() {
                self.return_mode(session_id, mode);
            }
            return Err(DriverBridgeError::Core(format!(
                "could not persist session state: {error}"
            )));
        }
        slot.persisted_mode = current;
        Ok(())
    }

    /// End a leg with [`finish_leg`]. When the turn is over but its selected
    /// mode is still not durable, only the slot knows that mode: record it
    /// again, so that a rehydrated core does not start in an older one.
    async fn end_leg(
        &self,
        session_id: &SessionId,
        slot: &mut Slot,
        result: Result<CoreOutcome, CoreError>,
    ) -> Result<CoreOutcome, DriverBridgeError> {
        let result = finish_leg(&slot.core, &mut slot.persisted_mode, result).await;
        let parked = matches!(
            result,
            Ok(CoreOutcome::AwaitingApproval { .. } | CoreOutcome::AwaitingChild { .. })
        );
        if !parked
            && let Some(mode) = slot.taken_mode.take()
            && slot.core.session.mode() == mode
            && slot.persisted_mode != mode
        {
            self.return_mode(session_id, mode);
        }
        self.note_policy(session_id, slot);
        if !parked {
            self.note_limits(session_id, |view| {
                let usage = std::mem::replace(&mut view.usage, TurnUsage::Unknown);
                view.usage = usage.ended();
            });
        }
        if matches!(result, Ok(CoreOutcome::Completed)) && std::mem::take(&mut slot.title_due) {
            start_title(&mut slot.core);
        }
        result
    }

    /// The slot of `session_id`, built and hydrated on first use (also after
    /// a host restart, when only the durable transcript survived).
    async fn slot(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
    ) -> Result<Arc<tokio::sync::Mutex<Slot>>, DriverBridgeError> {
        if let Some(slot) = self.slots()?.get(session_id) {
            return Ok(Arc::clone(slot));
        }
        let (event_tx, session_events) = mpsc::unbounded_channel();
        let (turn_tx, turn_events) = mpsc::unbounded_channel();
        let (admission, agent) = {
            let admissions = self
                .admissions
                .lock()
                .map_err(|_| DriverBridgeError::Runtime("admission table poisoned".into()))?;
            (
                admissions.get(session_id).cloned(),
                self.agent_choice(session_id)?,
            )
        };
        // A recorded rollback is not a never-admitted legacy session. Never
        // recreate a wider legacy runtime from the durable tombstone.
        if admission
            .as_ref()
            .is_some_and(|state| state.admission.is_none())
        {
            return Err(DriverBridgeError::Runtime(
                "session admission was discarded; trusted re-admission required".into(),
            ));
        }
        let wiring = SessionWiring {
            event_tx,
            turn_tx,
            agent: agent.clone(),
        };
        let factory = Arc::clone(&self.factory);
        let id = session_id.clone();
        let title = title.map(str::to_owned);
        let execution = admission.as_ref().and_then(|state| state.admission.clone());
        // Building the runtime reads workspace configuration and trusted policy from disk.
        // Leave socket handling and heartbeat timers on the async workers.
        let mut core = tokio::task::spawn_blocking(move || match execution {
            Some(execution) => {
                factory.build_with_execution(&id, title.as_deref(), wiring, &execution)
            }
            None => factory.build(&id, title.as_deref(), wiring),
        })
        .await
        .map_err(|error| {
            DriverBridgeError::Runtime(format!("session builder stopped: {error}"))
        })??;
        core.session
            .hydrate_from_store(core.store.as_ref())
            .await
            .map_err(|error| DriverBridgeError::Core(format!("hydrate: {error}")))?;
        let persisted_mode = core.session.mode();
        // A selection still waiting for its turn is newer than the default
        // the factory put into the rebuilt session.
        let selected = self.sticky_selection(session_id)?;
        let ceiling = core.session.default_turn_limits();
        let delegation = core.spawner.is_some();
        let policy = core.session.auto_compact().copied();
        let submitter = core.session.registry().agent_job_submitter().cloned();
        let ledger = ChildLedger::of(&core).map(Arc::new);
        // Hydration awaits external storage. Admission may have changed while
        // it ran; never publish a legacy/wider core under a newer admission.
        // Keep the admission lock through insertion (the same lock order as
        // prepare_execution) so installation and publication are atomic.
        let admissions = self
            .admissions
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("admission table poisoned".into()))?;
        if admissions.get(session_id) != admission.as_ref() {
            return Err(DriverBridgeError::Runtime(
                "execution admission changed during session hydration; retry with current authority".into(),
            ));
        }
        // A session without an admission has no generation that would tell.
        if self.agent_choice(session_id)? != agent {
            return Err(DriverBridgeError::Runtime(
                "agent selection changed during session hydration; retry".into(),
            ));
        }
        let published = match self.slots()?.entry(session_id.clone()) {
            // Another build won: this core must not leave a trace.
            Entry::Occupied(winner) => return Ok(Arc::clone(winner.get())),
            Entry::Vacant(vacant) => {
                self.publish_limits(session_id, policy, ceiling, delegation);
                if let Some(limits) = selected.limits {
                    self.note_limits(session_id, |view| view.narrow(&limits));
                }
                self.note_model(
                    session_id,
                    selected.model.as_ref().or(core.session.active_model()),
                );
                self.note_spawner(session_id, core.spawner.clone());
                self.note_ledger(session_id, ledger.clone());
                let link = self.link(session_id);
                let live = core.session.agent_events().map(|hub| {
                    LiveForwarder(
                        tokio::spawn(forward_live(
                            hub.subscribe(),
                            session_id.clone(),
                            Arc::clone(&link.sink),
                        ))
                        .abort_handle(),
                    )
                });
                let results = core.spawner.as_ref().map(|spawner| {
                    self.attach_broker(session_id, spawner, &core.session, &link);
                    LiveForwarder(
                        tokio::spawn(children::watch_results(
                            Arc::clone(spawner.background_children()),
                            Arc::clone(spawner.child_comms()),
                            Arc::clone(&self.carried),
                            session_id.clone(),
                            Arc::clone(&link),
                        ))
                        .abort_handle(),
                    )
                });
                let handoffs = core.spawner.as_ref().zip(ledger).map(|(spawner, ledger)| {
                    LiveForwarder(
                        tokio::spawn(handoffs::watch_ledger(
                            ledger,
                            Arc::clone(spawner.background_children()),
                            Arc::clone(&self.carried),
                            Arc::clone(&link),
                        ))
                        .abort_handle(),
                    )
                });
                Arc::clone(vacant.insert(Arc::new(tokio::sync::Mutex::new(Slot {
                    core,
                    session_events,
                    turn_events,
                    _live: live,
                    _results: results,
                    _handoffs: handoffs,
                    _recheck: None,
                    persisted_mode,
                    taken_mode: None,
                    applied_model: None,
                    applied_effort: None,
                    ceiling,
                    factory_percent: policy.and_then(|policy| policy.user_threshold_percent()),
                    limits: SessionLimits::default(),
                    title_due: false,
                }))))
            }
        };
        drop(admissions);
        // Earlier jobs of this session may run again only now that their
        // approvals and results have a way to the host.
        if let Some(submitter) = submitter {
            submitter.start_recovery();
        }
        Ok(published)
    }

    /// Without an approval actor nobody could answer: the broker stays away
    /// and every approval of a child is refused.
    fn attach_broker(
        &self,
        session_id: &SessionId,
        spawner: &harw_core::ManagedAgentSpawner,
        session: &AgentSession,
        link: &ChildLink,
    ) {
        let actor = session
            .spawn_context()
            .and_then(|context| context.approval_actor.clone());
        if let Some(actor) = actor {
            spawner.attach_child_approval_broker(Arc::new(HostedApprovalBroker {
                root: session_id.clone(),
                actor,
                store: self.approvals.clone(),
                sink: Arc::clone(&link.sink),
                waiting: Arc::clone(&self.child_approvals),
            }));
        }
    }

    /// The carried results of `session_id` its transcript does not hold yet.
    /// The caller holds the slot, so no turn writes meanwhile; a result that is
    /// added later waits for the next turn. This is what keeps a result from
    /// being delivered twice.
    ///
    /// Without a journal there is nothing to compare with. If the journal
    /// cannot be read, every result stays carried and none is handed out; the
    /// host hears of them again once it can be read.
    async fn undelivered(&self, session_id: &SessionId, slot: &mut Slot) -> Vec<Handoff> {
        let carried = self.carried_results(session_id);
        if carried.is_empty() {
            return carried;
        }
        let Some((root, _)) = slot.core.store.archive_journal_binding(session_id) else {
            return carried;
        };
        let Some(evidence) = handoffs::evidence(root.clone(), session_id.clone()).await else {
            tracing::warn!("session driver: agent results wait; the transcript cannot be read");
            slot._recheck = Some(LiveForwarder(
                tokio::spawn(handoffs::announce_when_readable(
                    root,
                    session_id.clone(),
                    Arc::clone(&self.carried),
                    self.link(session_id),
                ))
                .abort_handle(),
            ));
            return Vec::new();
        };
        let (delivered, left): (Vec<_>, Vec<_>) = carried
            .into_iter()
            .partition(|handoff| evidence.covers(handoff));
        let delivered: Vec<ItemId> = delivered
            .iter()
            .map(|handoff| handoff.id().clone())
            .collect();
        self.carried.settle(session_id, &delivered);
        left
    }

    async fn existing_slot(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<tokio::sync::Mutex<Slot>>, DriverBridgeError> {
        self.slot(session_id, None).await
    }
}

/// Bump the generation of a recorded admission, so that an in-flight hydration
/// cannot publish its core. Never creates an entry: one without an admission
/// is the tombstone of a discarded session.
fn bump_generation(
    admissions: &mut HashMap<SessionId, AdmissionState>,
    session: &SessionId,
) -> Result<(), DriverBridgeError> {
    if let Some(state) = admissions.get_mut(session) {
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| DriverBridgeError::Runtime("admission generation exhausted".into()))?;
    }
    Ok(())
}

/// Reports the start of each model call of one leg.
struct ObservedModel<'a> {
    inner: &'a dyn ModelProvider,
    events: &'a CoreEvents,
}

impl ModelProvider for ObservedModel<'_> {
    fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            // `drive` first forwards the turn events that are already queued.
            tokio::task::yield_now().await;
            // Sending the kind of provider needs a core method that does not
            // exist yet.
            let _ = self.events.send(CoreEvent::ProviderRequest(None));
            self.inner.respond(request).await
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }

    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }

    fn pacing_wait(&self) -> Option<Duration> {
        self.inner.pacing_wait()
    }

    fn active_model_limits(&self, session: &SessionId) -> Option<harw_core::ActiveModelLimits> {
        self.inner.active_model_limits(session)
    }
}

/// Drive `leg` while forwarding the session's event channels into `events`.
/// `observe` sees every turn event first.
async fn drive<F>(
    leg: F,
    session_events: &mut mpsc::UnboundedReceiver<SessionEvent>,
    turn_events: &mut mpsc::UnboundedReceiver<TurnEvent>,
    events: &CoreEvents,
    observe: &(dyn Fn(&TurnEvent) + Send + Sync),
) -> F::Output
where
    F: Future,
{
    let mut leg = std::pin::pin!(leg);
    let output = loop {
        tokio::select! {
            biased;
            Some(event) = turn_events.recv() => {
                observe(&event);
                let _ = events.send(CoreEvent::Turn(event));
            }
            Some(event) = session_events.recv() => {
                let _ = events.send(CoreEvent::Session(event));
            }
            output = &mut leg => break output,
        }
    };
    while let Ok(event) = turn_events.try_recv() {
        observe(&event);
        let _ = events.send(CoreEvent::Turn(event));
    }
    while let Ok(event) = session_events.try_recv() {
        let _ = events.send(CoreEvent::Session(event));
    }
    output
}

/// Keep the cause of a failed model call. The reason leaves out what the label
/// of the cause already says.
fn leg_error(error: CoreError) -> DriverBridgeError {
    let failure = match error {
        CoreError::Model(failure) => failure,
        other => return DriverBridgeError::Core(other.to_string()),
    };
    let (cause, inner) = match &failure {
        ModelError::Auth { message } => (FailureCause::ProviderAuth, Some(message)),
        ModelError::QuotaExceeded { .. } => (FailureCause::Quota, None),
        ModelError::ContextLength { .. } => (FailureCause::ContextLength, None),
        ModelError::ImageLimit { message } => (FailureCause::Refusal, Some(message)),
        ModelError::Refusal { detail } => (FailureCause::Refusal, detail.as_ref()),
        ModelError::RequestFailed(message) => (FailureCause::RequestFailed, Some(message)),
        _ => (FailureCause::RequestFailed, None),
    };
    let reason = inner
        .filter(|text| !text.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| failure.to_string());
    DriverBridgeError::Model { cause, reason }
}

fn has_user_message(session: &AgentSession) -> bool {
    session
        .history()
        .items()
        .iter()
        .any(|item| matches!(item, TurnItem::UserMessage(_)))
}

/// Hand the first user message to the title job, at most once per core. A
/// message without text (only files or images) starts none.
fn start_title(core: &mut CoreSession) {
    let Some(job) = core.title_job.take() else {
        return;
    };
    let first_message = core
        .session
        .history()
        .items()
        .iter()
        .find_map(|item| match item {
            TurnItem::UserMessage(message) => Some(
                message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
        .unwrap_or_default();
    if first_message.trim().is_empty() {
        return;
    }
    job(TitlePrompt {
        first_message,
        model: core
            .session
            .active_model()
            .map(|model| model.as_str().to_owned()),
    });
}

/// Map the end of a leg and persist a mode the finished turn left behind.
///
/// A parked leg is not a turn end. After a store error or a rejected turn the
/// ownership of the transcript is uncertain, so nothing is written either. A
/// failed write is only logged: the turn already happened, and an error here
/// would invite a second submission.
async fn finish_leg(
    core: &CoreSession,
    persisted_mode: &mut InteractionMode,
    result: Result<CoreOutcome, CoreError>,
) -> Result<CoreOutcome, DriverBridgeError> {
    let settled = match &result {
        Ok(outcome) => !matches!(
            outcome,
            CoreOutcome::AwaitingApproval { .. } | CoreOutcome::AwaitingChild { .. }
        ),
        Err(error) => !matches!(
            error,
            CoreError::SessionStore(_) | CoreError::TurnRejected(_)
        ),
    };
    let result = result.map_err(leg_error);
    let mode = core.session.mode();
    if settled && mode != *persisted_mode {
        match core.session.persist_state(core.store.as_ref()).await {
            Ok(()) => *persisted_mode = mode,
            Err(error) => tracing::warn!(
                session = %core.session.id().as_str(),
                %error,
                "session driver: session mode not persisted after the turn"
            ),
        }
    }
    result
}

impl CoreRuntime for HarwCoreRuntime {
    fn work_execution(
        &self,
        session: &SessionId,
    ) -> Option<(std::num::NonZeroU64, ExecutionAdmission)> {
        let admissions = self.admissions.try_lock().ok()?;
        let state = admissions.get(session)?;
        Some((
            std::num::NonZeroU64::new(state.generation)?,
            state.admission.clone()?,
        ))
    }

    fn archive_state_store(&self) -> Option<&dyn StateStore> {
        self.factory.archive_state_store()
    }

    fn prepare_execution(
        &self,
        session_id: &SessionId,
        admission: ExecutionAdmission,
    ) -> Result<(), DriverBridgeError> {
        let mut admissions = self
            .admissions
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("admission table poisoned".into()))?;
        let previous = admissions
            .get(session_id)
            .and_then(|state| state.admission.as_ref());
        if previous == Some(&admission) {
            return Ok(());
        }
        if previous.is_some() {
            // The recorded admission stays, but nothing goes on under it.
            bump_generation(&mut admissions, session_id)?;
            self.retire(session_id)?;
            return Err(DriverBridgeError::Runtime(
                "creator authority changed; cached runtime cannot safely reuse its permissions"
                    .into(),
            ));
        }
        // Recovery may already have hydrated a dedicated-host session for
        // transcript/approval inspection. Rehydrate it with trusted authority
        // before allowing new effects; the persisted record grants no rights.
        let generation = admissions
            .get(session_id)
            .map_or(0, |state| state.generation)
            .checked_add(1)
            .ok_or_else(|| DriverBridgeError::Runtime("admission generation exhausted".into()))?;
        self.retire(session_id)?;
        admissions.insert(
            session_id.clone(),
            AdmissionState {
                generation,
                admission: Some(admission),
            },
        );
        Ok(())
    }

    fn discard_unpublished_session(&self, session_id: &SessionId) -> Result<(), DriverBridgeError> {
        let mut admissions = self
            .admissions
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("admission table poisoned".into()))?;
        let generation = admissions
            .get(session_id)
            .map_or(0, |state| state.generation)
            .checked_add(1)
            .ok_or_else(|| DriverBridgeError::Runtime("admission generation exhausted".into()))?;
        self.retire(session_id)?;
        // Keep a tombstone so an older asynchronous hydration cannot publish
        // after rollback (including the None -> scoped -> None ABA case).
        admissions.insert(
            session_id.clone(),
            AdmissionState {
                generation,
                admission: None,
            },
        );
        self.models
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("model table poisoned".into()))?
            .remove(session_id);
        if let Ok(mut links) = self.links.lock() {
            links.remove(session_id);
        }
        if let Ok(mut agents) = self.agents.lock() {
            agents.remove(session_id);
        }
        self.carried.forget(session_id);
        drop(admissions);
        self.take_prompt_origin(session_id);
        self.selections()?.remove(session_id);
        if let Ok(mut views) = self.limits_view.lock() {
            views.remove(session_id);
        }
        Ok(())
    }

    fn forget_session(&self, session_id: &SessionId) -> Result<(), DriverBridgeError> {
        // Same lock order as prepare_execution: admissions before slots.
        let mut admissions = self
            .admissions
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("admission table poisoned".into()))?;
        // Bump the generation so an in-flight hydration cannot publish the
        // forgotten core; the admission itself stays (no tombstone).
        bump_generation(&mut admissions, session_id)?;
        self.retire(session_id)?;
        // `selections` stays: the operator chose those settings for the next
        // turn, which runs on the rehydrated core. So does `limits_view`: the
        // last turn is still the last turn.
        Ok(())
    }

    fn open_session<'a>(
        &'a self,
        session_id: &'a SessionId,
        title: Option<&'a str>,
    ) -> CoreFuture<'a, ()> {
        Box::pin(async move { self.slot(session_id, title).await.map(|_| ()) })
    }

    fn committed_fork_head<'a>(
        &'a self,
        new: &'a SessionId,
        source: &'a SessionId,
    ) -> CoreFuture<'a, Option<u64>> {
        Box::pin(async move {
            // Cloud and embedded LocalHost share the factory's StateStore.
            // The fresh destination has no inference; the source runtime
            // need not even have a cached core. Separate stores yield None.
            let target = self.slot(new, None).await?;
            let store = Arc::clone(&target.lock().await.core.store);
            store
                .committed_fork_head(source)
                .map_err(|error| DriverBridgeError::Core(error.to_string()))
        })
    }

    fn seed_fork_history<'a>(
        &'a self,
        new: &'a SessionId,
        items: Vec<harw_protocol::items::TurnItem>,
    ) -> CoreFuture<'a, u64> {
        Box::pin(async move {
            let target_slot = self.slot(new, None).await?;
            let mut guard = target_slot.lock().await;
            if !guard.core.session.history().items().is_empty()
                || guard
                    .core
                    .store
                    .committed_fork_head(new)
                    .map_err(|error| DriverBridgeError::Core(error.to_string()))?
                    .is_some()
                || items.iter().any(|item| {
                    !matches!(
                        item,
                        harw_protocol::items::TurnItem::UserMessage(_)
                            | harw_protocol::items::TurnItem::AssistantMessage(_)
                    )
                })
            {
                return Err(DriverBridgeError::Runtime(
                    "fork destination is not a fresh chat".into(),
                ));
            }
            let seed = harw_core::ConversationHistory::from_items(items);
            guard
                .core
                .store
                .save_history(new, &seed)
                .await
                .map_err(|error| DriverBridgeError::Core(error.to_string()))?;
            let head = guard
                .core
                .store
                .committed_fork_head(new)
                .map_err(|error| DriverBridgeError::Core(error.to_string()))?
                .ok_or_else(|| DriverBridgeError::Core("fork seed cursor unavailable".into()))?;
            *guard.core.session.history_mut() = seed;
            Ok(head)
        })
    }

    fn run_turn<'a>(
        &'a self,
        session_id: &'a SessionId,
        mut input: CoreTurnInput,
        events: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome> {
        Box::pin(async move {
            let slot = self.existing_slot(session_id).await?;
            let mut guard = slot.lock().await;
            // The core refuses such a turn without a history, and without a
            // result there is nothing to say.
            if input.background_only
                && (guard.core.session.history().is_empty()
                    || !self.has_background_results(session_id))
            {
                return Ok(CoreOutcome::Completed);
            }
            let mut carried = self.undelivered(session_id, &mut guard).await;
            let mailbox = guard
                .core
                .spawner
                .as_ref()
                .map(|spawner| {
                    children::pending_results(
                        spawner.background_children(),
                        spawner.child_comms(),
                        session_id,
                    )
                })
                .unwrap_or_default();
            // The turn takes the mailbox by itself; one report per child.
            carried.retain(|handoff| !handoff.is_in(&mailbox));
            if input.background_only
                && mailbox.is_empty()
                && carried.iter().all(|handoff| handoff.quiet)
            {
                return Ok(CoreOutcome::Completed);
            }
            let carried_ids: Vec<ItemId> =
                carried.iter().map(|handoff| handoff.id().clone()).collect();
            input
                .background_results
                .extend(carried.into_iter().map(|handoff| handoff.result));
            // A failed or stopped first turn leaves the title due: the first
            // turn that completes counts.
            if !input.background_only
                && self.take_prompt_origin(session_id)
                && guard.core.title_job.is_some()
                && !has_user_message(&guard.core.session)
            {
                guard.title_due = true;
            }
            self.start_turn(session_id, &mut guard, input.rewind_before.is_some())
                .await?;
            input.control = self.begin_turn_budget(session_id, &guard, input.control);
            let Slot {
                core,
                session_events,
                turn_events,
                ..
            } = &mut *guard;
            let model = ObservedModel {
                inner: core.model.as_ref(),
                events: &events,
            };
            let leg = run_turn_durable(
                &mut core.session,
                &model,
                core.store.as_ref(),
                &self.approvals,
                input,
            );
            let observe =
                |event: &TurnEvent| self.note_limits(session_id, |view| view.observe(event));
            let result = drive(leg, session_events, turn_events, &events, &observe).await;
            let result = self.end_leg(session_id, &mut guard, result).await;
            // They were stored before the first model call. After an error that
            // is uncertain; the next turn looks for them in the transcript.
            if result.is_ok() {
                self.carried.settle(session_id, &carried_ids);
            }
            result
        })
    }

    fn resume_after_approval<'a>(
        &'a self,
        session_id: &'a SessionId,
        actor: ApprovalActor,
        resolution: ApprovalResolution,
        events: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome> {
        Box::pin(async move {
            let slot = self.existing_slot(session_id).await?;
            let mut guard = slot.lock().await;
            let Slot {
                core,
                session_events,
                turn_events,
                ..
            } = &mut *guard;
            let model = ObservedModel {
                inner: core.model.as_ref(),
                events: &events,
            };
            // Non-consuming entry point: the host's backend already resolved
            // the durable request (see the module docs).
            let leg = resume_after_resolved_approval(
                &mut core.session,
                &model,
                core.store.as_ref(),
                &self.approvals,
                actor,
                resolution,
            );
            let observe =
                |event: &TurnEvent| self.note_limits(session_id, |view| view.observe(event));
            let result = drive(leg, session_events, turn_events, &events, &observe).await;
            self.end_leg(session_id, &mut guard, result).await
        })
    }

    fn resume_after_question<'a>(
        &'a self,
        session_id: &'a SessionId,
        actor: ApprovalActor,
        decision: &'a ApprovalResolutionRecord,
        result: serde_json::Value,
        events: CoreEvents,
    ) -> CoreFuture<'a, CoreOutcome> {
        Box::pin(async move {
            let slot = self.existing_slot(session_id).await?;
            let mut guard = slot.lock().await;
            let Slot {
                core,
                session_events,
                turn_events,
                ..
            } = &mut *guard;
            let model = ObservedModel {
                inner: core.model.as_ref(),
                events: &events,
            };
            let leg = resume_after_resolved_question(
                &mut core.session,
                &model,
                core.store.as_ref(),
                &self.approvals,
                actor,
                &decision.request,
                &decision.call_id,
                result,
            );
            let observe =
                |event: &TurnEvent| self.note_limits(session_id, |view| view.observe(event));
            let result = drive(leg, session_events, turn_events, &events, &observe).await;
            self.end_leg(session_id, &mut guard, result).await
        })
    }

    fn parked_approval<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> CoreFuture<'a, Option<ParkedApproval>> {
        Box::pin(async move {
            let slot = self.existing_slot(session_id).await?;
            let guard = slot.lock().await;
            let session = &guard.core.session;
            let Some(pending) = session.pending_approval() else {
                return Ok(None);
            };
            let tool = pending.call.name.as_str().to_owned();
            let turn_id = session.current_turn().cloned().unwrap_or_else(TurnId::new);
            // PL-100 O1: the reason rides in `summary`; the wire struct stays
            // unchanged because it denies unknown fields.
            // `harw_session_client::describe` keeps the text, and the remote
            // SDK passes it on as the reason.
            let reason = pending_ask_reason(session);
            Ok(Some(ParkedApproval {
                request: ApprovalRequest {
                    id: ApprovalId::from_str(pending.request.as_str()),
                    work_id: WorkId::new(),
                    kind: ApprovalKind::DynamicTool {
                        turn_id,
                        tool_name: tool.clone(),
                        arguments: pending.call.arguments.clone(),
                    },
                    summary: {
                        let mut summary = approval_summary(&tool, reason.as_deref());
                        if tool == "work_driver.enqueue"
                            && let Some(prefix) = work_turn::history_notice(&pending.call.arguments)
                        {
                            summary.insert_str(0, &prefix);
                        }
                        summary
                    },
                    risk: RiskLevel::Medium,
                    requested_at: pending.requested_at,
                    timeout_at: pending.timeout_at,
                    decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
                },
                actor: pending.actor.clone(),
            }))
        })
    }

    fn approval_question<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> CoreFuture<'a, Option<String>> {
        Box::pin(async move {
            let slot = self.existing_slot(session_id).await?;
            let (executor, call) = {
                let guard = slot.lock().await;
                let session = &guard.core.session;
                let Some(pending) = session.pending_approval() else {
                    return Ok(None);
                };
                let Some(executor) = find_executor(session, &pending.call.name) else {
                    return Ok(None);
                };
                (executor, pending.call.clone())
            };
            // The tool may have to ask another device: the session is free.
            let Some(question) = executor.approval_question(&call) else {
                return Ok(None);
            };
            Ok(bounded_question(question).await)
        })
    }

    fn apply_setting<'a>(
        &'a self,
        session_id: &'a SessionId,
        setting: Setting,
    ) -> CoreFuture<'a, ()> {
        Box::pin(async move {
            // Refuses an unknown or discarded session. The core itself stays
            // untouched: the setting belongs to the next turn start.
            self.existing_slot(session_id).await?;
            match setting {
                Setting::Model(name) => {
                    let model = ModelId::try_from_str(name.as_str())
                        .map_err(|error| DriverBridgeError::InvalidSetting(error.to_string()))?;
                    self.select(session_id, |selection| {
                        selection.model = Some(model.clone());
                    })?;
                    self.note_model(session_id, Some(&model));
                }
                Setting::Mode(name) => {
                    let mode = InteractionMode::parse(&name).ok_or_else(|| {
                        DriverBridgeError::InvalidSetting(format!("unknown mode '{name}'"))
                    })?;
                    self.select(session_id, |selection| selection.mode = Some(mode))?;
                }
                Setting::Effort(name) => {
                    let effort = name.parse::<ReasoningEffort>().map_err(|_| {
                        DriverBridgeError::InvalidSetting(format!("unknown effort '{name}'"))
                    })?;
                    self.select(session_id, |selection| selection.effort = Some(effort))?;
                }
                Setting::Limits(limits) => {
                    limits.check().map_err(DriverBridgeError::InvalidSetting)?;
                    self.select(session_id, |selection| selection.limits = Some(limits))?;
                    self.note_limits(session_id, |view| view.narrow(&limits));
                }
            }
            Ok(())
        })
    }

    fn compact_session<'a>(
        &'a self,
        session_id: &'a SessionId,
        cancel: CancelToken,
        events: CoreEvents,
    ) -> CoreFuture<'a, CompactionEnd> {
        Box::pin(async move {
            let slot = self.existing_slot(session_id).await?;
            let mut guard = slot.lock().await;
            let selection = self.sticky_selection(session_id)?;
            self.apply_selection(session_id, &mut guard, selection);
            let Slot {
                core,
                session_events,
                turn_events,
                ..
            } = &mut *guard;
            let leg = compact_session_now(
                &mut core.session,
                core.model.as_ref(),
                core.store.as_ref(),
                cancel,
            );
            let observe =
                |event: &TurnEvent| self.note_limits(session_id, |view| view.observe(event));
            let result = drive(leg, session_events, turn_events, &events, &observe).await;
            self.note_policy(session_id, &guard);
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(CoreError::Model(ModelError::Cancelled)) => {
                    return Ok(CompactionEnd::Cancelled);
                }
                Err(error) => return Err(leg_error(error)),
            };
            if outcome.no_op {
                return Ok(CompactionEnd::Nothing);
            }
            // Also without an event sink in the session.
            self.note_limits(session_id, |view| {
                view.last_compaction = Some(LastCompaction {
                    tokens_before: outcome.tokens_before,
                    tokens_after: outcome.tokens_after,
                    summarized: outcome.summarized,
                });
            });
            Ok(CompactionEnd::Applied {
                tokens_before: outcome.tokens_before,
                tokens_after: outcome.tokens_after,
                summarized: outcome.summarized,
            })
        })
    }

    fn session_limits(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionLimitsView>, DriverBridgeError> {
        let snapshot = self
            .limits_view
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("limits table poisoned".into()))?
            .get(session_id)
            .cloned();
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        let spawner = self
            .spawners
            .lock()
            .ok()
            .and_then(|spawners| spawners.get(session_id).cloned());
        // Without a begun order the spawner answers 0 for "not counted".
        let agents_tokens = spawner
            .filter(|_| snapshot.order_begun)
            .map(|spawner| spawner.root_order_tokens_used(session_id));
        Ok(Some(snapshot.view(agents_tokens)))
    }

    fn model_name(&self, session_id: &SessionId) -> Option<String> {
        self.models.lock().ok()?.get(session_id).cloned()
    }

    fn live_agents(&self) -> Vec<LiveAgent> {
        let Ok(spawners) = self.spawners.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (session, spawner) in spawners.iter() {
            for record in spawner.list_descendants_for(session) {
                let state = match record.status {
                    harw_core::child_controller::ChildStatus::Running => "running",
                    harw_core::child_controller::ChildStatus::Admitted
                    | harw_core::child_controller::ChildStatus::Paused => "waiting",
                    harw_core::child_controller::ChildStatus::Completed => "done",
                    harw_core::child_controller::ChildStatus::Failed
                    | harw_core::child_controller::ChildStatus::Cancelled => "failed",
                };
                out.push(LiveAgent {
                    agent_id: record.child.as_str().to_owned(),
                    session_id: session.clone(),
                    parent: Some(record.parent.as_str().to_owned()),
                    role: record.role.clone(),
                    model: record.model_route(),
                    state: state.to_owned(),
                    current_tool: None,
                    started_ms: u64::try_from(record.admitted_at.as_millisecond()).unwrap_or(0),
                    tool_calls: record.live.tool_calls,
                    tokens: Some(record.live.usage.total()),
                });
            }
        }
        out
    }

    fn stop_agent(&self, session_id: &SessionId, agent_id: &str) -> bool {
        let spawner = self
            .spawners
            .lock()
            .ok()
            .and_then(|spawners| spawners.get(session_id).cloned());
        let Some(spawner) = spawner else {
            return false;
        };
        let child = SessionId::from_str(agent_id.to_owned());
        spawner.owns_descendant(session_id, &child) && spawner.request_cancellation(&child)
    }

    fn right_grants(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<RightGrants>, DriverBridgeError> {
        let spawner = self
            .spawners
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("spawner table poisoned".into()))?
            .get(session_id)
            .cloned();
        let Some(spawner) = spawner else {
            return Ok(None);
        };
        // For the root session this holds the rights it gave and only open requests.
        let view = spawner.grant_view_of(session_id);
        Ok(Some(RightGrants {
            rights: view
                .rights
                .into_iter()
                .map(|right| RightGrant {
                    id: right.id,
                    receiver: right.receiver.as_str().to_owned(),
                    receiver_role: right.receiver_role,
                    tools: right.tools.into_iter().collect(),
                    permissions: right
                        .permissions
                        .iter()
                        .map(|permission| format!("{permission:?}"))
                        .collect(),
                    hosts: right.hosts.into_iter().collect(),
                    targets: right.targets.into_iter().collect(),
                    workers: right.workers.into_iter().collect(),
                    uses_left: right.uses_left,
                    seconds_left: right.seconds_left,
                    in_transit: right.in_transit,
                })
                .collect(),
            requests: view
                .requests
                .into_iter()
                .map(|request| OpenRightRequest {
                    id: request.id,
                    session: request.session.as_str().to_owned(),
                    role: request.role,
                    asked: request.asked,
                    target: request.missing.target,
                    tools: request.missing.tools.into_iter().collect(),
                    permissions: request
                        .missing
                        .permissions
                        .iter()
                        .map(|permission| format!("{permission:?}"))
                        .collect(),
                })
                .collect(),
        }))
    }

    fn revoke_right_grant(
        &self,
        session_id: &SessionId,
        right: &str,
        note: Option<&str>,
    ) -> Result<Option<usize>, DriverBridgeError> {
        let spawner = self
            .spawners
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("spawner table poisoned".into()))?
            .get(session_id)
            .cloned();
        // The spawner's only refusal is the same for a foreign, an ended and an
        // unknown id. The giver is always this session.
        Ok(spawner
            .and_then(|spawner| spawner.revoke_grant(session_id, right, note).ok())
            .map(|ended| ended.cancelled.len()))
    }

    fn bind_live_sink(&self, session_id: &SessionId, sink: Arc<dyn EventSink>) {
        self.link(session_id).bind(sink);
    }

    fn note_prompt_origin(&self, session_id: &SessionId, human: bool) {
        if let Ok(mut prompts) = self.human_prompts.lock() {
            if human {
                prompts.insert(session_id.clone());
            } else {
                prompts.remove(session_id);
            }
        }
    }

    fn supports_agent_selection(&self) -> bool {
        true
    }

    fn select_agent(
        &self,
        session_id: &SessionId,
        agent: Option<&str>,
    ) -> Result<(), DriverBridgeError> {
        let mut admissions = self
            .admissions
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("admission table poisoned".into()))?;
        if self.agent_choice(session_id)?.as_deref() == agent {
            return Ok(());
        }
        if self.has_running_agents(session_id) {
            return Err(DriverBridgeError::Runtime(
                "child agents of this session are still running".into(),
            ));
        }
        bump_generation(&mut admissions, session_id)?;
        self.retire(session_id)?;
        let mut agents = self
            .agents
            .lock()
            .map_err(|_| DriverBridgeError::Runtime("agent table poisoned".into()))?;
        match agent {
            Some(agent) => agents.insert(session_id.clone(), agent.to_owned()),
            None => agents.remove(session_id),
        };
        Ok(())
    }

    fn has_background_results(&self, session_id: &SessionId) -> bool {
        self.carried.wakes(session_id)
            || self.spawner_of(session_id).is_some_and(|spawner| {
                !children::pending_results(
                    spawner.background_children(),
                    spawner.child_comms(),
                    session_id,
                )
                .is_empty()
            })
    }

    fn has_running_agents(&self, session_id: &SessionId) -> bool {
        self.spawner_of(session_id)
            .is_some_and(|spawner| children::has_running(&spawner, session_id))
    }

    fn stop_all_agents(&self, session_id: &SessionId) -> usize {
        let Some(spawner) = self.spawner_of(session_id) else {
            return 0;
        };
        let stopped = children::cancel_descendants(&spawner, session_id, CancelReason::User);
        let ledger = self
            .ledgers
            .lock()
            .ok()
            .and_then(|ledgers| ledgers.get(session_id).cloned());
        // Jobs still waiting in the ledger must not be recovered later. Not
        // from here: this runs under the host's slot lock.
        if let Some(ledger) = ledger
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || ledger.cancel_waiting(&spawner));
        }
        stopped
    }

    fn child_approval_waiting(&self, session_id: &SessionId, request: &ApprovalId) -> bool {
        self.child_approvals.is_waiting(session_id, request)
    }

    fn resolve_child_approval(
        &self,
        session_id: &SessionId,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<&str>,
    ) -> bool {
        self.child_approvals
            .resolve(session_id, request, decision, reason)
    }

    fn sessions_with_handoffs(&self) -> CoreFuture<'_, Vec<SessionId>> {
        let factory = Arc::clone(&self.factory);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || handoffs::waiting_sessions(factory.as_ref()))
                .await
                .map_err(|_| {
                    DriverBridgeError::Runtime("the search for agent results stopped".to_owned())
                })?
        })
    }

    fn watch_handoffs<'a>(
        &'a self,
        session_id: &'a SessionId,
        sink: Arc<dyn EventSink>,
    ) -> CoreFuture<'a, ()> {
        Box::pin(async move {
            self.link(session_id).bind(sink);
            self.existing_slot(session_id).await.map(|_| ())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_constructor_builds_and_answers_typed_errors() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let root = dir.path().to_path_buf();
        let driver = CoreTurnDriver::new(CoreDriverConfig::new(root)).map_err(|e| e.to_string())?;
        assert_eq!(driver.model_name(&SessionId::new()), None);
        Ok(())
    }

    /// PL-100 O1: the DoD-taint reason rides in the summary; without one
    /// the summary keeps its previous text.
    #[test]
    fn the_summary_carries_the_taint_reason_only_when_there_is_one() {
        assert_eq!(
            approval_summary("job.stop", None),
            "tool 'job.stop' requires approval"
        );
        let reason = harw_core::dod_taint::ask_reason("job.stop");
        let summary = approval_summary("job.stop", Some(&reason));
        assert!(
            summary.starts_with("tool 'job.stop' requires approval; "),
            "{summary}"
        );
        assert!(
            summary.ends_with(harw_core::dod_taint::TAINT_REASON),
            "{summary}"
        );
    }
}

#[cfg(test)]
mod admission_races {
    use super::*;
    use harw_core::ConversationHistory;
    use harw_core::state_store::StateStoreResult;
    use tokio::sync::Notify;

    struct DelayedHistory {
        entered: Notify,
        release: Notify,
    }

    impl StateStore for DelayedHistory {
        fn save_turn<'a>(
            &'a self,
            _: &'a SessionId,
            _: &'a TurnItem,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<()>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn load_history<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<ConversationHistory>> + Send + 'a>>
        {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(ConversationHistory::new())
            })
        }
    }

    struct DelayedFactory(Arc<DelayedHistory>);

    impl CoreSessionFactory for DelayedFactory {
        fn build(
            &self,
            session_id: &SessionId,
            _: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            Ok(CoreSession {
                session: AgentSession::new_with_id(
                    session_id.clone(),
                    harw_types::roles::AgentRole::Assistant,
                    None,
                    harw_extension_api::ExtensionRegistryBuilder::default().build(),
                    wiring.event_tx,
                ),
                model: Arc::new(harw_core::EchoModelProvider::new("unused")),
                store: Arc::clone(&self.0) as Arc<dyn StateStore>,
                spawner: None,
                agent_jobs: None,
                title_job: None,
            })
        }
    }

    #[tokio::test]
    async fn rollback_during_legacy_hydration_cannot_publish_stale_runtime()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = tempfile::tempdir()?;
        let history = Arc::new(DelayedHistory {
            entered: Notify::new(),
            release: Notify::new(),
        });
        let runtime = Arc::new(HarwCoreRuntime::new(
            Arc::new(DelayedFactory(Arc::clone(&history))),
            dir.path(),
        ));
        let session_id = SessionId::new();
        let loading = {
            let runtime = Arc::clone(&runtime);
            let session_id = session_id.clone();
            tokio::spawn(async move { runtime.open_session(&session_id, None).await })
        };
        history.entered.notified().await;
        // Installing/clearing admission while legacy hydration awaits storage
        // changes its generation. The discarded core must never be published.
        runtime.discard_unpublished_session(&session_id)?;
        history.release.notify_one();
        assert!(loading.await?.is_err());
        assert!(runtime.slots()?.get(&session_id).is_none());
        // The rollback tombstone also refuses later lazy legacy recreation.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                runtime.open_session(&session_id, None),
            )
            .await?
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_agent_chosen_during_hydration_discards_that_core()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = tempfile::tempdir()?;
        let history = Arc::new(DelayedHistory {
            entered: Notify::new(),
            release: Notify::new(),
        });
        let runtime = Arc::new(HarwCoreRuntime::new(
            Arc::new(DelayedFactory(Arc::clone(&history))),
            dir.path(),
        ));
        let session_id = SessionId::new();
        let loading = {
            let runtime = Arc::clone(&runtime);
            let session_id = session_id.clone();
            tokio::spawn(async move { runtime.open_session(&session_id, None).await })
        };
        history.entered.notified().await;
        runtime.select_agent(&session_id, Some("coding-orchestrator"))?;
        history.release.notify_one();
        assert!(loading.await?.is_err());
        assert!(runtime.slots()?.get(&session_id).is_none());
        // No tombstone: the next build uses the choice.
        history.release.notify_one();
        runtime.open_session(&session_id, None).await?;
        assert!(runtime.slots()?.get(&session_id).is_some());
        Ok(())
    }
}

#[cfg(test)]
mod child_agents {
    use super::*;
    use harw_core::child_approval::{
        ChildApprovalAnswer, ChildApprovalBroker, ChildApprovalRequest,
    };
    use harw_core::state_store::StateStoreResult;
    use harw_core::{BackgroundStatus, ConversationHistory, ManagedAgentSpawner};
    use harw_extension_api::{AgentJobFuture, AgentJobSubmitter, ToolCall, ToolName};
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<DriverEvent>>);

    impl EventSink for Recorder {
        fn emit(&self, event: DriverEvent) {
            if let Ok(mut events) = self.0.lock() {
                events.push(event);
            }
        }
    }

    /// Counts the opened recovery gates.
    #[derive(Default)]
    struct Recovery(AtomicUsize);

    impl AgentJobSubmitter for Recovery {
        fn submit_child<'a>(&'a self, _: &'a SessionId, _: Option<&'a str>) -> AgentJobFuture<'a> {
            Box::pin(async { Err(harw_extension_api::AgentSpawnError::new("unused")) })
        }

        fn start_recovery(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// One shared store, and what every built core was given.
    struct ChildFactory {
        store: Arc<dyn StateStore>,
        recovery: Arc<Recovery>,
        built: Mutex<Vec<(Option<String>, Arc<ManagedAgentSpawner>)>>,
    }

    impl ChildFactory {
        fn over(store: impl StateStore + 'static) -> Arc<Self> {
            Arc::new(Self {
                store: Arc::new(store),
                recovery: Arc::default(),
                built: Mutex::default(),
            })
        }

        fn last(&self) -> TestResult<(Option<String>, Arc<ManagedAgentSpawner>)> {
            let built = self.built.lock().map_err(|_| "poisoned")?;
            Ok(built.last().ok_or("nothing was built")?.clone())
        }
    }

    impl CoreSessionFactory for ChildFactory {
        fn archive_state_store(&self) -> Option<&dyn StateStore> {
            Some(self.store.as_ref())
        }

        fn build(
            &self,
            session_id: &SessionId,
            _: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            let (events, _) = mpsc::unbounded_channel();
            let spawner = Arc::new(ManagedAgentSpawner::new(
                Arc::new(Mutex::new(harw_core::SessionManager::new(events))),
                harw_core::ChildLimits::conservative(),
            ));
            if let Ok(mut built) = self.built.lock() {
                built.push((wiring.agent.clone(), Arc::clone(&spawner)));
            }
            Ok(CoreSession {
                session: AgentSession::new_with_id(
                    session_id.clone(),
                    harw_types::roles::AgentRole::Assistant,
                    None,
                    harw_extension_api::ExtensionRegistryBuilder::default()
                        .agent_job_submitter(Arc::clone(&self.recovery) as _)
                        .build(),
                    wiring.event_tx,
                )
                .with_turn_event_sink(wiring.turn_tx),
                model: Arc::new(harw_core::EchoModelProvider::new("ok")),
                store: Arc::clone(&self.store),
                spawner: Some(spawner),
                agent_jobs: None,
                title_job: None,
            })
        }
    }

    fn runtime(factory: &Arc<ChildFactory>, root: &std::path::Path) -> HarwCoreRuntime {
        HarwCoreRuntime::new(Arc::clone(factory) as _, root)
    }

    fn background_only() -> CoreTurnInput {
        CoreTurnInput {
            background_only: true,
            ..CoreTurnInput::default()
        }
    }

    #[tokio::test]
    async fn a_retired_core_hands_its_results_to_the_next_turn() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(harw_core::InMemoryStateStore::new());
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        runtime.open_session(&sid, None).await?;
        let (_, spawner) = factory.last()?;
        let child = SessionId::new();
        spawner
            .background_children()
            .register(&child, &sid, "explorer", None);
        let notice = spawner
            .background_children()
            .finish(&child, BackgroundStatus::Completed, "found it".to_owned())
            .ok_or("no notice")?;
        let id = notice.record().ok_or("no record")?.id().clone();
        // Nobody can answer the question of a cancelled child.
        let asking = SessionId::new();
        let comms = spawner.child_comms();
        comms.open_journal(&asking, &sid, "explorer", None);
        let _reply = comms.ask_parent(&asking, &sid, "explorer", "which one?")?;

        runtime.forget_session(&sid)?;
        assert!(runtime.has_background_results(&sid));
        let carried = runtime.carried_results(&sid);
        assert_eq!(carried.iter().map(|r| r.id()).collect::<Vec<_>>(), [&id]);

        // Without a history the result waits for the first user turn.
        let (events, _received) = mpsc::unbounded_channel();
        let outcome = runtime
            .run_turn(&sid, background_only(), events.clone())
            .await?;
        assert!(matches!(outcome, CoreOutcome::Completed));
        assert!(runtime.has_background_results(&sid));

        runtime
            .run_turn(&sid, CoreTurnInput::user("hello"), events)
            .await?;
        assert!(!runtime.has_background_results(&sid));
        let stored = factory.store.load_history(&sid).await?;
        let taken = stored.items().iter().filter(|item| *item.id() == id);
        assert_eq!(taken.count(), 1);
        Ok(())
    }

    fn transcripts(root: &std::path::Path) -> harw_core::TranscriptStateStore {
        harw_core::TranscriptStateStore::new(
            harw_session_store::TranscriptStore::new(root),
            |session| harw_types::ThreadRef::from_str(session.as_str()),
        )
    }

    fn progress(root: &SessionId, child: &SessionId) -> harw_protocol::AgentOrchestrationEvent {
        harw_protocol::AgentOrchestrationEvent {
            schema_version: harw_protocol::AgentOrchestrationEvent::CURRENT_SCHEMA_VERSION,
            event_id: "evt-1".to_owned(),
            root_session_id: root.clone(),
            parent_session_id: root.clone(),
            child_session_id: child.clone(),
            turn_id: None,
            role: "worker".to_owned(),
            depth: 1,
            task: None,
            status: AgentOrchestrationStatus::Running,
            usage: None,
            duration_ms: None,
            progress: None,
            detail: None,
            tool_calls: None,
            model: None,
            provider: None,
        }
    }

    #[tokio::test]
    async fn records_about_a_worker_are_the_drivers_own_ones() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(transcripts(dir.path()));
        let runtime = Arc::new(runtime(&factory, dir.path()));
        let driver = CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::clone(&runtime) as Arc<dyn CoreRuntime>,
        )?;
        let sid = SessionId::new();
        let (events, _received) = mpsc::unbounded_channel();
        runtime
            .run_turn(&sid, CoreTurnInput::user("hello"), events)
            .await?;
        let settled = factory
            .store
            .committed_fork_head(&sid)?
            .ok_or("the turn wrote nothing")?;
        let own = |seen| TurnDriver::own_head_since(&driver, &sid, seen);
        assert_eq!(own(settled)?, Some(settled));

        let worker = SessionId::new();
        for count in 1..3 {
            factory
                .store
                .record_agent_orchestration(&sid, &progress(&sid, &worker))
                .await?;
            assert_eq!(own(settled)?, Some(settled + count));
        }
        // The same kind of record, written by another process.
        transcripts(dir.path())
            .record_agent_orchestration(&sid, &progress(&sid, &worker))
            .await?;
        assert_eq!(own(settled)?, None);
        Ok(())
    }

    /// Let a child of the last core end without a turn that takes its result.
    fn finish_child(
        factory: &ChildFactory,
        root: &SessionId,
        status: BackgroundStatus,
    ) -> TestResult<harw_types::background_result::BackgroundResult> {
        let (_, spawner) = factory.last()?;
        let background = spawner.background_children();
        let child = SessionId::new();
        background.register(&child, root, "explorer", None);
        let notice = background
            .finish(&child, status, "found it".to_owned())
            .ok_or("no notice")?;
        Ok(notice.record().ok_or("no record")?)
    }

    async fn results_in_history(factory: &ChildFactory, sid: &SessionId) -> TestResult<usize> {
        let stored = factory.store.load_history(sid).await?;
        Ok(stored
            .items()
            .iter()
            .filter(|item| matches!(item, TurnItem::BackgroundResult(_)))
            .count())
    }

    fn delivered(result: harw_types::background_result::BackgroundResult) -> TurnItem {
        TurnItem::BackgroundResult(harw_protocol::items::BackgroundResultItem {
            turn: TurnId::new(),
            result,
        })
    }

    #[tokio::test]
    async fn a_carried_result_that_the_transcript_holds_is_not_repeated() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(transcripts(dir.path()));
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        let (events, _received) = mpsc::unbounded_channel();
        runtime
            .run_turn(&sid, CoreTurnInput::user("hello"), events.clone())
            .await?;
        let result = finish_child(&factory, &sid, BackgroundStatus::Completed)?;
        runtime.forget_session(&sid)?;
        assert!(runtime.has_background_results(&sid));
        // Another process delivered it and compacted the history since.
        factory.store.save_turn(&sid, &delivered(result)).await?;
        let mut compacted = ConversationHistory::new();
        compacted.push_user_text("summary");
        factory.store.save_history(&sid, &compacted).await?;

        let outcome = runtime
            .run_turn(&sid, background_only(), events.clone())
            .await?;
        assert!(matches!(outcome, CoreOutcome::Completed));
        assert!(!runtime.has_background_results(&sid));
        runtime
            .run_turn(&sid, CoreTurnInput::user("again"), events)
            .await?;
        assert_eq!(results_in_history(&factory, &sid).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn results_wait_while_the_transcript_cannot_be_read() -> TestResult {
        use std::io::Write as _;
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(transcripts(dir.path()));
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        let (events, _received) = mpsc::unbounded_channel();
        runtime
            .run_turn(&sid, CoreTurnInput::user("hello"), events.clone())
            .await?;
        finish_child(&factory, &sid, BackgroundStatus::Completed)?;
        runtime.forget_session(&sid)?;
        runtime.open_session(&sid, None).await?;
        // A torn last line; the next append repairs it.
        let path = harw_session_store::TranscriptStore::new(dir.path()).transcript_path(&sid)?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)?
            .write_all(b"{\"torn\"")?;

        let outcome = runtime
            .run_turn(&sid, background_only(), events.clone())
            .await?;
        assert!(matches!(outcome, CoreOutcome::Completed));
        assert!(runtime.has_background_results(&sid));
        runtime
            .run_turn(&sid, CoreTurnInput::user("still there?"), events.clone())
            .await?;
        assert!(runtime.has_background_results(&sid));
        assert_eq!(results_in_history(&factory, &sid).await?, 0);

        runtime.run_turn(&sid, background_only(), events).await?;
        assert!(!runtime.has_background_results(&sid));
        assert_eq!(results_in_history(&factory, &sid).await?, 1);
        Ok(())
    }

    fn ready(sink: &Recorder) -> usize {
        sink.0.lock().map_or(0, |events| {
            events
                .iter()
                .filter(|event| matches!(event, DriverEvent::BackgroundResultsReady))
                .count()
        })
    }

    /// Wait until `sink` heard `count` reports, at most two seconds.
    async fn until_ready(sink: &Recorder, count: usize) {
        for _ in 0..200 {
            if ready(sink) >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn the_host_hears_again_once_the_transcript_can_be_read() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(transcripts(dir.path()));
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        let (events, _received) = mpsc::unbounded_channel();
        runtime
            .run_turn(&sid, CoreTurnInput::user("hello"), events.clone())
            .await?;
        finish_child(&factory, &sid, BackgroundStatus::Completed)?;
        runtime.forget_session(&sid)?;
        let sink = Arc::new(Recorder::default());
        runtime.watch_handoffs(&sid, Arc::clone(&sink) as _).await?;
        until_ready(&sink, 1).await;
        assert_eq!(ready(&sink), 1);

        let path = harw_session_store::TranscriptStore::new(dir.path()).transcript_path(&sid)?;
        let intact = std::fs::read(&path)?;
        let mut torn = intact.clone();
        torn.extend_from_slice(b"{\"torn\"");
        std::fs::write(&path, torn)?;
        let outcome = runtime
            .run_turn(&sid, background_only(), events.clone())
            .await?;
        assert!(matches!(outcome, CoreOutcome::Completed));
        // Still unreadable: another turn would be in vain.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(ready(&sink), 1);

        std::fs::write(&path, intact)?;
        until_ready(&sink, 2).await;
        assert_eq!(ready(&sink), 2);
        runtime.run_turn(&sid, background_only(), events).await?;
        assert!(!runtime.has_background_results(&sid));
        assert_eq!(results_in_history(&factory, &sid).await?, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(ready(&sink), 2);
        Ok(())
    }

    #[tokio::test]
    async fn the_next_core_wakes_the_chat_again_unless_the_child_was_cancelled() -> TestResult {
        for (status, wakes) in [
            (BackgroundStatus::Completed, true),
            (BackgroundStatus::Failed, true),
            (BackgroundStatus::Cancelled, false),
        ] {
            let dir = tempfile::tempdir()?;
            let factory = ChildFactory::over(harw_core::InMemoryStateStore::new());
            let runtime = runtime(&factory, dir.path());
            let sid = SessionId::new();
            let sink = Arc::new(Recorder::default());
            runtime.watch_handoffs(&sid, Arc::clone(&sink) as _).await?;
            finish_child(&factory, &sid, status)?;
            until_ready(&sink, 1).await;
            assert_eq!(ready(&sink), 1);

            runtime.forget_session(&sid)?;
            assert_eq!(runtime.has_background_results(&sid), wakes);
            runtime.open_session(&sid, None).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(ready(&sink), if wakes { 2 } else { 1 });

            let (events, _received) = mpsc::unbounded_channel();
            runtime
                .run_turn(&sid, CoreTurnInput::user("hello"), events)
                .await?;
            assert!(runtime.carried_results(&sid).is_empty());
            assert_eq!(results_in_history(&factory, &sid).await?, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn retiring_a_core_refuses_the_waiting_approvals() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(harw_core::InMemoryStateStore::new());
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        let sink = Arc::new(Recorder::default());
        runtime.bind_live_sink(&sid, Arc::clone(&sink) as _);
        runtime.open_session(&sid, None).await?;
        let broker = HostedApprovalBroker {
            root: sid.clone(),
            actor: ApprovalActor::Operator {
                id: "phone:owner".to_owned(),
            },
            store: runtime.approvals.clone(),
            sink: Arc::clone(&runtime.link(&sid).sink),
            waiting: Arc::clone(&runtime.child_approvals),
        };
        let answer = broker
            .submit(ChildApprovalRequest {
                child: SessionId::new(),
                role: "worker".to_owned(),
                tree_path: vec!["worker".to_owned()],
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new("fs.write"),
                    arguments: serde_json::json!({}),
                },
                timeout: Duration::from_secs(60),
                reason: None,
            })
            .ok_or("refused")?;
        let request = sink
            .0
            .lock()
            .map_err(|_| "poisoned")?
            .iter()
            .find_map(|event| match event {
                DriverEvent::ChildApprovalRequested(request) => Some(request.id.clone()),
                _ => None,
            })
            .ok_or("no approval was shown")?;
        assert!(runtime.child_approval_waiting(&sid, &request));

        runtime.forget_session(&sid)?;
        assert_eq!(answer.await?, ChildApprovalAnswer::Reject { reason: None });
        assert!(!runtime.resolve_child_approval(&sid, &request, ReviewDecision::Approved, None));
        let is_close = |event: &DriverEvent| matches!(event, DriverEvent::ChildApprovalClosed { request: id } if *id == request);
        for _ in 0..200 {
            let closed = sink.0.lock().map_err(|_| "poisoned")?.iter().any(is_close);
            if closed {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("the refused approval was never closed".into())
    }

    #[tokio::test]
    async fn the_chosen_agent_reaches_the_next_build() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(harw_core::InMemoryStateStore::new());
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        runtime.select_agent(&sid, Some("coding-orchestrator"))?;
        runtime.open_session(&sid, None).await?;
        assert_eq!(factory.last()?.0.as_deref(), Some("coding-orchestrator"));
        // The same choice keeps the core.
        runtime.select_agent(&sid, Some("coding-orchestrator"))?;
        assert!(runtime.slots()?.get(&sid).is_some());
        runtime.select_agent(&sid, None)?;
        assert!(runtime.slots()?.get(&sid).is_none());
        runtime.open_session(&sid, None).await?;
        assert_eq!(factory.last()?.0, None);
        // An entry without an admission would be a tombstone.
        let admissions = runtime.admissions.lock().map_err(|_| "poisoned")?;
        assert!(admissions.get(&sid).is_none());
        Ok(())
    }

    /// Lets the first two hydrations pass only together.
    struct PairedHistory {
        calls: AtomicUsize,
        both: tokio::sync::Barrier,
    }

    impl StateStore for PairedHistory {
        fn save_turn<'a>(
            &'a self,
            _: &'a SessionId,
            _: &'a TurnItem,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<()>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn load_history<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<ConversationHistory>> + Send + 'a>>
        {
            Box::pin(async move {
                if self.calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    self.both.wait().await;
                }
                Ok(ConversationHistory::new())
            })
        }
    }

    #[tokio::test]
    async fn temporary_rights_are_read_and_ended_only_at_a_loaded_core() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(harw_core::InMemoryStateStore::new());
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        assert_eq!(runtime.right_grants(&sid)?, None);
        assert_eq!(runtime.revoke_right_grant(&sid, "right-1", None)?, None);
        // Asking does not load a core.
        assert!(factory.last().is_err());
        runtime.open_session(&sid, None).await?;
        assert_eq!(runtime.right_grants(&sid)?, Some(RightGrants::default()));
        assert_eq!(runtime.revoke_right_grant(&sid, "right-1", None)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_build_that_lost_the_race_leaves_no_trace() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(PairedHistory {
            calls: AtomicUsize::new(0),
            both: tokio::sync::Barrier::new(2),
        });
        let runtime = runtime(&factory, dir.path());
        let sid = SessionId::new();
        let (one, two) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                runtime.open_session(&sid, None),
                runtime.open_session(&sid, None)
            )
        })
        .await?;
        one?;
        two?;
        assert_eq!(factory.built.lock().map_err(|_| "poisoned")?.len(), 2);
        assert_eq!(factory.recovery.0.load(Ordering::SeqCst), 1);
        let recorded = runtime.spawner_of(&sid).ok_or("no spawner")?;
        let slot = runtime.existing_slot(&sid).await?;
        let guard = slot.lock().await;
        let published = guard.core.spawner.as_ref().ok_or("no spawner")?;
        assert!(Arc::ptr_eq(&recorded, published));
        Ok(())
    }

    #[tokio::test]
    async fn a_background_turn_without_a_result_is_silent() -> TestResult {
        let dir = tempfile::tempdir()?;
        let factory = ChildFactory::over(harw_core::InMemoryStateStore::new());
        let driver = CoreTurnDriver::with_factory(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::clone(&factory) as _,
        )?;
        let sink = Arc::new(Recorder::default());
        let cancel = tokio::sync::watch::channel(false).1;
        let outcome = TurnDriver::run_background_turn(
            &driver,
            &SessionId::new(),
            cancel,
            Arc::clone(&sink) as _,
        )
        .await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        assert!(sink.0.lock().map_err(|_| "poisoned")?.is_empty());
        assert!(factory.last().is_err());
        Ok(())
    }
}

#[cfg(test)]
mod live_events {
    use super::*;
    use harw_core::state_store::{SessionStateSnapshot, StateStoreError, StateStoreResult};
    use harw_core::{AgentEventHub, ConversationHistory};
    use harw_protocol::AgentOrchestrationEvent;
    use harw_session_host::identity::ConnectionId;
    use std::sync::atomic::{AtomicBool, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<DriverEvent>>);

    impl RecordingSink {
        fn count(&self) -> usize {
            self.0.lock().map_or(0, |events| events.len())
        }

        /// The announced rate-limit waits, in order.
        fn waits(&self) -> Vec<Option<u64>> {
            self.0.lock().map_or_else(
                |_| Vec::new(),
                |events| {
                    events
                        .iter()
                        .filter_map(|event| match event {
                            DriverEvent::RateLimit { retry_after_ms } => Some(*retry_after_ms),
                            _ => None,
                        })
                        .collect()
                },
            )
        }

        fn child_agents(&self) -> Vec<SessionId> {
            self.0.lock().map_or_else(
                |_| Vec::new(),
                |events| {
                    events
                        .iter()
                        .filter_map(|event| match event {
                            DriverEvent::Child { agent, .. } => Some(agent.clone()),
                            _ => None,
                        })
                        .collect()
                },
            )
        }
    }

    impl EventSink for RecordingSink {
        fn emit(&self, event: DriverEvent) {
            if let Ok(mut events) = self.0.lock() {
                events.push(event);
            }
        }
    }

    fn reasoning(agent: &SessionId, parent: Option<&SessionId>) -> AgentEvent {
        AgentEvent {
            agent: agent.clone(),
            parent: parent.cloned(),
            role: "explorer".to_owned(),
            kind: AgentEventKind::Turn(TurnEvent::ReasoningDelta {
                turn_id: TurnId::new(),
                text: "thinking".to_owned(),
            }),
        }
    }

    fn orchestration(child: &SessionId, status: AgentOrchestrationStatus) -> AgentEvent {
        AgentEvent {
            agent: child.clone(),
            parent: None,
            role: "explorer".to_owned(),
            kind: AgentEventKind::Orchestration(AgentOrchestrationEvent {
                schema_version: AgentOrchestrationEvent::CURRENT_SCHEMA_VERSION,
                event_id: "evt-1".to_owned(),
                root_session_id: SessionId::new(),
                parent_session_id: SessionId::new(),
                child_session_id: child.clone(),
                turn_id: None,
                role: "explorer".to_owned(),
                depth: 1,
                task: None,
                status,
                usage: None,
                duration_ms: None,
                progress: None,
                detail: None,
                tool_calls: None,
                model: None,
                provider: None,
            }),
        }
    }

    #[test]
    fn child_turn_events_map_to_child_frames_and_root_events_are_skipped() -> TestResult {
        let root = SessionId::new();
        let child = SessionId::new();
        let mapped = live_driver_event(&root, reasoning(&child, Some(&root)));
        match mapped {
            Some(DriverEvent::Child {
                agent,
                parent,
                role,
                event: TurnEvent::ReasoningDelta { text, .. },
            }) => {
                assert_eq!(agent, child);
                assert_eq!(parent, Some(root.clone()));
                assert_eq!(role, "explorer");
                assert_eq!(text, "thinking");
            }
            other => return Err(format!("unexpected mapping: {other:?}").into()),
        }
        assert!(live_driver_event(&root, reasoning(&root, None)).is_none());
        let knowledge = AgentEvent {
            agent: child,
            parent: None,
            role: "knowledge".to_owned(),
            kind: AgentEventKind::Knowledge {
                area: "jobs".into(),
                id: None,
            },
        };
        assert!(live_driver_event(&root, knowledge).is_none());
        Ok(())
    }

    #[test]
    fn orchestration_maps_to_job_states_without_progress() -> TestResult {
        let root = SessionId::new();
        let child = SessionId::new();
        match live_driver_event(
            &root,
            orchestration(&child, AgentOrchestrationStatus::Completed),
        ) {
            Some(DriverEvent::Job {
                work_id,
                kind,
                state,
                summary,
            }) => {
                assert_eq!(work_id, child.as_str());
                assert_eq!(kind, "agent");
                assert_eq!(state, "completed");
                assert_eq!(summary.as_deref(), Some("explorer"));
            }
            other => return Err(format!("unexpected mapping: {other:?}").into()),
        }
        assert!(
            live_driver_event(
                &root,
                orchestration(&child, AgentOrchestrationStatus::Progress)
            )
            .is_none()
        );
        Ok(())
    }

    struct InstantStore;

    impl StateStore for InstantStore {
        fn save_turn<'a>(
            &'a self,
            _: &'a SessionId,
            _: &'a TurnItem,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<()>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn load_history<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<ConversationHistory>> + Send + 'a>>
        {
            Box::pin(async { Ok(ConversationHistory::new()) })
        }
    }

    struct HubFactory {
        hub: AgentEventHub,
    }

    impl CoreSessionFactory for HubFactory {
        fn build(
            &self,
            session_id: &SessionId,
            _: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            Ok(CoreSession {
                session: AgentSession::new_with_id(
                    session_id.clone(),
                    harw_types::roles::AgentRole::Assistant,
                    None,
                    harw_extension_api::ExtensionRegistryBuilder::default().build(),
                    wiring.event_tx,
                )
                .with_agent_events(self.hub.clone()),
                model: Arc::new(harw_core::EchoModelProvider::new("unused")),
                store: Arc::new(InstantStore),
                spawner: None,
                agent_jobs: None,
                title_job: None,
            })
        }
    }

    async fn wait_for(sink: &RecordingSink, count: usize) -> TestResult {
        for _ in 0..200 {
            if sink.count() >= count {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err("timed out waiting for live events".into())
    }

    #[tokio::test]
    async fn child_events_reach_the_bound_sink_between_legs() -> TestResult {
        let dir = tempfile::tempdir()?;
        let hub = AgentEventHub::default();
        let runtime = HarwCoreRuntime::new(Arc::new(HubFactory { hub: hub.clone() }), dir.path());
        let sid = SessionId::new();
        let sink_a = Arc::new(RecordingSink::default());
        let sink_b = Arc::new(RecordingSink::default());
        runtime.bind_live_sink(&sid, Arc::clone(&sink_a) as Arc<dyn EventSink>);
        runtime.open_session(&sid, None).await?;

        let child_one = SessionId::new();
        hub.publish(reasoning(&child_one, Some(&sid)));
        wait_for(&sink_a, 1).await?;
        assert_eq!(sink_a.child_agents(), vec![child_one]);

        // Root events never show up; the ordered child event after it proves
        // the forwarder already processed the root one.
        hub.publish(reasoning(&sid, None));
        let child_two = SessionId::new();
        hub.publish(reasoning(&child_two, Some(&sid)));
        wait_for(&sink_a, 2).await?;
        assert_eq!(sink_a.count(), 2);
        assert!(!sink_a.child_agents().contains(&sid));

        runtime.bind_live_sink(&sid, Arc::clone(&sink_b) as Arc<dyn EventSink>);
        let child_three = SessionId::new();
        hub.publish(reasoning(&child_three, Some(&sid)));
        wait_for(&sink_b, 1).await?;
        assert_eq!(sink_b.child_agents(), vec![child_three]);
        assert_eq!(sink_a.count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn forget_session_drops_slot_without_tombstone() -> TestResult {
        let dir = tempfile::tempdir()?;
        let hub = AgentEventHub::default();
        let runtime = HarwCoreRuntime::new(Arc::new(HubFactory { hub }), dir.path());
        let sid = SessionId::new();
        runtime.open_session(&sid, None).await?;
        assert!(runtime.slots()?.get(&sid).is_some());
        runtime.forget_session(&sid)?;
        assert!(runtime.slots()?.get(&sid).is_none());
        // No tombstone: the next leg hydrates lazily again.
        assert!(
            runtime
                .admissions
                .lock()
                .map_err(|_| "admission table poisoned")?
                .get(&sid)
                .is_none()
        );
        runtime.open_session(&sid, None).await?;
        assert!(runtime.slots()?.get(&sid).is_some());

        // With a recorded admission state: the admission is kept unchanged,
        // only the generation moves. `ExecutionAdmission::new` is crate-private
        // to the host, so the state is seeded directly here.
        let other = SessionId::new();
        let seeded = AdmissionState {
            generation: 3,
            admission: None,
        };
        runtime
            .admissions
            .lock()
            .map_err(|_| "admission table poisoned")?
            .insert(other.clone(), seeded.clone());
        runtime.forget_session(&other)?;
        let after = runtime
            .admissions
            .lock()
            .map_err(|_| "admission table poisoned")?
            .get(&other)
            .cloned()
            .ok_or("admission state vanished")?;
        assert_eq!(after.admission, seeded.admission);
        assert!(after.generation > seeded.generation);
        Ok(())
    }

    /// Shared durable store: transcript items plus every written state.
    #[derive(Default)]
    struct StateRecorder {
        items: Mutex<Vec<TurnItem>>,
        states: Mutex<Vec<SessionStateSnapshot>>,
        fail_next_state: AtomicBool,
    }

    impl StateRecorder {
        fn item_count(&self) -> usize {
            self.items.lock().map_or(0, |items| items.len())
        }

        fn modes(&self) -> Vec<InteractionMode> {
            self.states.lock().map_or_else(
                |_| Vec::new(),
                |states| states.iter().map(|state| state.mode).collect(),
            )
        }
    }

    impl StateStore for StateRecorder {
        fn save_turn<'a>(
            &'a self,
            _: &'a SessionId,
            item: &'a TurnItem,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<()>> + Send + 'a>> {
            Box::pin(async move {
                self.items
                    .lock()
                    .map_err(|_| StateStoreError::PoisonedMutex {
                        operation: "save_turn",
                    })?
                    .push(item.clone());
                Ok(())
            })
        }

        fn load_history<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<ConversationHistory>> + Send + 'a>>
        {
            Box::pin(async move {
                let items = self
                    .items
                    .lock()
                    .map_err(|_| StateStoreError::PoisonedMutex {
                        operation: "load_history",
                    })?
                    .clone();
                Ok(ConversationHistory::from_items(items))
            })
        }

        fn save_session_state<'a>(
            &'a self,
            _: &'a SessionId,
            state: &'a SessionStateSnapshot,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<()>> + Send + 'a>> {
            Box::pin(async move {
                let failed = StateStoreError::PoisonedMutex {
                    operation: "save_session_state",
                };
                if self.fail_next_state.swap(false, Ordering::SeqCst) {
                    return Err(failed);
                }
                self.states.lock().map_err(|_| failed)?.push(state.clone());
                Ok(())
            })
        }

        fn load_session_state<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> Pin<Box<dyn Future<Output = StateStoreResult<Option<SessionStateSnapshot>>> + Send + 'a>>
        {
            Box::pin(async move {
                Ok(self
                    .states
                    .lock()
                    .map_err(|_| StateStoreError::PoisonedMutex {
                        operation: "load_session_state",
                    })?
                    .last()
                    .cloned())
            })
        }
    }

    /// Every built session shares one store, as after a rehydration.
    struct SharedStoreFactory(Arc<StateRecorder>);

    impl CoreSessionFactory for SharedStoreFactory {
        fn build(
            &self,
            session_id: &SessionId,
            _: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            Ok(CoreSession {
                session: AgentSession::new_with_id(
                    session_id.clone(),
                    harw_types::roles::AgentRole::Assistant,
                    None,
                    harw_extension_api::ExtensionRegistryBuilder::default().build(),
                    wiring.event_tx,
                ),
                model: Arc::new(harw_core::EchoModelProvider::new("ok")),
                store: Arc::clone(&self.0) as Arc<dyn StateStore>,
                spawner: None,
                agent_jobs: None,
                title_job: None,
            })
        }
    }

    fn runtime_over(store: &Arc<StateRecorder>, root: &std::path::Path) -> HarwCoreRuntime {
        HarwCoreRuntime::new(Arc::new(SharedStoreFactory(Arc::clone(store))), root)
    }

    async fn turn(
        runtime: &HarwCoreRuntime,
        session: &SessionId,
    ) -> Result<CoreOutcome, DriverBridgeError> {
        let (events, _received) = mpsc::unbounded_channel();
        runtime
            .run_turn(session, CoreTurnInput::user("hello"), events)
            .await
    }

    async fn set_mode(
        runtime: &HarwCoreRuntime,
        session: &SessionId,
        mode: InteractionMode,
    ) -> Result<(), DriverBridgeError> {
        runtime
            .apply_setting(session, Setting::Mode(mode.as_str().to_owned()))
            .await
    }

    /// Mode, model and effort the cached core uses right now.
    async fn in_effect(
        runtime: &HarwCoreRuntime,
        session: &SessionId,
    ) -> Result<(InteractionMode, Option<String>, Option<ReasoningEffort>), DriverBridgeError> {
        let slot = runtime.existing_slot(session).await?;
        let guard = slot.lock().await;
        let core = &guard.core.session;
        Ok((
            core.mode(),
            core.active_model().map(|model| model.as_str().to_owned()),
            core.reasoning_effort(),
        ))
    }

    #[tokio::test]
    async fn an_idle_mode_waits_for_the_turn_and_is_persisted_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();

        // Fresh session: the record follows the first turn.
        set_mode(&runtime, &sid, InteractionMode::Explore).await?;
        assert!(store.modes().is_empty());
        assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Chat);
        assert!(matches!(
            turn(&runtime, &sid).await?,
            CoreOutcome::Completed
        ));
        assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Explore);
        assert_eq!(store.modes(), vec![InteractionMode::Explore]);

        // Session with history: still nothing before the next turn.
        set_mode(&runtime, &sid, InteractionMode::Plan).await?;
        assert_eq!(store.modes(), vec![InteractionMode::Explore]);
        turn(&runtime, &sid).await?;
        turn(&runtime, &sid).await?;
        assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Plan);
        assert_eq!(
            store.modes(),
            vec![InteractionMode::Explore, InteractionMode::Plan]
        );
        Ok(())
    }

    #[tokio::test]
    async fn selections_survive_a_forgotten_slot() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();
        turn(&runtime, &sid).await?;

        set_mode(&runtime, &sid, InteractionMode::Plan).await?;
        runtime
            .apply_setting(&sid, Setting::Model("model-b".to_owned()))
            .await?;
        runtime
            .apply_setting(&sid, Setting::Effort("high".to_owned()))
            .await?;
        let selected = (
            InteractionMode::Plan,
            Some("model-b".to_owned()),
            Some(ReasoningEffort::High),
        );
        runtime.forget_session(&sid)?;
        runtime.open_session(&sid, None).await?;
        assert_eq!(runtime.model_name(&sid).as_deref(), Some("model-b"));
        turn(&runtime, &sid).await?;
        assert_eq!(in_effect(&runtime, &sid).await?, selected);
        assert_eq!(store.modes(), vec![InteractionMode::Plan]);

        // Model and effort are sticky: a later rehydrated core gets them too.
        runtime.forget_session(&sid)?;
        turn(&runtime, &sid).await?;
        assert_eq!(in_effect(&runtime, &sid).await?, selected);
        assert_eq!(store.modes(), vec![InteractionMode::Plan]);

        runtime.discard_unpublished_session(&sid)?;
        assert!(runtime.selections()?.get(&sid).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_state_write_stops_the_turn_and_is_retried() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();
        turn(&runtime, &sid).await?;

        // Retried on the same core, then on a core rebuilt after the failure.
        for (mode, forget) in [
            (InteractionMode::Plan, false),
            (InteractionMode::Explore, true),
        ] {
            let items = store.item_count();
            let written = store.modes().len();
            set_mode(&runtime, &sid, mode).await?;
            store.fail_next_state.store(true, Ordering::SeqCst);
            match turn(&runtime, &sid).await {
                Err(DriverBridgeError::Core(reason)) => {
                    assert!(
                        reason.starts_with("could not persist session state"),
                        "{reason}"
                    );
                }
                other => return Err(format!("the turn must not start: {other:?}").into()),
            }
            assert_eq!(store.item_count(), items);
            assert_eq!(store.modes().len(), written);
            if forget {
                runtime.forget_session(&sid)?;
            }
            assert!(matches!(
                turn(&runtime, &sid).await?,
                CoreOutcome::Completed
            ));
            assert_eq!(in_effect(&runtime, &sid).await?.0, mode);
            assert_eq!(store.modes().len(), written + 1);
            assert_eq!(store.modes().last(), Some(&mode));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_write_after_the_turn_keeps_its_outcome() -> TestResult {
        // Retried on the same core, then on a core rebuilt after the failure.
        for forget in [false, true] {
            let dir = tempfile::tempdir()?;
            let store = Arc::new(StateRecorder::default());
            let runtime = runtime_over(&store, dir.path());
            let sid = SessionId::new();
            set_mode(&runtime, &sid, InteractionMode::Plan).await?;
            store.fail_next_state.store(true, Ordering::SeqCst);
            assert!(matches!(
                turn(&runtime, &sid).await?,
                CoreOutcome::Completed
            ));
            assert!(store.modes().is_empty());
            if forget {
                runtime.forget_session(&sid)?;
            }
            turn(&runtime, &sid).await?;
            assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Plan);
            assert_eq!(store.modes(), vec![InteractionMode::Plan]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_uncertain_resume_gives_the_selected_mode_back() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();
        let recorded = || -> Result<Option<InteractionMode>, DriverBridgeError> {
            Ok(runtime
                .selections()?
                .get(&sid)
                .and_then(|selection| selection.mode))
        };
        set_mode(&runtime, &sid, InteractionMode::Plan).await?;
        {
            let slot = runtime.existing_slot(&sid).await?;
            let mut guard = slot.lock().await;
            // Without a user message the write waits for the turn's end.
            runtime.start_turn(&sid, &mut guard, false).await?;
            let parked = CoreOutcome::AwaitingApproval {
                call_id: ToolCallId::new(),
                request: ItemId::new(),
            };
            assert!(runtime.end_leg(&sid, &mut guard, Ok(parked)).await.is_ok());
            assert_eq!(recorded()?, None);
            let rejected = CoreError::TurnRejected("busy".to_owned());
            assert!(
                runtime
                    .end_leg(&sid, &mut guard, Err(rejected))
                    .await
                    .is_err()
            );
            assert_eq!(recorded()?, Some(InteractionMode::Plan));
        }
        assert!(store.modes().is_empty());

        runtime.forget_session(&sid)?;
        turn(&runtime, &sid).await?;
        assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Plan);
        assert_eq!(store.modes(), vec![InteractionMode::Plan]);
        Ok(())
    }

    #[tokio::test]
    async fn a_rebuilt_runtime_hydrates_the_persisted_mode() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let sid = SessionId::new();
        let before = runtime_over(&store, dir.path());
        set_mode(&before, &sid, InteractionMode::Explore).await?;
        turn(&before, &sid).await?;
        drop(before);

        let after = runtime_over(&store, dir.path());
        assert_eq!(in_effect(&after, &sid).await?.0, InteractionMode::Explore);
        turn(&after, &sid).await?;
        assert_eq!(store.modes(), vec![InteractionMode::Explore]);
        Ok(())
    }

    #[tokio::test]
    async fn turns_without_a_mode_change_write_no_state() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();
        turn(&runtime, &sid).await?;
        runtime
            .apply_setting(&sid, Setting::Effort("low".to_owned()))
            .await?;
        set_mode(&runtime, &sid, InteractionMode::Chat).await?;
        turn(&runtime, &sid).await?;
        assert!(store.modes().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn parked_and_uncertain_legs_write_no_state() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();
        turn(&runtime, &sid).await?;
        let slot = runtime.existing_slot(&sid).await?;
        let mut guard = slot.lock().await;
        guard.core.session.set_mode(InteractionMode::Plan);
        let Slot {
            core,
            persisted_mode,
            ..
        } = &mut *guard;

        let parked = CoreOutcome::AwaitingApproval {
            call_id: ToolCallId::new(),
            request: ItemId::new(),
        };
        assert!(finish_leg(core, persisted_mode, Ok(parked)).await.is_ok());
        let rejected = CoreError::TurnRejected("busy".to_owned());
        assert!(
            finish_leg(core, persisted_mode, Err(rejected))
                .await
                .is_err()
        );
        assert!(store.modes().is_empty());

        // The resumed leg ends the turn and writes the pending mode.
        assert!(
            finish_leg(core, persisted_mode, Ok(CoreOutcome::Completed))
                .await
                .is_ok()
        );
        assert_eq!(store.modes(), vec![InteractionMode::Plan]);
        assert_eq!(*persisted_mode, InteractionMode::Plan);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_settings_are_refused_and_not_recorded() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(StateRecorder::default());
        let runtime = runtime_over(&store, dir.path());
        let sid = SessionId::new();
        for setting in [
            Setting::Mode("bogus".to_owned()),
            Setting::Effort("bogus".to_owned()),
            Setting::Model(String::new()),
        ] {
            assert!(matches!(
                runtime.apply_setting(&sid, setting).await,
                Err(DriverBridgeError::InvalidSetting(_))
            ));
        }
        assert!(runtime.selections()?.get(&sid).is_none());
        assert_eq!(runtime.model_name(&sid), None);
        Ok(())
    }

    #[derive(Default)]
    struct BindRecorder(Mutex<Vec<SessionId>>);

    impl CoreRuntime for BindRecorder {
        fn open_session<'a>(&'a self, _: &'a SessionId, _: Option<&'a str>) -> CoreFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn<'a>(
            &'a self,
            _: &'a SessionId,
            _: CoreTurnInput,
            _: CoreEvents,
        ) -> CoreFuture<'a, CoreOutcome> {
            Box::pin(async { Ok(CoreOutcome::Completed) })
        }

        fn resume_after_approval<'a>(
            &'a self,
            _: &'a SessionId,
            _: ApprovalActor,
            _: ApprovalResolution,
            _: CoreEvents,
        ) -> CoreFuture<'a, CoreOutcome> {
            Box::pin(async { Ok(CoreOutcome::Completed) })
        }

        fn parked_approval<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> CoreFuture<'a, Option<ParkedApproval>> {
            Box::pin(async { Ok(None) })
        }

        fn apply_setting<'a>(&'a self, _: &'a SessionId, _: Setting) -> CoreFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }

        fn bind_live_sink(&self, session_id: &SessionId, _: Arc<dyn EventSink>) {
            if let Ok(mut bound) = self.0.lock() {
                bound.push(session_id.clone());
            }
        }

        fn sessions_with_handoffs(&self) -> CoreFuture<'_, Vec<SessionId>> {
            let bound = self.0.lock().map(|bound| bound.clone()).unwrap_or_default();
            Box::pin(async move { Ok(bound) })
        }

        fn watch_handoffs<'a>(
            &'a self,
            session_id: &'a SessionId,
            sink: Arc<dyn EventSink>,
        ) -> CoreFuture<'a, ()> {
            self.bind_live_sink(session_id, Arc::clone(&sink));
            sink.emit(DriverEvent::BackgroundResultsReady);
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn the_host_reaches_the_search_for_earlier_results() -> TestResult {
        let dir = tempfile::tempdir()?;
        let driver: Arc<dyn TurnDriver> = Arc::new(CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::new(BindRecorder::default()),
        )?);
        let session = SessionId::new();
        assert!(driver.sessions_with_handoffs().await?.is_empty());
        let sink = Arc::new(RecordingSink::default());
        driver
            .watch_handoffs(&session, Arc::clone(&sink) as Arc<dyn EventSink>)
            .await?;
        assert_eq!(driver.sessions_with_handoffs().await?, [session.clone()]);
        let events = sink.0.lock().map_err(|_| "poisoned")?;
        assert!(matches!(
            events.as_slice(),
            [DriverEvent::BackgroundResultsReady]
        ));
        // Without a store nothing is known about the writer.
        assert_eq!(driver.own_head_since(&session, 0)?, None);
        Ok(())
    }

    fn leg_input(session: &SessionId) -> TurnInput {
        TurnInput {
            files: Vec::new(),
            file_context: String::new(),
            session_id: session.clone(),
            text: "hello".to_owned(),
            images: Vec::new(),
            client_msg_id: "msg-1".to_owned(),
            submitted_by: "tester".to_owned(),
            title_seed_human: false,
            actor: ApprovalActor::Operator {
                id: "op".to_owned(),
            },
            origin: ConnectionId::next(),
            rewind_before: None,
            rewrite_replacement_id: None,
        }
    }

    #[tokio::test]
    async fn run_turn_binds_the_leg_sink() -> TestResult {
        let dir = tempfile::tempdir()?;
        let runtime = Arc::new(BindRecorder::default());
        let driver = CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::clone(&runtime) as Arc<dyn CoreRuntime>,
        )?;
        let session = SessionId::new();
        let input = leg_input(&session);
        let cancel = tokio::sync::watch::channel(false).1;
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
        let outcome = TurnDriver::run_turn(&driver, input, cancel, sink).await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        let bound = runtime.0.lock().map_err(|_| "poisoned")?.clone();
        assert_eq!(bound, vec![session]);
        Ok(())
    }

    /// Waits out one rate limit, as the provider's retry layer does.
    struct LimitedModel;

    impl ModelProvider for LimitedModel {
        fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            Box::pin(async {
                let wait = harw_core::model::begin_rate_limit_wait(POLL_INTERVAL * 3);
                tokio::time::sleep(POLL_INTERVAL * 3).await;
                drop(wait);
                Ok(harw_core::ModelResponse::text("ok"))
            })
        }
    }

    struct LimitedFactory(SharedStoreFactory);

    impl CoreSessionFactory for LimitedFactory {
        fn build(
            &self,
            session_id: &SessionId,
            title: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            let mut core = self.0.build(session_id, title, wiring)?;
            core.model = Arc::new(LimitedModel);
            Ok(core)
        }
    }

    #[tokio::test]
    async fn a_rate_limited_turn_reports_its_wait_and_clears_it() -> TestResult {
        let dir = tempfile::tempdir()?;
        let driver = CoreTurnDriver::with_factory(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::new(LimitedFactory(SharedStoreFactory(Arc::default()))),
        )?;
        let sink = Arc::new(RecordingSink::default());
        let cancel = tokio::sync::watch::channel(false).1;
        let input = leg_input(&SessionId::new());
        let outcome = TurnDriver::run_turn(&driver, input, cancel, Arc::clone(&sink) as _).await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        let waits = sink.waits();
        assert!(matches!(waits.as_slice(), [Some(_), None]), "{waits:?}");
        Ok(())
    }

    /// Fails every call the way a provider adapter reports it.
    struct FailingModel(fn() -> ModelError);

    impl ModelProvider for FailingModel {
        fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            let failure = (self.0)();
            Box::pin(async move { Err(failure) })
        }
    }

    struct FailingFactory(SharedStoreFactory, fn() -> ModelError);

    impl CoreSessionFactory for FailingFactory {
        fn build(
            &self,
            session_id: &SessionId,
            title: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            let mut core = self.0.build(session_id, title, wiring)?;
            core.model = Arc::new(FailingModel(self.1));
            Ok(core)
        }
    }

    #[tokio::test]
    async fn a_model_error_keeps_its_cause_and_the_provider_text() -> TestResult {
        let provider_text = "p".repeat(512);
        let cases: [(fn() -> ModelError, FailureCause, &str); 6] = [
            (
                || ModelError::RequestFailed("p".repeat(512)),
                FailureCause::RequestFailed,
                &provider_text,
            ),
            // Without a text of its own the general wording has to do.
            (
                || ModelError::EmptyResponse,
                FailureCause::RequestFailed,
                "model returned no usable response",
            ),
            (
                || ModelError::Auth {
                    message: "token expired".to_owned(),
                },
                FailureCause::ProviderAuth,
                "token expired",
            ),
            (
                || ModelError::Refusal {
                    detail: Some("policy".to_owned()),
                },
                FailureCause::Refusal,
                "policy",
            ),
            (
                || ModelError::ImageLimit {
                    message: "too many images".to_owned(),
                },
                FailureCause::Refusal,
                "too many images",
            ),
            (
                || ModelError::Refusal { detail: None },
                FailureCause::Refusal,
                "model refused the request",
            ),
        ];
        for (failure, cause, reason) in cases {
            let dir = tempfile::tempdir()?;
            let driver = CoreTurnDriver::with_factory(
                CoreDriverConfig::new(dir.path().to_path_buf()),
                Arc::new(FailingFactory(SharedStoreFactory(Arc::default()), failure)),
            )?;
            let cancel = tokio::sync::watch::channel(false).1;
            let input = leg_input(&SessionId::new());
            let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
            let outcome = TurnDriver::run_turn(&driver, input, cancel, sink).await?;
            assert_eq!(
                outcome,
                TurnOutcome::FailedWith {
                    cause,
                    reason: reason.to_owned(),
                }
            );
        }
        Ok(())
    }

    const CEILING: TurnLimits = TurnLimits {
        max_model_rounds: 8,
        max_tool_calls: 5,
        max_output_tokens_total: 50_000,
        wall_time: Duration::from_secs(600),
        tool_result_max_bytes: 9_000,
    };

    /// Cores with a host ceiling and a known context window.
    struct CappedFactory {
        store: Arc<dyn StateStore>,
        model: Arc<dyn ModelProvider>,
        spawner: bool,
    }

    impl CoreSessionFactory for CappedFactory {
        fn build(
            &self,
            session_id: &SessionId,
            _: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            let spawner = self.spawner.then(|| {
                let (events, _) = mpsc::unbounded_channel();
                let manager = harw_core::SessionManager::new(events);
                Arc::new(harw_core::ManagedAgentSpawner::new(
                    Arc::new(Mutex::new(manager)),
                    harw_core::ChildLimits::conservative(),
                ))
            });
            Ok(CoreSession {
                session: AgentSession::new_with_id(
                    session_id.clone(),
                    harw_types::roles::AgentRole::Assistant,
                    None,
                    harw_extension_api::ExtensionRegistryBuilder::default().build(),
                    wiring.event_tx,
                )
                .with_turn_event_sink(wiring.turn_tx)
                .with_default_turn_limits(CEILING)
                .with_auto_compact(Some(AutoCompactPolicy::for_context_window(100_000))),
                model: Arc::clone(&self.model),
                store: Arc::clone(&self.store),
                spawner,
                agent_jobs: None,
                title_job: None,
            })
        }
    }

    /// The start and end of a turn and its model calls, in their order.
    #[derive(Default)]
    struct OrderSink(Mutex<Vec<&'static str>>);

    impl OrderSink {
        fn note(&self, name: &'static str) {
            if let Ok(mut names) = self.0.lock() {
                names.push(name);
            }
        }
    }

    impl EventSink for OrderSink {
        fn provider_requested(&self, class: Option<harw_protocol::endpoint::ProviderClass>) {
            self.note(if class.is_none() { "request" } else { "class" });
        }

        fn emit(&self, event: DriverEvent) {
            match event {
                DriverEvent::Session(SessionEvent::TurnStarted { .. }) => self.note("started"),
                DriverEvent::Turn(TurnEvent::TurnCompleted { .. }) => self.note("completed"),
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn a_model_call_is_reported_once_within_its_turn() -> TestResult {
        let dir = tempfile::tempdir()?;
        let driver = CoreTurnDriver::with_factory(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::new(CappedFactory {
                store: Arc::new(harw_core::InMemoryStateStore::new()),
                model: Arc::new(echo()),
                spawner: false,
            }),
        )?;
        let sink = Arc::new(OrderSink::default());
        let cancel = tokio::sync::watch::channel(false).1;
        let input = leg_input(&SessionId::new());
        let outcome = TurnDriver::run_turn(&driver, input, cancel, Arc::clone(&sink) as _).await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        let names = sink.0.lock().map_err(|_| "poisoned")?;
        assert_eq!(*names, ["started", "request", "completed"]);
        Ok(())
    }

    #[test]
    fn the_observed_model_keeps_the_answers_of_its_provider() {
        struct Pinned;

        impl ModelProvider for Pinned {
            fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
                Box::pin(async { Ok(harw_core::ModelResponse::text("ok")) })
            }

            fn pinned_model_id(&self) -> Option<String> {
                Some("model".to_owned())
            }

            fn pinned_provider_id(&self) -> Option<String> {
                Some("provider".to_owned())
            }

            fn pacing_wait(&self) -> Option<Duration> {
                Some(Duration::from_secs(3))
            }
        }

        let (events, _received) = mpsc::unbounded_channel();
        let model = ObservedModel {
            inner: &Pinned,
            events: &events,
        };
        assert_eq!(model.pinned_model_id().as_deref(), Some("model"));
        assert_eq!(model.pinned_provider_id().as_deref(), Some("provider"));
        assert_eq!(model.pacing_wait(), Some(Duration::from_secs(3)));
    }

    fn capped_runtime(
        model: impl ModelProvider + 'static,
        spawner: bool,
        root: &std::path::Path,
    ) -> HarwCoreRuntime {
        let factory = CappedFactory {
            store: Arc::new(harw_core::InMemoryStateStore::new()),
            model: Arc::new(model),
            spawner,
        };
        HarwCoreRuntime::new(Arc::new(factory), root)
    }

    fn echo() -> harw_core::EchoModelProvider {
        harw_core::EchoModelProvider::new("Arbeitsstand")
    }

    async fn turn_limits(
        runtime: &HarwCoreRuntime,
        session: &SessionId,
    ) -> Result<Option<TurnLimits>, DriverBridgeError> {
        let slot = runtime.existing_slot(session).await?;
        let guard = slot.lock().await;
        Ok(guard.core.session.default_turn_limits())
    }

    #[test]
    fn the_lower_limit_wins_per_field() {
        let user = SessionLimits {
            turn_rounds: Some(20),
            turn_tokens: Some(30_000),
            turn_minutes: Some(2),
            ..SessionLimits::default()
        };
        assert_eq!(
            narrowed_limits(Some(CEILING), &user),
            Some(TurnLimits {
                max_output_tokens_total: 30_000,
                wall_time: Duration::from_secs(120),
                ..CEILING
            })
        );
        assert_eq!(
            narrowed_limits(None, &user),
            Some(TurnLimits {
                max_model_rounds: 20,
                max_output_tokens_total: 30_000,
                wall_time: Duration::from_secs(120),
                ..TurnLimits::unlimited()
            })
        );
        // Limits that are not about the turn leave the ceiling untouched.
        let other = SessionLimits {
            agents_tokens: Some(10_000),
            compact_percent: Some(40),
            ..SessionLimits::default()
        };
        assert_eq!(narrowed_limits(None, &other), None);
        assert_eq!(narrowed_limits(Some(CEILING), &other), Some(CEILING));
    }

    #[tokio::test]
    async fn limits_hold_from_the_next_turn_until_they_are_reset() -> TestResult {
        let dir = tempfile::tempdir()?;
        let runtime = capped_runtime(echo(), false, dir.path());
        let sid = SessionId::new();
        assert_eq!(runtime.session_limits(&sid)?, None);
        turn(&runtime, &sid).await?;
        assert_eq!(turn_limits(&runtime, &sid).await?, Some(CEILING));

        let limits = SessionLimits {
            turn_rounds: Some(3),
            compact_percent: Some(40),
            ..SessionLimits::default()
        };
        runtime.apply_setting(&sid, Setting::Limits(limits)).await?;
        assert_eq!(turn_limits(&runtime, &sid).await?, Some(CEILING));
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.threshold_tokens, Some(40_000));
        assert!(view.default_threshold_tokens > Some(40_000));
        assert_eq!(view.ceiling_rounds, Some(8));

        let narrowed = TurnLimits {
            max_model_rounds: 3,
            ..CEILING
        };
        turn(&runtime, &sid).await?;
        assert_eq!(turn_limits(&runtime, &sid).await?, Some(narrowed));
        // A rehydrated core gets them again, and its ceiling is the host's.
        runtime.forget_session(&sid)?;
        turn(&runtime, &sid).await?;
        assert_eq!(turn_limits(&runtime, &sid).await?, Some(narrowed));
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.ceiling_rounds, Some(8));
        assert_eq!(view.threshold_tokens, Some(40_000));

        // Raising goes back up to the ceiling, never over it.
        let raised = SessionLimits {
            turn_rounds: Some(100),
            ..SessionLimits::default()
        };
        runtime.apply_setting(&sid, Setting::Limits(raised)).await?;
        turn(&runtime, &sid).await?;
        assert_eq!(turn_limits(&runtime, &sid).await?, Some(CEILING));
        runtime
            .apply_setting(&sid, Setting::Limits(SessionLimits::default()))
            .await?;
        turn(&runtime, &sid).await?;
        assert_eq!(turn_limits(&runtime, &sid).await?, Some(CEILING));
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.threshold_tokens, view.default_threshold_tokens);

        let invalid = SessionLimits {
            compact_percent: Some(99),
            ..SessionLimits::default()
        };
        assert!(matches!(
            runtime.apply_setting(&sid, Setting::Limits(invalid)).await,
            Err(DriverBridgeError::InvalidSetting(_))
        ));
        runtime.discard_unpublished_session(&sid)?;
        assert_eq!(runtime.session_limits(&sid)?, None);
        Ok(())
    }

    /// Asks for one more tool call in every round.
    struct RestlessModel;

    impl ModelProvider for RestlessModel {
        fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            Box::pin(async {
                let call = serde_json::json!({
                    "id": ToolCallId::new(),
                    "name": "no.such.tool",
                    "arguments": {},
                });
                let mut response = harw_core::ModelResponse::text("weiter");
                response.tool_calls = vec![
                    serde_json::from_value(call)
                        .map_err(|error| ModelError::RequestFailed(error.to_string()))?,
                ];
                Ok(response)
            })
        }
    }

    #[tokio::test]
    async fn a_round_limit_ends_the_turn() -> TestResult {
        let dir = tempfile::tempdir()?;
        let runtime = capped_runtime(RestlessModel, false, dir.path());
        let sid = SessionId::new();
        let limits = SessionLimits {
            turn_rounds: Some(1),
            ..SessionLimits::default()
        };
        runtime.apply_setting(&sid, Setting::Limits(limits)).await?;
        assert!(matches!(
            turn(&runtime, &sid).await?,
            CoreOutcome::Cancelled {
                reason: CancelReason::Budget
            }
        ));
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.used_rounds, Some(1));
        Ok(())
    }

    #[derive(Default)]
    struct Gate {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    /// Answers once the test lets it.
    struct WaitingModel(Arc<Gate>);

    impl ModelProvider for WaitingModel {
        fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            Box::pin(async move {
                self.0.entered.notify_one();
                self.0.release.notified().await;
                Ok(harw_core::ModelResponse::text("ok"))
            })
        }
    }

    #[tokio::test]
    async fn a_running_turn_carries_its_budgets_and_shows_its_usage() -> TestResult {
        let dir = tempfile::tempdir()?;
        let gate = Arc::new(Gate::default());
        let runtime = capped_runtime(WaitingModel(Arc::clone(&gate)), true, dir.path());
        let sid = SessionId::new();
        let limits = SessionLimits {
            turn_tokens: Some(20_000),
            turn_minutes: Some(1),
            agents_tokens: Some(30_000),
            ..SessionLimits::default()
        };
        runtime.apply_setting(&sid, Setting::Limits(limits)).await?;
        // Loaded, but no turn yet: unknown, not zero.
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(
            (view.used_rounds, view.used_tokens, view.used_seconds),
            (None, None, None)
        );
        assert_eq!(view.used_agents_tokens, None);
        assert_eq!(view.last_compaction, None);
        assert_eq!(view.delegation, Some(true));
        assert_eq!(view.ceiling_minutes, Some(10));

        let watch = async {
            gate.entered.notified().await;
            // The turn holds the slot; the answer does not wait for it.
            let view = runtime.session_limits(&sid)?.ok_or("no view")?;
            assert_eq!(view.used_rounds, Some(1));
            assert_eq!(view.used_agents_tokens, Some(0));
            let running = runtime
                .limits_view
                .lock()
                .map_err(|_| "poisoned")?
                .get(&sid)
                .cloned()
                .ok_or("no snapshot")?;
            let TurnUsage::Live { control, .. } = running.usage else {
                return Err("no live usage".into());
            };
            assert_eq!(
                control.token_budget(),
                Some(TurnTokenBudget::new(20_000, 0))
            );
            gate.release.notify_one();
            TestResult::Ok(())
        };
        let (outcome, watched) = tokio::join!(turn(&runtime, &sid), watch);
        watched?;
        assert!(matches!(outcome?, CoreOutcome::Completed));
        assert_eq!(
            turn_limits(&runtime, &sid).await?.map(|l| l.wall_time),
            Some(Duration::from_secs(60))
        );
        let ended = runtime
            .limits_view
            .lock()
            .map_err(|_| "poisoned")?
            .get(&sid)
            .cloned()
            .ok_or("no snapshot")?;
        assert!(matches!(ended.usage, TurnUsage::Ended { rounds: 1, .. }));

        // The count of child tokens belonged to the forgotten core.
        runtime.forget_session(&sid)?;
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.used_rounds, Some(1));
        assert_eq!(view.used_agents_tokens, None);
        runtime.open_session(&sid, None).await?;
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.used_agents_tokens, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_manual_compaction_is_no_turn() -> TestResult {
        let dir = tempfile::tempdir()?;
        let runtime = capped_runtime(echo(), false, dir.path());
        let sid = SessionId::new();
        let compact = async |cancel: CancelToken| {
            let (events, received) = mpsc::unbounded_channel();
            let end = runtime.compact_session(&sid, cancel, events).await;
            (end, received)
        };
        turn(&runtime, &sid).await?;
        let (end, _) = compact(CancelToken::new()).await;
        assert_eq!(end?, CompactionEnd::Nothing);

        {
            let slot = runtime.existing_slot(&sid).await?;
            let mut guard = slot.lock().await;
            let history = guard.core.session.history_mut();
            for i in 0..12 {
                history.push_user_text(format!("frage {i}"));
                history.push_assistant_text("x".repeat(20_000), None);
            }
        }
        set_mode(&runtime, &sid, InteractionMode::Plan).await?;
        let stopped = CancelToken::new();
        stopped.cancel(CancelReason::User);
        let (end, _) = compact(stopped).await;
        assert_eq!(end?, CompactionEnd::Cancelled);
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(view.last_compaction, None);

        let (end, mut received) = compact(CancelToken::new()).await;
        let CompactionEnd::Applied {
            tokens_before,
            tokens_after,
            summarized,
        } = end?
        else {
            return Err("nothing was compacted".into());
        };
        assert!(tokens_after < tokens_before);
        let mut announced = 0;
        while let Ok(event) = received.try_recv() {
            if let CoreEvent::Turn(TurnEvent::CompactionApplied { turn_id, .. }) = event {
                assert_eq!(turn_id, None);
                announced += 1;
            }
        }
        assert_eq!(announced, 1);
        let view = runtime.session_limits(&sid)?.ok_or("no view")?;
        assert_eq!(
            view.last_compaction,
            Some(LastCompaction {
                tokens_before,
                tokens_after,
                summarized,
            })
        );
        // The usage is still that of the turn before.
        assert_eq!(view.used_rounds, Some(1));

        // The mode still waits for a turn and is handed out there.
        assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Chat);
        turn(&runtime, &sid).await?;
        assert_eq!(in_effect(&runtime, &sid).await?.0, InteractionMode::Plan);
        Ok(())
    }

    /// What [`LimitedSummaries`] does once its wait is over.
    #[derive(Clone, Copy)]
    enum AfterWait {
        Answer,
        Fail,
        /// The wait outlasts the test.
        Never,
    }

    /// Waits for a rate limit only in the summary call of a compaction.
    struct LimitedSummaries(AfterWait);

    impl ModelProvider for LimitedSummaries {
        fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            let summary = harw_core::is_compaction_call();
            let after = self.0;
            Box::pin(async move {
                if summary {
                    let delay = match after {
                        AfterWait::Answer | AfterWait::Fail => POLL_INTERVAL * 3,
                        AfterWait::Never => Duration::from_secs(60),
                    };
                    let wait = harw_core::model::begin_rate_limit_wait(delay);
                    tokio::time::sleep(delay).await;
                    drop(wait);
                    if matches!(after, AfterWait::Fail) {
                        return Err(ModelError::RequestFailed("refused".to_owned()));
                    }
                }
                Ok(harw_core::ModelResponse::text("ok"))
            })
        }
    }

    /// A driver whose session has a history worth compacting. With `pending`
    /// the next turn compacts it before its first model call.
    async fn limited_summaries(
        after: AfterWait,
        root: &std::path::Path,
        sid: &SessionId,
        pending: bool,
    ) -> Result<CoreTurnDriver, Box<dyn std::error::Error + Send + Sync>> {
        let runtime = Arc::new(capped_runtime(LimitedSummaries(after), false, root));
        let driver = CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(root.to_path_buf()),
            Arc::clone(&runtime) as Arc<dyn CoreRuntime>,
        )?;
        runtime.open_session(sid, None).await?;
        let slot = runtime.existing_slot(sid).await?;
        let mut guard = slot.lock().await;
        let session = &mut guard.core.session;
        for i in 0..12 {
            session.history_mut().push_user_text(format!("frage {i}"));
            session
                .history_mut()
                .push_assistant_text("x".repeat(24_000), None);
        }
        session.set_pending_compaction(pending);
        drop(guard);
        Ok(driver)
    }

    #[tokio::test]
    async fn a_rate_limited_manual_compaction_reports_its_wait_and_clears_it() -> TestResult {
        for after in [AfterWait::Answer, AfterWait::Fail] {
            let dir = tempfile::tempdir()?;
            let sid = SessionId::new();
            let driver = limited_summaries(after, dir.path(), &sid, false).await?;
            let sink = Arc::new(RecordingSink::default());
            let cancel = tokio::sync::watch::channel(false).1;
            // A failed summary leaves the deterministic result, so only the
            // successful one has a fixed end.
            let end =
                TurnDriver::compact_session(&driver, &sid, cancel, Arc::clone(&sink) as _).await?;
            if matches!(after, AfterWait::Answer) {
                assert!(
                    matches!(
                        end,
                        CompactionEnd::Applied {
                            summarized: true,
                            ..
                        }
                    ),
                    "{end:?}"
                );
            }
            let waits = sink.waits();
            assert!(matches!(waits.as_slice(), [Some(_), None]), "{waits:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_manual_compaction_withdraws_its_wait() -> TestResult {
        let dir = tempfile::tempdir()?;
        let sid = SessionId::new();
        let driver = limited_summaries(AfterWait::Never, dir.path(), &sid, false).await?;
        let sink = Arc::new(RecordingSink::default());
        let (stop, cancel) = tokio::sync::watch::channel(false);
        let stopping = async {
            while !matches!(sink.waits().last(), Some(Some(_))) {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            stop.send(true)
        };
        let compaction = TurnDriver::compact_session(&driver, &sid, cancel, Arc::clone(&sink) as _);
        let (end, stopped) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(compaction, stopping)
        })
        .await?;
        stopped?;
        assert_eq!(end?, CompactionEnd::Cancelled);
        assert_eq!(sink.waits().last(), Some(&None));
        Ok(())
    }

    #[tokio::test]
    async fn a_rate_limited_compaction_inside_a_turn_reports_its_wait() -> TestResult {
        let dir = tempfile::tempdir()?;
        let sid = SessionId::new();
        let driver = limited_summaries(AfterWait::Answer, dir.path(), &sid, true).await?;
        let sink = Arc::new(RecordingSink::default());
        let cancel = tokio::sync::watch::channel(false).1;
        let outcome =
            TurnDriver::run_turn(&driver, leg_input(&sid), cancel, Arc::clone(&sink) as _).await?;
        assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
        let waits = sink.waits();
        assert!(matches!(waits.as_slice(), [Some(_), None]), "{waits:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_runtime_without_the_new_methods_says_so() -> TestResult {
        let dir = tempfile::tempdir()?;
        let driver = CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(dir.path().to_path_buf()),
            Arc::new(BindRecorder::default()),
        )?;
        let session = SessionId::new();
        let cancel = tokio::sync::watch::channel(false).1;
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
        assert!(matches!(
            TurnDriver::compact_session(&driver, &session, cancel, sink).await,
            Err(HostError::NotImplemented(_))
        ));
        assert!(matches!(
            TurnDriver::session_limits(&driver, &session),
            Err(HostError::NotImplemented(_))
        ));
        Ok(())
    }

    /// Fails its first call, then answers.
    struct FlakyModel(AtomicBool);

    impl ModelProvider for FlakyModel {
        fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            let failed = self.0.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                if failed {
                    Ok(harw_core::ModelResponse::text("ok"))
                } else {
                    Err(ModelError::Auth {
                        message: "token expired".to_owned(),
                    })
                }
            })
        }
    }

    /// First messages the title jobs were called with.
    type Prompts = Arc<Mutex<Vec<String>>>;

    /// Every built core gets a title job that only records its prompt.
    struct TitleFactory {
        inner: SharedStoreFactory,
        prompts: Prompts,
        flaky: bool,
    }

    impl CoreSessionFactory for TitleFactory {
        fn build(
            &self,
            session_id: &SessionId,
            title: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            let mut core = self.inner.build(session_id, title, wiring)?;
            if self.flaky {
                core.model = Arc::new(FlakyModel(AtomicBool::new(false)));
            }
            let prompts = Arc::clone(&self.prompts);
            core.title_job = Some(Box::new(move |prompt: TitlePrompt| {
                if let Ok(mut prompts) = prompts.lock() {
                    prompts.push(prompt.first_message);
                }
            }));
            Ok(core)
        }
    }

    fn titled_runtime(root: &std::path::Path, flaky: bool) -> (HarwCoreRuntime, Prompts) {
        let prompts = Prompts::default();
        let factory = TitleFactory {
            inner: SharedStoreFactory(Arc::default()),
            prompts: Arc::clone(&prompts),
            flaky,
        };
        (HarwCoreRuntime::new(Arc::new(factory), root), prompts)
    }

    fn started(prompts: &Prompts) -> Vec<String> {
        prompts
            .lock()
            .map_or_else(|_| Vec::new(), |prompts| prompts.clone())
    }

    #[tokio::test]
    async fn the_first_completed_human_turn_starts_one_title_job() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (runtime, prompts) = titled_runtime(dir.path(), false);
        let sid = SessionId::new();
        runtime.note_prompt_origin(&sid, true);
        turn(&runtime, &sid).await?;
        assert_eq!(started(&prompts), ["hello"]);
        runtime.note_prompt_origin(&sid, true);
        turn(&runtime, &sid).await?;
        assert_eq!(started(&prompts), ["hello"]);

        // A rebuilt core of a chat with messages has a job it never calls.
        runtime.forget_session(&sid)?;
        runtime.note_prompt_origin(&sid, true);
        turn(&runtime, &sid).await?;
        assert_eq!(started(&prompts), ["hello"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_first_message_of_an_agent_starts_no_title_job() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (runtime, prompts) = titled_runtime(dir.path(), false);
        let sid = SessionId::new();
        runtime.note_prompt_origin(&sid, false);
        turn(&runtime, &sid).await?;
        // A person who joins later did not start the chat.
        runtime.note_prompt_origin(&sid, true);
        turn(&runtime, &sid).await?;
        assert!(started(&prompts).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_first_turn_leaves_the_title_to_the_next_one() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (runtime, prompts) = titled_runtime(dir.path(), true);
        let sid = SessionId::new();
        runtime.note_prompt_origin(&sid, true);
        assert!(turn(&runtime, &sid).await.is_err());
        assert!(started(&prompts).is_empty());
        runtime.note_prompt_origin(&sid, true);
        turn(&runtime, &sid).await?;
        assert_eq!(started(&prompts), ["hello"]);
        Ok(())
    }

    #[tokio::test]
    async fn the_driver_passes_on_who_wrote_the_first_message() -> TestResult {
        for (human, expected) in [(true, 1), (false, 0)] {
            let dir = tempfile::tempdir()?;
            let (runtime, prompts) = titled_runtime(dir.path(), false);
            let driver = CoreTurnDriver::with_runtime(
                CoreDriverConfig::new(dir.path().to_path_buf()),
                Arc::new(runtime),
            )?;
            let cancel = tokio::sync::watch::channel(false).1;
            let input = TurnInput {
                title_seed_human: human,
                ..leg_input(&SessionId::new())
            };
            let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
            let outcome = TurnDriver::run_turn(&driver, input, cancel, sink).await?;
            assert!(matches!(outcome, TurnOutcome::Completed));
            assert_eq!(started(&prompts).len(), expected);
        }
        Ok(())
    }
}

#[cfg(test)]
mod approval_questions {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<DriverEvent>>);

    impl EventSink for Recorder {
        fn emit(&self, event: DriverEvent) {
            if let Ok(mut events) = self.0.lock() {
                events.push(event);
            }
        }
    }

    impl Recorder {
        fn summaries(&self) -> Vec<String> {
            self.0.lock().map_or_else(
                |_| Vec::new(),
                |events| {
                    events
                        .iter()
                        .filter_map(|event| match event {
                            DriverEvent::ApprovalRequested(wire) => Some(wire.summary.clone()),
                            _ => None,
                        })
                        .collect()
                },
            )
        }
    }

    fn operator() -> ApprovalActor {
        ApprovalActor::Operator {
            id: "op".to_owned(),
        }
    }

    /// Parked on one call of `tool`; counts how often its text is asked for.
    struct Parked {
        request: ApprovalRequest,
        text: Option<String>,
        asked: AtomicUsize,
    }

    impl Parked {
        fn on(tool: &str, text: Option<&str>) -> Arc<Self> {
            let now = harw_types::Clock::now(&harw_types::SystemClock);
            Arc::new(Self {
                request: ApprovalRequest {
                    id: ApprovalId::new(),
                    work_id: WorkId::new(),
                    kind: ApprovalKind::DynamicTool {
                        turn_id: TurnId::new(),
                        tool_name: tool.to_owned(),
                        arguments: serde_json::json!({"path": "/a"}),
                    },
                    summary: approval_summary(tool, None),
                    risk: RiskLevel::Medium,
                    requested_at: now,
                    timeout_at: ApprovalRequest::default_timeout_at(now),
                    decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
                },
                text: text.map(str::to_owned),
                asked: AtomicUsize::new(0),
            })
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    impl CoreRuntime for Parked {
        fn open_session<'a>(&'a self, _: &'a SessionId, _: Option<&'a str>) -> CoreFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn<'a>(
            &'a self,
            _: &'a SessionId,
            _: CoreTurnInput,
            _: CoreEvents,
        ) -> CoreFuture<'a, CoreOutcome> {
            Box::pin(async { Ok(CoreOutcome::Completed) })
        }

        fn resume_after_approval<'a>(
            &'a self,
            _: &'a SessionId,
            _: ApprovalActor,
            _: ApprovalResolution,
            _: CoreEvents,
        ) -> CoreFuture<'a, CoreOutcome> {
            Box::pin(async { Ok(CoreOutcome::Completed) })
        }

        fn parked_approval<'a>(
            &'a self,
            _: &'a SessionId,
        ) -> CoreFuture<'a, Option<ParkedApproval>> {
            Box::pin(async move {
                Ok(Some(ParkedApproval {
                    request: self.request.clone(),
                    actor: operator(),
                }))
            })
        }

        fn approval_question<'a>(&'a self, _: &'a SessionId) -> CoreFuture<'a, Option<String>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(self.text.clone()) })
        }

        fn apply_setting<'a>(&'a self, _: &'a SessionId, _: Setting) -> CoreFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    fn driver(root: &std::path::Path, core: &Arc<Parked>) -> Result<CoreTurnDriver, String> {
        CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(root.to_path_buf()),
            Arc::clone(core) as Arc<dyn CoreRuntime>,
        )
        .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn the_text_of_the_tool_follows_the_summary_and_is_asked_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let core = Parked::on("hosts.delete", Some("Path: /a\nThis cannot be undone."));
        let sink = Arc::new(Recorder::default());
        let events: Arc<dyn EventSink> = Arc::clone(&sink) as _;
        let session = SessionId::new();
        let (call, request) = (ToolCallId::new(), ItemId::new());
        // The second driver has only the store, like a restarted host.
        for _ in 0..2 {
            driver(dir.path(), &core)?
                .park(&session, &events, &call, &request)
                .await?;
        }
        let shown = "tool 'hosts.delete' requires approval\nPath: /a\nThis cannot be undone.";
        assert_eq!(sink.summaries(), [shown, shown]);
        assert_eq!(core.asked(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn hosted_work_requires_the_exact_resolved_call_and_payload() -> TestResult {
        let dir = tempfile::tempdir()?;
        let core = Parked::on("work_driver.enqueue", None);
        let driver = driver(dir.path(), &core)?;
        let session = SessionId::new();
        let request = ItemId::from_str(core.request.id.as_str());
        let ApprovalKind::DynamicTool {
            turn_id,
            tool_name,
            arguments,
        } = &core.request.kind
        else {
            return Err("tool".into());
        };
        let mut pending = harw_core::session::PendingApproval {
            call: harw_extension_api::ToolCall {
                id: ToolCallId::new(),
                name: harw_extension_api::ToolName::new(tool_name.clone()),
                arguments: arguments.clone(),
            },
            request: request.clone(),
            actor: operator(),
            requested_at: core.request.requested_at,
            timeout_at: core.request.timeout_at,
        };
        driver.approvals.issue(&ApprovalRecord {
            request: request.clone(),
            session: session.clone(),
            call_id: pending.call.id.clone(),
            actor: operator(),
            issued_at: pending.requested_at,
            tenant: Some(harw_types::TenantId::from_str("tenant")),
        })?;
        let sink: Arc<dyn EventSink> = Arc::new(Recorder::default());
        driver
            .park(&session, &sink, &pending.call.id, &request)
            .await?;
        let read = |p: &harw_core::session::PendingApproval, t: &TurnId| {
            work_turn::approved(&driver.approvals, &session, t, p)
        };
        assert!(read(&pending, turn_id).is_none());
        driver.approvals.resolve(
            &session,
            &request,
            ReviewDecision::Approved,
            None,
            &operator(),
            &harw_types::SystemClock,
        )?;
        assert!(read(&pending, turn_id).is_some());
        assert!(read(&pending, &TurnId::new()).is_none());
        pending.call.arguments = serde_json::json!({"goal_id":"other"});
        assert!(read(&pending, turn_id).is_none());
        pending.call.arguments = arguments.clone();
        pending.call.id = ToolCallId::new();
        assert!(read(&pending, turn_id).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn resuming_never_asks_the_tool() -> TestResult {
        let dir = tempfile::tempdir()?;
        let core = Parked::on("hosts.delete", Some("Path: /a"));
        let first = driver(dir.path(), &core)?;
        let session = SessionId::new();
        let request = ItemId::new();
        let events: Arc<dyn EventSink> = Arc::new(Recorder::default());
        first
            .park(&session, &events, &ToolCallId::new(), &request)
            .await?;
        first.approvals.resolve(
            &session,
            &request,
            ReviewDecision::Approved,
            None,
            &operator(),
            &harw_types::SystemClock,
        )?;
        let cancel = tokio::sync::watch::channel(false).1;
        let outcome =
            TurnDriver::resume_after_approval(&first, &session, cancel, Arc::clone(&events))
                .await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        assert_eq!(core.asked(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn requests_without_a_text_keep_their_summary() -> TestResult {
        for (tool, text, asked) in [
            ("job.stop", None, 1),
            ("ask_user", Some("unused"), 0),
            ("agent.grant", Some("unused"), 0),
        ] {
            let dir = tempfile::tempdir()?;
            let core = Parked::on(tool, text);
            let sink = Arc::new(Recorder::default());
            let events: Arc<dyn EventSink> = Arc::clone(&sink) as _;
            let request = ItemId::from_str(core.request.id.as_str());
            driver(dir.path(), &core)?
                .park(&SessionId::new(), &events, &ToolCallId::new(), &request)
                .await?;
            assert_eq!(sink.summaries(), [approval_summary(tool, None)]);
            assert_eq!(core.asked(), asked);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_text_is_complete_or_left_out() {
        let full = "x".repeat(MAX_QUESTION_BYTES);
        let text = full.clone();
        assert_eq!(bounded_question(async { Ok(text) }).await, Some(full));
        let long = "x".repeat(MAX_QUESTION_BYTES + 1);
        assert_eq!(bounded_question(async { Ok(long) }).await, None);
        // Why a call cannot be done is a text too.
        let refused = bounded_question(async { Err("unknown host".to_owned()) }).await;
        assert_eq!(refused.as_deref(), Some("unknown host"));
        assert_eq!(bounded_question(std::future::pending()).await, None);
    }
}
