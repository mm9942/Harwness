mod plans;

use std::collections::HashMap;
use std::sync::Arc;

use harw_mobile_core::{
    ApprovalRequestIdentity, ApprovalResponseAttempt, EntryKind, PendingApprovalsV1, SessionView,
    ToolState, allows_response,
};
use harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE;
use harw_protocol::items::{ContentPart, ToolCallItem, ToolCallResult, TurnItem, UserMessageItem};
use harw_protocol::session_wire::{
    AttachAck, ClientCaps, Cursor, FrameEnvelope, HostedState, MAX_VISIBLE_REASONING_BYTES,
    SessionSummary,
};
use harw_protocol::{ApprovalRequest, SessionEvent, SessionFrame, TurnEvent};
use harw_types::{
    ActionId, ApprovalId, ItemId, ReviewDecision, RiskLevel, SessionId, ThreadId, TurnId,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::mission::Mission;
use crate::{
    ApprovalDecision, ApprovalRisk, MobileAgentState, MobileApproval, MobileApprovalQuestion,
    MobileContextCompaction, MobileContextRound, MobileError, MobileSession, MobileSessionState,
    MobileToolState, MobileTurnContext, SessionSnapshot, TranscriptEntry, TranscriptKind,
    UserTranscriptPresentation,
};

const MAX_LIVE_TEXT_BYTES: usize = 1024 * 1024;

/// Item ids of prompts shown before the host stored them.
const ECHO_PREFIX: &str = "mobile-";

/// Start of the session error a host sends when a turn failed. Newer hosts
/// send the terminal turn event after it.
const TURN_FAILED_PREFIX: &str = "turn failed (";

// Legacy host control, sent as a non-retryable SessionError before Presence.
const UNBOUND_APPROVAL_NOTICE: &str = concat!(
    "An earlier approval record has no request details. ",
    "It remains unchanged and cannot be answered here."
);

#[derive(Default, PartialEq, Eq)]
enum ApprovalReplayRetry {
    #[default]
    RequireMatchingTurn,
    RunningAtAttach,
    Used,
}

#[derive(Default)]
pub(crate) struct SessionState {
    view: SessionView,
    mission: Mission,
    plans: plans::Plans,
    ring: MissionRing,
    replay: Option<RingReplay>,
    approvals: PendingApprovalsV1,
    attached_session: Option<SessionId>,
    approval_replay_incomplete: bool,
    approval_replay_retry: ApprovalReplayRetry,
    unbound_approval_notice: bool,
    approval_visit: Arc<CancellationToken>,
    approval_visit_id: Option<ActionId>,
    partial: Option<PartialText>,
    running_turn: Option<TurnId>,
    /// Last turn whose end this phone saw. Late frames cannot reopen it.
    ended_turn: Option<TurnId>,
    /// End of the provider wait of the running turn. Live-only, never replayed.
    rate_limit_until: Option<i64>,
    context: TurnContext,
    retain_context_on_refresh: bool,
    /// The pending refresh follows the end of a turn, so an attach that still
    /// reports a running session does not prove another turn.
    refresh_after_turn_end: bool,
    last_turn_aborted: bool,
    live_reasoning: Option<(TurnId, String)>,
    head: Option<Cursor>,
    replay_target: Option<Cursor>,
    host_epoch: Option<u64>,
    granted: ClientCaps,
    ready: bool,
    #[cfg(feature = "onion")]
    owner_status_scope: Option<CancellationToken>,
    readonly: bool,
    closed: bool,
    last_sync_millis: Option<i64>,
    detail: Option<String>,
    server_error: Option<String>,
    /// The host restart interrupted the last turn (shown as a short hint, not as an error).
    restart_hint: bool,
    pub worker: Option<SessionWorker>,
}

pub(crate) struct SessionWorker {
    pub stop: CancellationToken,
    pub task: JoinHandle<()>,
    pub refresh: Arc<Notify>,
}

/// The latest model round and compaction metadata for one root turn.
#[derive(Default)]
struct TurnContext {
    turn: Option<TurnId>,
    active: bool,
    round: Option<MobileContextRound>,
    compaction: Option<MobileContextCompaction>,
}

impl TurnContext {
    fn start(&mut self, turn_id: &TurnId) {
        if self.turn.as_ref() != Some(turn_id) {
            *self = Self {
                turn: Some(turn_id.clone()),
                ..Self::default()
            };
        }
        self.active = true;
    }

    fn observe(&mut self, frame: &SessionFrame) {
        if let Some(turn_id) = started_turn(frame) {
            self.start(turn_id);
            return;
        }
        match frame {
            SessionFrame::Snapshot { turn_id, .. } => self.start(turn_id),
            SessionFrame::Turn(
                TurnEvent::TurnCompleted { turn_id, .. }
                | TurnEvent::TurnAborted { turn_id }
                | TurnEvent::TurnFailed { turn_id, .. },
            ) if self.turn.as_ref() == Some(turn_id) => self.active = false,
            SessionFrame::Turn(TurnEvent::ContextUpdated {
                turn_id,
                used_tokens,
                window_tokens,
                history_items_dropped,
                estimated_next_tokens,
                threshold_tokens,
                reserve_tokens,
                diagnostics,
            }) if self.active && self.turn.as_ref() == Some(turn_id) => {
                // Legacy producers used zero when there was no measurement.
                let used_known = diagnostics
                    .as_ref()
                    .map_or(*used_tokens > 0, |diagnostics| {
                        diagnostics.observed_usage.is_some()
                    });
                self.round = Some(MobileContextRound {
                    used_tokens: used_known.then_some(*used_tokens),
                    window_tokens: (*window_tokens > 0).then_some(*window_tokens),
                    estimated_next_tokens: *estimated_next_tokens,
                    threshold_tokens: *threshold_tokens,
                    reserve_tokens: *reserve_tokens,
                    history_items_dropped: *history_items_dropped,
                    diagnostics: diagnostics.as_ref().map(Into::into),
                });
                if let Some(compaction) = &mut self.compaction {
                    compaction.latest = false;
                }
            }
            // The regular compaction follows the end of its turn. One that the
            // user started belongs to no turn and only runs between turns.
            SessionFrame::Turn(TurnEvent::CompactionApplied {
                turn_id,
                items_before,
                items_after,
                tokens_before,
                tokens_after,
                summarized,
                elided_results,
                ..
            }) if turn_id
                .as_ref()
                .map_or(!self.active, |id| self.turn.as_ref() == Some(id)) =>
            {
                // Without a round in between this one continues the previous
                // compaction. Counted from its own start, the last measured
                // round would still contain what was already removed.
                let earlier = self.compaction.take().filter(|earlier| earlier.latest);
                let earlier = earlier.as_ref();
                self.compaction = Some(MobileContextCompaction {
                    items_before: earlier.map_or(*items_before, |earlier| earlier.items_before),
                    items_after: *items_after,
                    tokens_before: earlier
                        .and_then(|earlier| earlier.tokens_before)
                        .or(*tokens_before),
                    tokens_after: *tokens_after,
                    summarized: *summarized || earlier.is_some_and(|earlier| earlier.summarized),
                    elided_results: earlier
                        .map_or(0, |earlier| earlier.elided_results)
                        .saturating_add(*elided_results),
                    latest: true,
                });
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> Option<MobileTurnContext> {
        if self.round.is_none() && self.compaction.is_none() {
            return None;
        }
        Some(MobileTurnContext {
            // Empty: a compaction was seen, but no turn on this attachment.
            turn_id: self
                .turn
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            round: self.round.clone(),
            compaction: self.compaction.clone(),
        })
    }
}

struct PartialText {
    turn_id: TurnId,
    text: String,
    first_unseen_live: u32,
}

/// Reasoning deltas the host coalesces into one envelope: one agent (the
/// root is the empty id) in one turn.
type ReasoningStream = (String, TurnId);

/// Live-ring position of the mission view in the current generation.
///
/// A non-fresh re-attach replays the ring from position 0 and the compact
/// profiles merge consecutive reasoning deltas, so the replay repeats frames
/// the mission already applied, and one envelope can carry an applied prefix
/// followed by new text. The transcript cursor cannot tell: the head frame
/// itself passes `cursor == head`, and a merged envelope carries the cursor of
/// its last part.
#[derive(Default)]
struct MissionRing {
    mark: Option<RingMark>,
    /// Turn of the last start or snapshot; a host can announce a turn twice.
    turn: Option<TurnId>,
    /// The mission saw the ring's root `TurnStarted`, so `reasoning` counts
    /// every reasoning byte the ring holds up to `mark`.
    from_start: bool,
    /// Reasoning bytes applied per stream since that `TurnStarted`.
    reasoning: HashMap<ReasoningStream, usize>,
}

/// Newest frame applied to the mission view.
#[derive(Clone, Copy)]
struct RingMark {
    generation: u32,
    live: u32,
    /// The frame at `live` was a ring frame (a turn or child event), not a
    /// side frame stamped with the next free ring index.
    ring: bool,
}

impl MissionRing {
    /// Highest ring index of `generation` the mission has applied.
    fn seen_upto(&self, generation: u32) -> Option<u32> {
        let mark = self.mark.filter(|mark| mark.generation == generation)?;
        if mark.ring {
            Some(mark.live)
        } else {
            mark.live.checked_sub(1)
        }
    }

    fn advance(&mut self, cursor: Cursor, ring: bool) {
        if let Some(mark) = self
            .mark
            .as_mut()
            .filter(|mark| mark.generation == cursor.generation)
        {
            if cursor.live > mark.live {
                mark.live = cursor.live;
                mark.ring = ring;
            } else if cursor.live == mark.live {
                mark.ring |= ring;
            }
            return;
        }
        // A new generation starts a new ring.
        *self = Self {
            mark: Some(RingMark {
                generation: cursor.generation,
                live: cursor.live,
                ring,
            }),
            ..Self::default()
        };
    }

    /// Account an applied frame; `replayed` is the stream's replayed total.
    fn account(&mut self, frame: &SessionFrame, replayed: Option<usize>) {
        if let Some(turn_id) = started_turn(frame) {
            if self.turn.as_ref() != Some(turn_id) {
                self.turn = Some(turn_id.clone());
                self.from_start = true;
                self.reasoning.clear();
            }
            return;
        }
        match frame {
            SessionFrame::Snapshot { turn_id, .. } => {
                self.turn = Some(turn_id.clone());
                self.from_start = false;
                self.reasoning.clear();
            }
            _ => {
                if let Some((stream, text)) = reasoning_of(frame) {
                    let seen = self.reasoning.entry(stream).or_default();
                    *seen = match replayed {
                        Some(total) => (*seen).max(total),
                        None => seen.saturating_add(text.len()),
                    };
                }
            }
        }
    }
}

/// Ring replay of a non-fresh attach, until the stream is ready.
struct RingReplay {
    /// Host head at attach: replayed ring frames carry its generation and
    /// durable position and a live index below its live index.
    head: Cursor,
    /// Live index of the previous replayed ring envelope.
    last: Option<u32>,
    /// Reasoning bytes replayed per stream.
    reasoning: HashMap<ReasoningStream, usize>,
}

/// How one frame reaches the mission view.
enum MissionStep {
    /// Apply and move the ring mark.
    Live,
    /// Apply without moving the mark: durable replay and approvals of an
    /// attach precede the ring replay and carry a later cursor.
    Side,
    /// Replayed ring envelope with unseen content; drop its first `skip`
    /// reasoning bytes, which the mission already holds.
    Replayed { skip: usize },
    /// Already applied, or stale.
    Seen,
}

pub(crate) enum FrameAction {
    Continue,
    Reattach(Option<Cursor>),
    RefreshTranscript,
    Revoked,
    Draining(u64),
    Closed,
}

impl SessionState {
    pub fn resume(&mut self, host_epoch: u64) -> Option<Cursor> {
        if self.host_epoch != Some(host_epoch) {
            self.reset_view();
            self.restart_hint = false;
        }
        self.host_epoch = Some(host_epoch);
        self.head
    }

    pub fn begin_attach(&mut self, detail: &str) {
        #[cfg(feature = "onion")]
        self.clear_owner_status_scope();
        self.ready = false;
        self.replay_target = None;
        self.rate_limit_until = None;
        self.invalidate_approval_visit();
        self.approval_replay_incomplete = false;
        self.granted = ClientCaps::NONE;
        self.detail = Some(detail.into());
    }

    pub fn owns_worker(&self, worker: tokio::task::Id) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|assigned| assigned.task.id() == worker && !assigned.stop.is_cancelled())
    }

    pub fn begin_worker(&mut self) {
        self.plans = plans::Plans::default();
        self.approval_replay_retry = ApprovalReplayRetry::RequireMatchingTurn;
        self.context = TurnContext::default();
        self.retain_context_on_refresh = false;
        self.begin_attach("Attaching to session");
    }

    pub fn attached(&mut self, ack: &AttachAck, fresh: bool) {
        let switched = self
            .attached_session
            .as_ref()
            .is_some_and(|id| id != &ack.session.session_id);
        if switched {
            // A cursor or notice ID is never portable to a second session.
            self.reset_view();
            self.restart_hint = false;
            self.ready = false;
        }
        let fresh = fresh || switched;
        let retain_context = std::mem::take(&mut self.retain_context_on_refresh);
        let after_turn_end = std::mem::take(&mut self.refresh_after_turn_end);
        if fresh {
            // Stored message IDs can differ from their live IDs. Rebuild the
            // authoritative tail as one transcript, including user prompts.
            let aborted = self.last_turn_aborted;
            let failure = self
                .server_error
                .take()
                .or_else(|| self.view.last_failure().map(str::to_owned));
            // Finishing a turn or changing approvals can rebuild the tail
            // after its live frames have left the server ring. Keep the data
            // only across this deliberate refresh on the current worker.
            let context = (retain_context
                && self
                    .head
                    .is_some_and(|head| head.generation == ack.head.generation))
            .then(|| std::mem::take(&mut self.context));
            let approvals = (self.attached_session.as_ref() == Some(&ack.session.session_id))
                .then(|| std::mem::take(&mut self.approvals));
            // A switch has already cleared the ended turn of the old session.
            let ended_turn = self.ended_turn.take();
            // The live ring is dropped after turn completion. Carry observations
            // only through a deliberate refresh by this worker, subject to bind.
            let plans = retain_context.then(|| std::mem::take(&mut self.plans));
            self.reset_view();
            if let Some(plans) = plans {
                self.plans = plans;
            }
            if let Some(approvals) = approvals {
                self.approvals = approvals;
            }
            if let Some(context) = context {
                self.context = context;
            }
            self.ended_turn = ended_turn;
            self.last_turn_aborted = aborted;
            self.server_error = failure;
        }
        self.granted = ack.granted;
        self.plans.bind(ack);
        self.attached_session = Some(ack.session.session_id.clone());
        self.approval_replay_incomplete = false;
        self.unbound_approval_notice = false;
        // A running driver may not have published its request yet. Keep a
        // spent retry across reattachments until a complete roster arrives.
        if self.approval_replay_retry != ApprovalReplayRetry::Used {
            self.approval_replay_retry =
                if ack.granted.approve && ack.session.state == HostedState::Running {
                    ApprovalReplayRetry::RunningAtAttach
                } else {
                    ApprovalReplayRetry::RequireMatchingTurn
                };
        }
        self.replay_target = Some(ack.head);
        self.invalidate_approval_visit();
        self.approval_visit = Arc::new(CancellationToken::new());
        self.approval_visit_id = Some(ActionId::new());
        self.approvals.clear_visible();
        // Older hosts report Running until the ended turn is settled. Only a
        // frame of another turn shows that the session works again.
        self.mission.set_root_state(
            if after_turn_end && ack.session.state == HostedState::Running {
                MobileAgentState::Done
            } else {
                root_state(&ack.session.state)
            },
        );
        self.replay = (!fresh && self.ring.mark.is_some()).then(|| RingReplay {
            head: ack.head,
            last: None,
            reasoning: HashMap::new(),
        });
        self.partial = None;
        self.closed = ack.session.state == HostedState::Closed;
        self.readonly = ack.session.state == HostedState::Interrupted || self.closed;
        if matches!(
            ack.session.state,
            HostedState::Idle
                | HostedState::Failed
                | HostedState::Closed
                | HostedState::Interrupted
        ) {
            self.running_turn = None;
            self.live_reasoning = None;
            self.context.active = false;
        } else if !fresh
            && self.context.turn.is_none()
            && let Some(turn_id) = &self.running_turn
        {
            // A replacement worker clears all measurements. The same host
            // can still resume an active turn whose start the ring already saw.
            self.context.start(turn_id);
        }
    }

    pub fn offline(&mut self, detail: &str) {
        self.plans = plans::Plans::default();
        self.begin_attach(detail);
        self.clear_turn();
        self.approvals.clear_in_flight();
        if let Some(worker) = self.worker.take() {
            worker.stop.cancel();
            worker.task.abort();
        }
    }

    /// Keep the durable cursor and the visible mission while the same worker reattaches.
    pub fn recover_stream(&mut self) -> Option<Cursor> {
        self.begin_attach("Reconnecting to the session stream");
        self.head
    }

    /// Wait for the next attach attempt of the same worker. The turn may end
    /// unseen meanwhile, so it is not shown as running.
    pub fn reconnecting(&mut self) {
        self.begin_attach("Reconnecting to the session stream");
        self.clear_turn();
    }

    pub fn worker_ended(&mut self, detail: &str) {
        self.plans = plans::Plans::default();
        self.begin_attach(detail);
        self.clear_turn();
        self.worker = None;
    }

    /// Show no running turn. The transcript, the cursor and the ended turn stay.
    fn clear_turn(&mut self) {
        self.running_turn = None;
        self.partial = None;
        self.live_reasoning = None;
        self.context.active = false;
        self.rate_limit_until = None;
    }

    fn end_turn(&mut self, turn_id: &TurnId) {
        self.clear_turn();
        self.ended_turn = Some(turn_id.clone());
    }

    fn reset_view(&mut self) {
        self.view = SessionView::new();
        self.mission.clear();
        self.plans = plans::Plans::default();
        self.ring = MissionRing::default();
        self.replay = None;
        self.head = None;
        self.attached_session = None;
        self.invalidate_approval_visit();
        self.approval_replay_incomplete = false;
        self.approval_replay_retry = ApprovalReplayRetry::RequireMatchingTurn;
        self.unbound_approval_notice = false;
        self.approvals = PendingApprovalsV1::default();
        self.partial = None;
        self.running_turn = None;
        self.ended_turn = None;
        self.rate_limit_until = None;
        self.context = TurnContext::default();
        self.retain_context_on_refresh = false;
        self.refresh_after_turn_end = false;
        self.live_reasoning = None;
        self.last_sync_millis = None;
        self.server_error = None;
        self.last_turn_aborted = false;
    }

    pub fn observe(&mut self, envelope: &FrameEnvelope) -> FrameAction {
        if self
            .attached_session
            .as_ref()
            .is_some_and(|id| id != &envelope.session_id)
        {
            // A late delivery from a retired attachment cannot advance the new cursor.
            return FrameAction::Continue;
        }
        let cursor = envelope.cursor;
        match &envelope.frame {
            SessionFrame::Revoked => {
                self.plans = plans::Plans::default();
                return FrameAction::Revoked;
            }
            SessionFrame::HostDraining { retry_after_ms } => {
                self.plans = plans::Plans::default();
                return FrameAction::Draining(*retry_after_ms);
            }
            SessionFrame::Resync { .. } => {
                self.reset_view();
                self.begin_attach("Refreshing transcript after a server history change");
                return FrameAction::Reattach(None);
            }
            SessionFrame::Lagged { resume_from } => {
                // The bridge may have applied fewer frames than the receiver
                // queued before detecting lag. Resume no later than our view.
                let from = self
                    .head
                    .map_or(*resume_from, |head| head.min(*resume_from));
                self.begin_attach("Catching up with the server");
                return FrameAction::Reattach(Some(from));
            }
            SessionFrame::Presence { .. }
            | SessionFrame::ApprovalRequested(_)
            | SessionFrame::ApprovalResolved { .. }
                if self.attached_session.as_ref() != Some(&envelope.session_id)
                    || self
                        .replay_target
                        .is_none_or(|head| head.generation != cursor.generation) =>
            {
                return FrameAction::Continue;
            }
            SessionFrame::ApprovalRequested(request) => {
                if !self.closed {
                    let now = jiff::Timestamp::now();
                    if self.approvals.get(&request.id).is_some_and(|displayed| {
                        ApprovalRequestIdentity::from_request(displayed)
                            .is_none_or(|identity| !identity.matches(request))
                    }) {
                        self.approval_replay_incomplete = true;
                        self.invalidate_approval_visit();
                        return FrameAction::Continue;
                    }
                    // Pending requests have their own replay order. They do not
                    // consume a transcript or live-event cursor.
                    if self.approvals.observe(request.clone(), now) {
                        self.mission.root_waiting(true);
                        if self.can_retry_approval_replay(request.kind.turn_id()) {
                            // A live request is only a signal to reload. The
                            // host replays all pending approvals at any cursor.
                            self.approval_replay_retry = ApprovalReplayRetry::Used;
                            self.begin_attach("Reloading pending approvals");
                            return FrameAction::Reattach(self.head);
                        }
                    }
                    self.last_sync_millis = Some(now.as_millisecond());
                }
                return FrameAction::Continue;
            }
            SessionFrame::ApprovalResolved { request_id, .. } => {
                if self.approvals.resolve(request_id) {
                    self.update_waiting_for_approval();
                }
                return FrameAction::Continue;
            }
            SessionFrame::Session(SessionEvent::SessionError {
                session_id,
                message,
                retryable,
            }) if (*retryable && message == APPROVAL_REPLAY_INCOMPLETE_NOTICE)
                || (!*retryable && message == UNBOUND_APPROVAL_NOTICE) =>
            {
                if !self.closed
                    && session_id == &envelope.session_id
                    && self.attached_session.as_ref() == Some(session_id)
                    && self
                        .replay_target
                        .is_some_and(|target| target.generation == cursor.generation)
                {
                    if *retryable {
                        self.approval_replay_incomplete = true;
                    } else {
                        self.unbound_approval_notice = true;
                    }
                }
                // A control notice does not advance the replay cursor.
                return FrameAction::Continue;
            }
            _ => {}
        }

        let stale = self.head.is_some_and(|head| cursor < head);
        let progress = turn_progress(&envelope.frame);
        if progress.is_some() && progress == self.ended_turn.as_ref() {
            // The end of this turn is known. A late or repeated frame moves
            // only the cursor.
            if !stale {
                self.head = Some(cursor);
                self.last_sync_millis = Some(jiff::Timestamp::now().as_millisecond());
            }
            return FrameAction::Continue;
        }
        if let SessionFrame::Turn(TurnEvent::AssistantDelta { turn_id, text }) = &envelope.frame {
            self.append_delta(cursor, turn_id, text);
        }
        let mission = self.mission_step(envelope, stale);
        // A stored tool call, or one of an ended turn, is history. It must not
        // show a session as working that the attach reported as idle.
        let root = self
            .is_past_item(envelope)
            .then(|| self.mission.root_state())
            .flatten();
        self.apply_mission(envelope, mission);
        if let Some(root) = root {
            self.mission.set_root_state(root);
        }
        if (!stale || !self.ready)
            && (started_turn(&envelope.frame).is_some()
                || matches!(
                    &envelope.frame,
                    SessionFrame::Snapshot { .. }
                        | SessionFrame::Turn(TurnEvent::AssistantDelta { .. })
                ))
        {
            self.mission.root_running();
        }
        if stale {
            if !self.ready {
                self.replay_turn(envelope);
            }
            return FrameAction::Continue;
        }
        self.head = Some(cursor);
        self.observe_transcript(envelope);
        self.last_sync_millis = Some(jiff::Timestamp::now().as_millisecond());

        match &envelope.frame {
            SessionFrame::Presence { .. }
                if self
                    .replay_target
                    .is_some_and(|head| !head.is_durably_ahead_of(&cursor)) =>
            {
                self.ready = true;
                self.replay = None;
                if !self.approval_replay_incomplete {
                    self.approval_replay_retry = ApprovalReplayRetry::RequireMatchingTurn;
                }
                self.detail = match (self.closed, self.readonly) {
                    (true, _) => Some("Session closed".into()),
                    (_, true) => Some("Host interrupted this session".into()),
                    _ => None,
                };
            }
            SessionFrame::Snapshot {
                turn_id,
                assistant_text,
                reasoning_text,
                ..
            } => {
                self.running_turn = Some(turn_id.clone());
                self.last_turn_aborted = false;
                self.live_reasoning = None;
                if let Some(text) = reasoning_text {
                    self.append_visible_reasoning(turn_id, text);
                }
                self.partial = Some(PartialText {
                    turn_id: turn_id.clone(),
                    text: assistant_text.clone(),
                    first_unseen_live: cursor.live,
                });
            }
            SessionFrame::Turn(TurnEvent::TurnStarted { turn_id, .. })
            | SessionFrame::Session(SessionEvent::TurnStarted { turn_id, .. }) => {
                self.running_turn = Some(turn_id.clone());
                self.rate_limit_until = None;
                self.last_turn_aborted = false;
                if self
                    .live_reasoning
                    .as_ref()
                    .is_some_and(|(id, _)| id != turn_id)
                {
                    self.live_reasoning = None;
                }
                self.server_error = None;
                self.restart_hint = false;
                if self
                    .partial
                    .as_ref()
                    .is_some_and(|partial| &partial.turn_id != turn_id)
                {
                    self.partial = None;
                }
            }
            SessionFrame::Turn(
                TurnEvent::TurnCompleted { turn_id, .. }
                | TurnEvent::TurnAborted { turn_id, .. }
                | TurnEvent::TurnFailed { turn_id, .. },
            ) => {
                if self
                    .running_turn
                    .as_ref()
                    .is_some_and(|current| current != turn_id)
                {
                    return FrameAction::Continue;
                }
                self.last_turn_aborted = matches!(
                    &envelope.frame,
                    SessionFrame::Turn(TurnEvent::TurnAborted { .. })
                );
                self.end_turn(turn_id);
                if self.ready {
                    self.refresh_after_turn_end = true;
                    return self.refresh_transcript();
                }
            }
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id,
                item: TurnItem::AssistantMessage(_),
            }) => {
                self.partial = None;
                self.rate_limit_until = None;
                self.clear_visible_reasoning(turn_id);
            }
            // The first answer text ends a wait.
            SessionFrame::Turn(TurnEvent::AssistantDelta { .. }) => self.rate_limit_until = None,
            SessionFrame::RateLimit { retry_after_ms } => {
                // Zero means due now; only an absent value ends the wait.
                self.rate_limit_until = (*retry_after_ms).map(|ms| {
                    jiff::Timestamp::now()
                        .as_millisecond()
                        .saturating_add(i64::try_from(ms).unwrap_or(i64::MAX))
                });
            }
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id,
                item: TurnItem::Reasoning(_),
            }) => self.clear_visible_reasoning(turn_id),
            SessionFrame::Session(SessionEvent::SessionClosed { .. }) => {
                #[cfg(feature = "onion")]
                self.clear_owner_status_scope();
                self.closed = true;
                self.plans = plans::Plans::default();
                self.invalidate_approval_visit();
                self.approvals.clear_visible();
                self.approval_replay_incomplete = false;
                self.running_turn = None;
                self.rate_limit_until = None;
                return FrameAction::Closed;
            }
            SessionFrame::Session(SessionEvent::SessionError { message, .. })
                if message.starts_with("session was interrupted by a host restart") =>
            {
                self.restart_hint = true;
            }
            SessionFrame::Session(SessionEvent::SessionError { message, .. })
            | SessionFrame::Session(SessionEvent::SessionFailed {
                reason: message, ..
            }) => {
                self.server_error = Some(message.clone());
                let failed = match &envelope.frame {
                    SessionFrame::Session(SessionEvent::SessionFailed { .. }) => true,
                    _ => self.running_turn.is_some() && message.starts_with(TURN_FAILED_PREFIX),
                };
                if failed {
                    // The terminal event can still follow and refreshes then,
                    // so the turn does not count as ended yet.
                    self.clear_turn();
                    self.mission.set_root_state(MobileAgentState::Failed);
                }
            }
            _ => {}
        }
        FrameAction::Continue
    }

    /// Turn state of a replayed ring frame the transcript already holds.
    fn replay_turn(&mut self, envelope: &FrameEnvelope) {
        if self.head.is_some_and(|head| {
            head.generation != envelope.cursor.generation
                || head.is_durably_ahead_of(&envelope.cursor)
        }) {
            return;
        }
        if let Some(turn_id) = started_turn(&envelope.frame) {
            self.running_turn = Some(turn_id.clone());
            self.last_turn_aborted = false;
            self.context.start(turn_id);
            return;
        }
        match &envelope.frame {
            SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id,
                item: TurnItem::AssistantMessage(_),
            }) => {
                if self
                    .partial
                    .as_ref()
                    .is_some_and(|partial| &partial.turn_id == turn_id)
                {
                    self.partial = None;
                }
                self.clear_visible_reasoning(turn_id);
            }
            SessionFrame::Turn(
                TurnEvent::TurnCompleted { turn_id, .. }
                | TurnEvent::TurnAborted { turn_id }
                | TurnEvent::TurnFailed { turn_id, .. },
            ) if self
                .running_turn
                .as_ref()
                .is_none_or(|current| current == turn_id) =>
            {
                self.last_turn_aborted = matches!(
                    &envelope.frame,
                    SessionFrame::Turn(TurnEvent::TurnAborted { .. })
                );
                self.end_turn(turn_id);
                // The mission skips a frame it has seen, but the replayed
                // start has shown the root as working again.
                self.mission.set_root_state(match &envelope.frame {
                    SessionFrame::Turn(TurnEvent::TurnFailed { .. }) => MobileAgentState::Failed,
                    _ => MobileAgentState::Done,
                });
            }
            _ => {}
        }
    }

    /// A tool call that says nothing about the present: stored history of an
    /// attach, or part of a turn that ended.
    fn is_past_item(&self, envelope: &FrameEnvelope) -> bool {
        match &envelope.frame {
            SessionFrame::Turn(
                TurnEvent::ToolCallRequested { turn_id, .. }
                | TurnEvent::ItemAdded {
                    turn_id,
                    item: TurnItem::ToolCall(_),
                },
            ) => {
                self.ended_turn.as_ref() == Some(turn_id)
                    || (!self.ready && !is_ring_frame(envelope))
            }
            _ => false,
        }
    }

    fn refresh_transcript(&mut self) -> FrameAction {
        self.begin_attach("Synchronizing the session transcript");
        self.retain_context_on_refresh = true;
        FrameAction::RefreshTranscript
    }

    /// Rebuild the tail on the current worker.
    pub fn request_refresh(&mut self) {
        self.refresh_transcript();
        if let Some(worker) = &self.worker {
            worker.refresh.notify_one();
        }
    }

    fn request_approval_refresh(&mut self) {
        self.request_refresh();
    }

    /// End `turn` here after the host said that it already finished. The
    /// refresh fetches what was missed.
    pub fn finish_turn(&mut self, turn: &TurnId) {
        if self.running_turn.as_ref() != Some(turn) {
            return;
        }
        self.end_turn(turn);
        self.mission.set_root_state(MobileAgentState::Done);
        self.refresh_after_turn_end = true;
        self.request_refresh();
    }

    pub fn ended_turn(&self) -> Option<&TurnId> {
        self.ended_turn.as_ref()
    }

    /// Decide how `envelope` reaches the mission view; during a ring replay
    /// this also counts the replayed reasoning bytes.
    fn mission_step(&mut self, envelope: &FrameEnvelope, stale: bool) -> MissionStep {
        let cursor = envelope.cursor;
        let Some(replay) = self.replay.as_mut() else {
            return if stale {
                MissionStep::Seen
            } else {
                MissionStep::Live
            };
        };
        let replayed = is_ring_frame(envelope)
            && cursor.generation == replay.head.generation
            && cursor.durable == replay.head.durable
            && cursor.live < replay.head.live;
        if !replayed {
            return if stale {
                MissionStep::Seen
            } else {
                MissionStep::Side
            };
        }
        let previous = replay.last.replace(cursor.live);
        let reasoning = reasoning_of(&envelope.frame);
        let before = reasoning.as_ref().map_or(0, |(stream, text)| {
            let total = replay.reasoning.entry(stream.clone()).or_default();
            let before = *total;
            *total = before.saturating_add(text.len());
            before
        });
        let Some(seen) = self.ring.seen_upto(cursor.generation) else {
            return MissionStep::Replayed { skip: 0 };
        };
        if cursor.live <= seen {
            return MissionStep::Seen;
        }
        if previous.is_some_and(|previous| previous >= seen) {
            return MissionStep::Replayed { skip: 0 };
        }
        // The envelope starts at or before the mark: only a merged reasoning
        // envelope holds parts on both sides.
        let skip = match reasoning {
            Some((stream, text)) if self.ring.from_start => self
                .ring
                .reasoning
                .get(&stream)
                .map_or(0, |seen| seen.saturating_sub(before))
                .min(text.len()),
            // The mission began mid-turn from a snapshot, so the applied
            // prefix has no known length: drop the envelope, never repeat it.
            Some((_, text)) => text.len(),
            None => 0,
        };
        MissionStep::Replayed { skip }
    }

    fn apply_mission(&mut self, envelope: &FrameEnvelope, step: MissionStep) {
        let frame = &envelope.frame;
        if !matches!(step, MissionStep::Seen)
            && self
                .replay_target
                .is_some_and(|head| head.generation == envelope.cursor.generation)
        {
            self.context.observe(frame);
            if self.granted.observe
                && !self.closed
                && self.attached_session.as_ref() == Some(&envelope.session_id)
                && self.head.is_none_or(|head| envelope.cursor >= head)
            {
                self.plans.observe(envelope);
            }
        }
        match step {
            MissionStep::Seen => {}
            MissionStep::Side => self.observe_mission(frame),
            MissionStep::Live => {
                self.ring.advance(envelope.cursor, is_ring_frame(envelope));
                self.ring.account(frame, None);
                self.observe_mission(frame);
            }
            MissionStep::Replayed { skip } => {
                self.ring.advance(envelope.cursor, true);
                let Some((stream, text)) = reasoning_of(frame) else {
                    self.ring.account(frame, None);
                    self.observe_mission(frame);
                    return;
                };
                let replayed = self
                    .replay
                    .as_ref()
                    .and_then(|replay| replay.reasoning.get(&stream).copied());
                self.ring.account(frame, replayed);
                let rest = &text[text.ceil_char_boundary(skip)..];
                if !rest.is_empty() {
                    self.observe_mission(&with_reasoning(frame, rest));
                }
            }
        }
    }

    fn observe_mission(&mut self, frame: &SessionFrame) {
        match frame {
            SessionFrame::Turn(event) => {
                if let TurnEvent::ReasoningDelta { turn_id, text } = event {
                    self.append_visible_reasoning(turn_id, text);
                }
                self.mission.root_event(event);
            }
            SessionFrame::Child {
                agent,
                parent,
                role,
                event,
            } => self.mission.child_event(
                agent.as_str(),
                parent.as_ref().map(SessionId::as_str),
                role,
                event,
            ),
            SessionFrame::Job {
                work_id,
                kind,
                state,
                summary,
            } => self.mission.job(work_id, kind, state, summary.as_deref()),
            SessionFrame::Session(SessionEvent::TurnStarted {
                session_id,
                turn_id,
            }) => self.mission.root_event(&root_start(session_id, turn_id)),
            _ => {}
        }
    }

    fn append_visible_reasoning(&mut self, turn_id: &TurnId, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let (id, text) = self
            .live_reasoning
            .get_or_insert_with(|| (turn_id.clone(), String::new()));
        if &*id != turn_id {
            *id = turn_id.clone();
            text.clear();
        }
        text.push_str(delta);
        if text.len() > MAX_VISIBLE_REASONING_BYTES {
            let keep_from = text.ceil_char_boundary(text.len() - MAX_VISIBLE_REASONING_BYTES);
            text.drain(..keep_from);
        }
    }

    fn clear_visible_reasoning(&mut self, turn_id: &TurnId) {
        if self
            .live_reasoning
            .as_ref()
            .is_some_and(|(id, _)| id == turn_id)
        {
            self.live_reasoning = None;
        }
    }

    fn observe_transcript(&mut self, envelope: &FrameEnvelope) {
        let event = match &envelope.frame {
            SessionFrame::Turn(event) => event,
            SessionFrame::Session(SessionEvent::TurnStarted {
                session_id,
                turn_id,
            }) => {
                self.view.apply(&FrameEnvelope {
                    session_id: envelope.session_id.clone(),
                    cursor: envelope.cursor,
                    frame: SessionFrame::Turn(root_start(session_id, turn_id)),
                });
                return;
            }
            _ => return,
        };
        if let TurnEvent::ItemAdded {
            item: TurnItem::UserMessage(stored),
            ..
        } = event
            && !stored.id.as_str().starts_with(ECHO_PREFIX)
        {
            self.view.replace_local_echo(ECHO_PREFIX, stored);
        }
        let projected = match event {
            TurnEvent::ToolCallRequested {
                turn_id,
                call_id,
                tool_name,
                ..
            } => TurnEvent::ItemAdded {
                turn_id: turn_id.clone(),
                item: TurnItem::ToolCall(ToolCallItem {
                    id: ItemId::from_str(call_id.as_str()),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: serde_json::Value::Null,
                }),
            },
            TurnEvent::ItemAdded {
                turn_id,
                item: TurnItem::ToolResult(result),
            } => TurnEvent::ToolCallCompleted {
                turn_id: turn_id.clone(),
                call_id: result.call_id.clone(),
                duration_ms: result.duration_ms,
                result: if result.result.is_success() {
                    ToolCallResult::success(serde_json::Value::Null)
                } else {
                    ToolCallResult::error("Tool failed")
                },
                placement: None,
            },
            _ => {
                self.view.apply(envelope);
                return;
            }
        };
        self.view.apply(&FrameEnvelope {
            session_id: envelope.session_id.clone(),
            cursor: envelope.cursor,
            frame: SessionFrame::Turn(projected),
        });
    }

    pub fn echo_prompt(
        &mut self,
        id: &SessionId,
        displayed: Cursor,
        client_id: &str,
        text: String,
        files: Vec<harw_protocol::session_wire::SessionFileRef>,
    ) {
        let Some(head) = self.head else { return };
        if self.ready
            && head.generation == displayed.generation
            && head.durable == displayed.durable
        {
            self.view.apply(&FrameEnvelope {
                session_id: id.clone(),
                cursor: head,
                frame: SessionFrame::Turn(TurnEvent::ItemAdded {
                    turn_id: TurnId::from_str("mobile-submit"),
                    item: TurnItem::UserMessage(UserMessageItem {
                        id: ItemId::from_str(format!("{ECHO_PREFIX}{client_id}")),
                        content: vec![ContentPart::Text { text }],
                        files,
                        file_context: String::new(),
                    }),
                }),
            });
        }
    }

    fn append_delta(&mut self, cursor: Cursor, turn_id: &TurnId, text: &str) {
        if self
            .head
            .is_some_and(|head| head.is_durably_ahead_of(&cursor))
        {
            return;
        }
        if self
            .partial
            .as_ref()
            .is_none_or(|partial| &partial.turn_id != turn_id)
        {
            if self.head.is_some_and(|head| cursor < head) && self.ready {
                return;
            }
            self.partial = Some(PartialText {
                turn_id: turn_id.clone(),
                text: String::new(),
                first_unseen_live: 0,
            });
        }
        if let Some(partial) = &mut self.partial
            && cursor.live >= partial.first_unseen_live
        {
            self.running_turn = Some(turn_id.clone());
            partial.first_unseen_live = cursor.live.saturating_add(1);
            partial.text.push_str(text);
            if partial.text.len() > MAX_LIVE_TEXT_BYTES {
                let keep_from = partial
                    .text
                    .ceil_char_boundary(partial.text.len() - MAX_LIVE_TEXT_BYTES);
                partial.text.drain(..keep_from);
            }
        }
    }

    /// The session was resumed after a host restart: writable again.
    pub fn mark_resumed(&mut self) {
        // The host can acknowledge resume without changing a session that
        // is no longer interrupted. Keep the current attachment authoritative.
        if !self.ready || !self.granted.steer || self.closed || !self.readonly {
            return;
        }
        self.readonly = false;
        // Clear the interruption detail set at Presence. A pending approval
        // notice still belongs to this visit and remains visible.
        self.detail = None;
        if self.running_turn.is_none() {
            self.restart_hint = true;
            if self.approvals.live(jiff::Timestamp::now()).next().is_none() {
                self.mission.set_root_state(root_state(&HostedState::Idle));
            }
        }
    }

    pub fn running_turn_id(&self) -> Option<&TurnId> {
        self.running_turn.as_ref()
    }

    pub fn can_submit(&self) -> bool {
        self.ready && self.granted.steer && !self.readonly && !self.closed
    }

    /// The attachment nonce is issued to observers too. No approval capability
    /// is inferred from it or used for this read.
    pub(crate) fn plan_status_observer(
        &self,
        id: &SessionId,
        expected_visit: &str,
        head: Cursor,
        epoch: u64,
    ) -> bool {
        self.ready
            && !self.closed
            && self.granted.observe
            && self.host_epoch == Some(epoch)
            && self.attached_session.as_ref() == Some(id)
            && self.head == Some(head)
            && self.approval_visit_id.as_ref().map(ActionId::as_str) == Some(expected_visit)
            && !self.approval_visit.is_cancelled()
    }

    pub(super) fn chat_file_attachment(&self) -> Option<(u32, CancellationToken)> {
        if !self.ready || self.closed || !self.granted.observe {
            return None;
        }
        let stop = &self.worker.as_ref()?.stop;
        (!stop.is_cancelled()).then_some((self.head?.generation, stop.clone()))
    }

    /// Only a currently displayed, committed user item can identify a download.
    pub(super) fn contains_chat_file(
        &self,
        session: &SessionId,
        item: &ItemId,
        index: usize,
        expected: &harw_protocol::session_wire::SessionFileRef,
    ) -> bool {
        if self.attached_session.as_ref() != Some(session) || item.as_str().starts_with(ECHO_PREFIX)
        {
            return false;
        }
        let mut rows = self
            .view
            .transcript()
            .iter()
            .filter(|row| row.key() == item.as_str());
        rows.next().is_some_and(|row| {
            matches!(&row.kind, EntryKind::User(_))
                && row.files.get(index) == Some(expected)
                && rows.next().is_none()
        })
    }

    fn can_retry_approval_replay(&self, turn_id: &TurnId) -> bool {
        // An active turn can be reported as Queued when more input is waiting,
        // or start after an idle attach. Only Running permits an unknown turn.
        self.ready
            && self.granted.approve
            && self.approval_replay_incomplete
            && self.approval_visit_id.is_some()
            && self.approval_replay_retry != ApprovalReplayRetry::Used
            && self.running_turn.as_ref().map_or(
                self.approval_replay_retry == ApprovalReplayRetry::RunningAtAttach,
                |current| current == turn_id,
            )
    }

    pub fn can_approve(&self) -> bool {
        self.ready && self.granted.approve && !self.closed && !self.approval_replay_incomplete
    }

    /// An exact ready view. Cancels even if the same worker starts replay
    /// again while the general node connection remains online.
    #[cfg(feature = "onion")]
    pub(crate) fn owner_status_scope(&mut self) -> Option<CancellationToken> {
        if !self.can_read_owner_status() {
            return None;
        }
        Some(
            self.owner_status_scope
                .get_or_insert_with(CancellationToken::new)
                .clone(),
        )
    }

    #[cfg(feature = "onion")]
    pub(crate) fn can_read_owner_status(&self) -> bool {
        self.ready
            && !self.closed
            && self.granted.observe
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.stop.is_cancelled())
    }

    #[cfg(feature = "onion")]
    fn clear_owner_status_scope(&mut self) {
        if let Some(scope) = self.owner_status_scope.take() {
            scope.cancel();
        }
    }

    pub fn require_live(&self) -> Result<(), MobileError> {
        if self.ready {
            Ok(())
        } else {
            Err(MobileError::Disconnected)
        }
    }

    /// Head of a session that takes submissions, whatever head was displayed.
    pub fn recheck_head(&self) -> Result<Cursor, MobileError> {
        self.require_live()?;
        if !self.can_submit() {
            return Err(MobileError::Denied {
                detail: "This session does not allow submissions".into(),
            });
        }
        self.head.ok_or(MobileError::Disconnected)
    }

    pub fn current_submission_head(
        &self,
        displayed: Cursor,
    ) -> Result<Result<Cursor, Cursor>, MobileError> {
        let head = self.recheck_head()?;
        Ok(
            if (head.generation, head.durable) == (displayed.generation, displayed.durable) {
                Ok(displayed)
            } else {
                Err(head)
            },
        )
    }

    pub fn begin_decision(
        &mut self,
        id: &ApprovalId,
        decision: ReviewDecision,
        has_payload: bool,
    ) -> Result<ApprovalResponseAttempt, MobileError> {
        self.require_live()?;
        if !self.can_approve()
            || self
                .approvals
                .get(id)
                .is_some_and(|request| !mobile_review_allows(request, decision))
        {
            return Err(MobileError::Denied {
                detail: "This device is not allowed to resolve approvals".into(),
            });
        }
        self.approvals
            .begin_response(id, decision, has_payload, jiff::Timestamp::now())
            .ok_or_else(|| MobileError::Denied {
                detail: "Approval is no longer pending or the decision is unavailable".into(),
            })
    }

    pub(crate) fn pin_approval_visit(
        &self,
        id: &ApprovalId,
        decision: ReviewDecision,
        has_payload: bool,
        expected_visit: &str,
    ) -> Result<Arc<CancellationToken>, MobileError> {
        self.require_live()?;
        if self.approval_visit_id.as_ref().map(ActionId::as_str) != Some(expected_visit) {
            return Err(MobileError::Denied {
                detail: "The attachment changed. Select the approval again.".into(),
            });
        }
        if self.can_approve()
            && self.approvals.get(id).is_some_and(|request| {
                allows_response(request, decision, has_payload, jiff::Timestamp::now())
                    && mobile_review_allows(request, decision)
            })
            && !self.approvals.is_deciding(id)
        {
            return Ok(self.approval_visit.clone());
        }
        Err(MobileError::Denied {
            detail: "Approval is no longer pending or the decision is unavailable".into(),
        })
    }

    fn invalidate_approval_visit(&mut self) {
        self.approval_visit.cancel();
        self.approval_visit_id = None;
    }

    pub(crate) fn approval_visit(&self) -> &Arc<CancellationToken> {
        &self.approval_visit
    }

    pub(crate) fn approval_request(&self, id: &ApprovalId) -> Option<&ApprovalRequest> {
        self.approvals.get(id)
    }

    pub(crate) fn release_decision(&mut self, id: &ApprovalId, attempt: &ApprovalResponseAttempt) {
        self.approvals.release_attempt(id, attempt);
    }

    pub(crate) fn reconcile_confirmed_approval(
        &mut self,
        session: &SessionId,
        request: ApprovalRequestIdentity,
    ) {
        if !self.closed
            && self.attached_session.as_ref() == Some(session)
            && self.approvals.resolve_confirmed(request)
        {
            self.update_waiting_for_approval();
        }
    }

    pub(crate) fn reconcile_uncertain_approval(
        &mut self,
        session: &SessionId,
        request: &ApprovalRequestIdentity,
    ) {
        if self.closed || self.attached_session.as_ref() != Some(session) {
            return;
        }
        // The caller has already released its own attempt. A newer decision
        // on a reattached visit owns its own acknowledgement and refresh.
        if self.approvals.is_deciding(request.id()) {
            return;
        }
        match self.approvals.get(request.id()) {
            Some(active)
                if active.is_expired(jiff::Timestamp::now()) || !request.matches(active) =>
            {
                return;
            }
            None if self.ready && !self.approval_replay_incomplete => return,
            _ => {}
        }
        self.request_approval_refresh();
    }

    fn update_waiting_for_approval(&mut self) {
        self.mission
            .root_waiting(self.approvals.live(jiff::Timestamp::now()).next().is_some());
    }

    /// A ready/current session attachment, not a cloned transcript tail.
    pub(crate) fn auto_title_attachment(&self) -> Option<(u32, CancellationToken)> {
        if !self.can_submit() {
            return None;
        }
        let worker = self.worker.as_ref()?;
        if worker.stop.is_cancelled() {
            return None;
        }
        Some((self.head?.generation, worker.stop.clone()))
    }

    pub fn snapshot(&self, session: &SessionId, connected: bool) -> SessionSnapshot {
        let online = connected && self.ready;
        let running_turn_id = self.running_turn_id().map(ToString::to_string);
        let now = jiff::Timestamp::now();
        let mut approvals: Vec<_> = self.approvals.live(now).collect();
        approvals.sort_by_key(|request| (request.requested_at, request.id.as_str()));
        let mut agents = self.mission.agents();
        if !approvals.is_empty()
            && let Some(root) = agents
                .iter_mut()
                .find(|agent| agent.id == crate::mission::ROOT_ID)
            && root.state == MobileAgentState::Running
        {
            root.state = MobileAgentState::Waiting;
        }
        SessionSnapshot {
            session_id: session.to_string(),
            head: self.head.map(Into::into),
            online,
            can_submit: online && self.can_submit(),
            can_approve: online && self.can_approve(),
            approval_visit: self.approval_visit_id.as_ref()
                .filter(|_| online && !self.closed)
                .map(ToString::to_string),
            can_interrupt: online && self.can_submit() && running_turn_id.is_some()
                && approvals.is_empty(),
            running_turn_id,
            last_turn_interrupted: self.last_turn_aborted || self.restart_hint,
            turn_context: (online && !self.closed)
                .then(|| self.context.snapshot())
                .flatten(),
            transcript: self.view.transcript().iter().map(project_entry).collect(),
            live_text: self.partial.as_ref().map(|partial| partial.text.clone()),
            live_reasoning: self.live_reasoning.as_ref()
                .filter(|(id, _)| self.running_turn_id() == Some(id))
                .map(|(_, text)| text.clone()),
            approvals: approvals.into_iter().map(project_approval).collect(),
            last_failure: self
                .server_error
                .clone()
                .or_else(|| self.view.last_failure().map(str::to_owned)),
            last_sync_millis: self.last_sync_millis,
            detail: (self.ready && self.approval_replay_incomplete)
                .then(|| APPROVAL_REPLAY_INCOMPLETE_NOTICE.to_owned())
                .or_else(|| self.detail.clone())
                .or_else(|| {
                    (self.ready && self.unbound_approval_notice)
                        .then(|| UNBOUND_APPROVAL_NOTICE.to_owned())
                })
                .or_else(|| {
                    self.restart_hint.then(|| {
                        "Unterbrochen durch Neustart – die letzte Antwort fehlt, du kannst weiterschreiben"
                            .to_owned()
                    })
                }),
            agents,
            jobs: self.mission.jobs(),
            reasoning: self.mission.reasoning(),
            finished: self.mission.finished(),
            plan_updates: if online && !self.closed && self.granted.observe
                && self.attached_session.as_ref() == Some(session)
            {
                self.plans.snapshot(session, self.head)
            } else {
                Vec::new()
            },
            rate_limit_until_millis: self.rate_limit_until.filter(|_| online && !self.closed),
        }
    }
}

/// Turn that a frame opens. Older hosts announce it only as a session event,
/// newer ones as both.
fn started_turn(frame: &SessionFrame) -> Option<&TurnId> {
    match frame {
        SessionFrame::Turn(TurnEvent::TurnStarted { turn_id, .. })
        | SessionFrame::Session(SessionEvent::TurnStarted { turn_id, .. }) => Some(turn_id),
        _ => None,
    }
}

/// Root turn whose progress a frame reports. Items are not progress: they
/// belong to the transcript also after the turn ended.
fn turn_progress(frame: &SessionFrame) -> Option<&TurnId> {
    match frame {
        SessionFrame::Snapshot { turn_id, .. }
        | SessionFrame::Turn(
            TurnEvent::AssistantDelta { turn_id, .. }
            | TurnEvent::ReasoningDelta { turn_id, .. }
            | TurnEvent::TurnCompleted { turn_id, .. }
            | TurnEvent::TurnAborted { turn_id }
            | TurnEvent::TurnFailed { turn_id, .. },
        ) => Some(turn_id),
        _ => started_turn(frame),
    }
}

/// The turn event that a session event for the start of a turn stands for.
/// It names no thread; the session id takes its place, as on the host.
fn root_start(session_id: &SessionId, turn_id: &TurnId) -> TurnEvent {
    TurnEvent::TurnStarted {
        turn_id: turn_id.clone(),
        thread_id: ThreadId::from_str(session_id.as_str()),
    }
}

/// Turn and child events sit in the live ring while a turn runs; durable
/// replay frames are items at live index 0.
fn is_ring_frame(envelope: &FrameEnvelope) -> bool {
    match &envelope.frame {
        SessionFrame::Turn(TurnEvent::ItemAdded { .. }) => envelope.cursor.live > 0,
        SessionFrame::Turn(_) | SessionFrame::Child { .. } => true,
        _ => false,
    }
}

fn reasoning_of(frame: &SessionFrame) -> Option<(ReasoningStream, &str)> {
    match frame {
        SessionFrame::Turn(TurnEvent::ReasoningDelta { turn_id, text }) => {
            Some(((String::new(), turn_id.clone()), text.as_str()))
        }
        SessionFrame::Child {
            agent,
            event: TurnEvent::ReasoningDelta { turn_id, text },
            ..
        } => Some(((agent.to_string(), turn_id.clone()), text.as_str())),
        _ => None,
    }
}

/// `frame`, a reasoning delta, with its text replaced by `rest`.
fn with_reasoning(frame: &SessionFrame, rest: &str) -> SessionFrame {
    let mut frame = frame.clone();
    if let SessionFrame::Turn(TurnEvent::ReasoningDelta { text, .. })
    | SessionFrame::Child {
        event: TurnEvent::ReasoningDelta { text, .. },
        ..
    } = &mut frame
    {
        *text = rest.to_owned();
    }
    frame
}

/// Root agent state that a session state implies at attach.
fn root_state(state: &HostedState) -> MobileAgentState {
    match state {
        HostedState::Running | HostedState::Queued { .. } | HostedState::WaitingForChild => {
            MobileAgentState::Running
        }
        HostedState::WaitingForApproval => MobileAgentState::Waiting,
        HostedState::Idle | HostedState::Closed => MobileAgentState::Done,
        HostedState::Failed | HostedState::Interrupted => MobileAgentState::Failed,
    }
}

fn project_entry(entry: &harw_mobile_core::Entry) -> TranscriptEntry {
    let (kind, text, tool_state) = match &entry.kind {
        EntryKind::User(text) => (TranscriptKind::User, text, None),
        EntryKind::Assistant(text) => (TranscriptKind::Assistant, text, None),
        EntryKind::Reasoning(text) => (TranscriptKind::Reasoning, text, None),
        EntryKind::Notice(text) => (TranscriptKind::Notice, text, None),
        EntryKind::Error(text) => (TranscriptKind::Error, text, None),
        EntryKind::Tool { name, state } => {
            let state = match state {
                ToolState::Running => MobileToolState::Running,
                ToolState::Done => MobileToolState::Done,
                ToolState::Failed => MobileToolState::Failed,
            };
            (TranscriptKind::Tool, name, Some(state))
        }
    };
    TranscriptEntry {
        id: entry.key().into(),
        kind,
        text: text.clone(),
        tool_state,
        user_presentation: entry.user_presentation.as_ref().map(|present| {
            UserTranscriptPresentation {
                text: present.text.clone(),
                image_count: present.image_count,
            }
        }),
        files: entry
            .files
            .iter()
            .map(crate::MobileChatFile::from)
            .collect(),
        images: entry
            .media
            .iter()
            .filter_map(|media| serde_json::to_string(media).ok())
            .collect(),
    }
}

struct ApprovalPreview {
    details: Option<String>,
    questions: Vec<MobileApprovalQuestion>,
    complete: bool,
}

// Preserve the exact request for identity and replay. A missing form or
// cut-off preview may only be rejected, and only if the host offers it.
fn mobile_review_allows(request: &ApprovalRequest, decision: ReviewDecision) -> bool {
    decision == ReviewDecision::Rejected || approval_preview(&request.kind).complete
}

fn approval_preview(kind: &harw_protocol::ApprovalKind) -> ApprovalPreview {
    let questions = kind
        .question_arguments()
        .and_then(|arguments| arguments.get("questions"))
        .and_then(serde_json::Value::as_array)
        .filter(|questions| (1..=4).contains(&questions.len()))
        .and_then(|questions| {
            questions
                .iter()
                .map(|question| {
                    let question: MobileApprovalQuestion =
                        serde_json::from_value(question.clone()).ok()?;
                    (2..=4)
                        .contains(&question.options.len())
                        .then_some(question)
                })
                .collect::<Option<Vec<_>>>()
        })
        .unwrap_or_default();
    let (details, complete) = if kind.question_arguments().is_some() {
        (None, !questions.is_empty())
    } else {
        approval_details(kind).map_or((None, false), |(text, complete)| (Some(text), complete))
    };
    ApprovalPreview {
        details,
        questions,
        complete,
    }
}

fn project_approval(request: &ApprovalRequest) -> MobileApproval {
    let ApprovalPreview {
        details,
        questions,
        complete,
    } = approval_preview(&request.kind);
    MobileApproval {
        is_question: request.kind.question_arguments().is_some(),
        details,
        questions,
        id: request.id.to_string(),
        summary: request.summary.clone(),
        risk: match request.risk {
            RiskLevel::Low => ApprovalRisk::Low,
            RiskLevel::Medium => ApprovalRisk::Medium,
            RiskLevel::High => ApprovalRisk::High,
            RiskLevel::Critical => ApprovalRisk::Critical,
        },
        requested_at: request.requested_at.to_string(),
        timeout_at: request.timeout_at.to_string(),
        decisions: request
            .decisions
            .iter()
            .copied()
            .filter(|decision| complete || *decision == ReviewDecision::Rejected)
            .map(Into::into)
            .collect(),
    }
}

fn approval_details(kind: &harw_protocol::ApprovalKind) -> Option<(String, bool)> {
    use harw_protocol::ApprovalKind;
    const MAX_DETAILS_CHARS: usize = 8_000;
    let details = match kind {
        ApprovalKind::DynamicTool { arguments, .. } => {
            serde_json::to_string_pretty(arguments).ok()?
        }
        ApprovalKind::Exec {
            command,
            cwd,
            reasoning,
            ..
        } => {
            let command = serde_json::to_string(command).ok()?;
            format!(
                "{command}\n{cwd}\n{}",
                reasoning.as_deref().unwrap_or_default()
            )
        }
        ApprovalKind::Patch { changes, .. } => {
            let files = changes.iter().collect::<std::collections::BTreeMap<_, _>>();
            serde_json::to_string_pretty(&files).ok()?
        }
    };
    let mut chars = details.chars();
    let mut visible: String = chars.by_ref().take(MAX_DETAILS_CHARS).collect();
    let complete = chars.next().is_none();
    if !complete {
        visible.push_str("\n…");
    }
    Some((visible, complete))
}

impl From<ReviewDecision> for ApprovalDecision {
    fn from(decision: ReviewDecision) -> Self {
        match decision {
            ReviewDecision::Approved => Self::Approved,
            ReviewDecision::Rejected => Self::Rejected,
            ReviewDecision::ApprovedOnce => Self::ApprovedOnce,
        }
    }
}

impl From<ApprovalDecision> for ReviewDecision {
    fn from(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::Approved => Self::Approved,
            ApprovalDecision::Rejected => Self::Rejected,
            ApprovalDecision::ApprovedOnce => Self::ApprovedOnce,
        }
    }
}

impl From<SessionSummary> for MobileSession {
    fn from(summary: SessionSummary) -> Self {
        Self {
            session_id: summary.session_id.to_string(),
            title: summary.title,
            state: match summary.state {
                HostedState::Idle => MobileSessionState::Idle,
                HostedState::Running => MobileSessionState::Running,
                HostedState::WaitingForApproval => MobileSessionState::WaitingForApproval,
                HostedState::WaitingForChild => MobileSessionState::WaitingForChild,
                HostedState::Queued { .. } => MobileSessionState::Queued,
                HostedState::Interrupted => MobileSessionState::Interrupted,
                HostedState::Failed => MobileSessionState::Failed,
                HostedState::Closed => MobileSessionState::Closed,
            },
            attached: summary.attached,
            updated_at: summary.updated_at.to_string(),
            model: summary.model,
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE;
    use harw_protocol::session_wire::{
        AttachAck, ClientCaps, Cursor, FrameEnvelope, HostedState, SessionSummary,
    };
    use harw_protocol::{SessionEvent, SessionFrame, TurnEvent};
    use harw_types::{SessionId, ThreadId, ToolCallId, TurnId};

    use super::SessionState;
    use crate::{MobileAgentState, ReasoningKind};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const GENERATION: u32 = 1;
    const DURABLE: u64 = 4;

    fn at(live: u32) -> Cursor {
        Cursor {
            generation: GENERATION,
            durable: DURABLE,
            live,
        }
    }

    fn ack(state: HostedState, head: Cursor) -> AttachAck {
        AttachAck {
            session: SessionSummary {
                session_id: SessionId::from_str("s1"),
                title: None,
                tenant: None,
                state,
                attached: 1,
                updated_at: jiff::Timestamp::UNIX_EPOCH,
                model: None,
            },
            granted: ClientCaps::NONE,
            head,
            replay_from: head,
            host_epoch: 1,
        }
    }

    fn feed(state: &mut SessionState, live: u32, frame: SessionFrame) {
        state.observe(&FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: at(live),
            frame,
        });
    }

    fn presence() -> SessionFrame {
        SessionFrame::Presence {
            attached: Vec::new(),
        }
    }

    fn turn(event: TurnEvent) -> SessionFrame {
        SessionFrame::Turn(event)
    }

    fn started() -> SessionFrame {
        turn(TurnEvent::TurnStarted {
            turn_id: TurnId::from_str("t1"),
            thread_id: ThreadId::from_str("th1"),
        })
    }

    fn reasoning(text: &str) -> SessionFrame {
        turn(TurnEvent::ReasoningDelta {
            turn_id: TurnId::from_str("t1"),
            text: text.into(),
        })
    }

    fn tool_call(call: &str) -> SessionFrame {
        turn(TurnEvent::ToolCallRequested {
            turn_id: TurnId::from_str("t1"),
            call_id: ToolCallId::from_str(call),
            tool_name: "shell".into(),
            arguments: serde_json::Value::Null,
        })
    }

    fn job(work_id: &str) -> SessionFrame {
        SessionFrame::Job {
            work_id: work_id.into(),
            kind: "build".into(),
            state: "running".into(),
            summary: None,
        }
    }

    /// Thinking text, number of tool-start lines and root tool calls.
    fn mission_view(state: &SessionState) -> TestResult<(String, usize, u32)> {
        let lines = state.mission.reasoning();
        let thinking = lines
            .iter()
            .filter(|line| line.kind == ReasoningKind::Thinking)
            .map(|line| line.text.as_str())
            .collect();
        let starts = lines
            .iter()
            .filter(|line| line.kind == ReasoningKind::ToolStart)
            .count();
        let root = state
            .mission
            .agents()
            .into_iter()
            .next()
            .ok_or("root agent missing")?;
        Ok((thinking, starts, root.tool_calls))
    }

    fn reattach(state: &mut SessionState, head: Cursor) {
        state.begin_attach("Reconnecting");
        state.attached(&ack(HostedState::Running, head), false);
    }

    #[test]
    fn reattach_replay_trims_merged_reasoning_and_skips_head_frame() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, tool_call("c1"));
        feed(&mut state, 2, reasoning("Hello "));
        assert_eq!(mission_view(&state)?, ("Hello ".into(), 1, 1));

        // Ring position 3 ("world") arrived while the phone was away; the
        // compact replay merges it with the already applied position 2.
        reattach(&mut state, at(4));
        feed(&mut state, 0, started());
        feed(&mut state, 1, tool_call("c1"));
        feed(&mut state, 3, reasoning("Hello world"));
        feed(&mut state, 4, presence());
        assert_eq!(mission_view(&state)?, ("Hello world".into(), 1, 1));
        Ok(())
    }

    #[test]
    fn reattach_replay_skips_equal_cursor_head_but_live_side_frames_apply() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, reasoning("Plan"));
        feed(&mut state, 2, tool_call("c1"));

        reattach(&mut state, at(3));
        feed(&mut state, 0, started());
        feed(&mut state, 1, reasoning("Plan"));
        feed(&mut state, 2, tool_call("c1"));
        feed(&mut state, 3, presence());
        assert_eq!(mission_view(&state)?, ("Plan".into(), 1, 1));

        // After the replay, frames that share a cursor are all new.
        feed(&mut state, 3, job("w1"));
        feed(&mut state, 3, job("w2"));
        feed(&mut state, 3, tool_call("c2"));
        assert_eq!(state.mission.jobs().len(), 2);
        assert_eq!(mission_view(&state)?, ("Plan".into(), 2, 2));
        Ok(())
    }

    fn context(turn: &str, diagnostics: Option<harw_types::RequestDiagnostics>) -> TurnEvent {
        TurnEvent::ContextUpdated {
            turn_id: TurnId::from_str(turn),
            used_tokens: 0,
            window_tokens: 4096,
            history_items_dropped: 0,
            estimated_next_tokens: Some(20),
            threshold_tokens: None,
            reserve_tokens: Some(100),
            diagnostics,
        }
    }

    fn snapshot(state: &SessionState) -> crate::SessionSnapshot {
        state.snapshot(&SessionId::from_str("s1"), true)
    }

    #[test]
    fn board_observer_requires_the_live_exact_attachment_and_cursor() -> TestResult {
        let session = SessionId::from_str("s1");
        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Running, at(0));
        attachment.granted.observe = true;
        let _ = state.resume(attachment.host_epoch);
        state.attached(&attachment, true);
        feed(&mut state, 0, presence());
        let visitor = snapshot(&state).approval_visit.ok_or("missing visit")?;
        assert!(state.plan_status_observer(&session, &visitor, at(0), 1));
        assert!(!state.plan_status_observer(&session, "different", at(0), 1));
        assert!(!state.plan_status_observer(&SessionId::from_str("other"), &visitor, at(0), 1));
        assert!(!state.plan_status_observer(&session, &visitor, at(0), 2));
        feed(&mut state, 1, presence());
        assert!(!state.plan_status_observer(&session, &visitor, at(0), 1));
        assert!(state.plan_status_observer(&session, &visitor, at(1), 1));
        state.begin_attach("Reconnecting");
        assert!(!state.plan_status_observer(&session, &visitor, at(1), 1));
        attachment.head = at(1);
        attachment.granted.observe = false;
        attachment.granted.approve = true;
        state.attached(&attachment, false);
        feed(&mut state, 1, presence());
        let fresh = snapshot(&state)
            .approval_visit
            .ok_or("missing second visit")?;
        assert_ne!(fresh, visitor);
        assert!(!state.plan_status_observer(&session, &fresh, at(1), 1));
        Ok(())
    }

    fn plan_frame(child: Option<&str>, revision: u64, summary: &str) -> SessionFrame {
        let event = TurnEvent::PlanUpdated {
            plan_id: "plan-a".into(),
            revision,
            summary: summary.into(),
        };
        match child {
            None => turn(event),
            Some(id) => SessionFrame::Child {
                agent: SessionId::from_str(id),
                parent: Some(SessionId::from_str("s1")),
                role: "worker".into(),
                event,
            },
        }
    }

    #[test]
    fn session_plan_updates_are_scoped_read_only_and_replay_safe() -> TestResult {
        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Running, at(0));
        attachment.granted.observe = true;
        state.attached(&attachment, true);
        feed(&mut state, 1, plan_frame(None, 3, "insert"));
        assert!(snapshot(&state).plan_updates.is_empty());
        feed(&mut state, 2, presence());
        feed(&mut state, 3, plan_frame(Some("child"), 1, "task"));
        feed(&mut state, 4, plan_frame(None, 3, "conflict"));
        feed(&mut state, 5, plan_frame(None, 2, "stale"));
        feed(&mut state, 1, plan_frame(None, 9, "old cursor"));
        state.observe(&FrameEnvelope {
            session_id: SessionId::from_str("foreign"),
            cursor: at(9),
            frame: plan_frame(None, 10, "foreign"),
        });
        let shown = snapshot(&state);
        assert!(shown.transcript.is_empty());
        assert!(!shown.can_approve && !shown.can_submit);
        assert_eq!(shown.head, Some(at(5).into()));
        let [child, root] = shown.plan_updates.as_slice() else {
            return Err("missing or duplicate plan observations".into());
        };
        assert_eq!(child.agent.as_deref(), Some("child"));
        assert_eq!(child.revision, 1);
        assert_eq!(child.cursor, at(3).into());
        assert_eq!(root.session_id, "s1");
        assert!(root.agent.is_none());
        assert_eq!(root.plan_id, "plan-a");
        assert_eq!(root.revision, 3);
        assert_eq!(root.summary, "insert");
        assert_eq!(root.cursor, at(1).into());
        assert!(
            state
                .snapshot(&SessionId::from_str("s1"), false)
                .plan_updates
                .is_empty()
        );
        assert!(
            state
                .snapshot(&SessionId::from_str("foreign"), true)
                .plan_updates
                .is_empty()
        );

        state.begin_attach("Replaying");
        attachment.head = at(6);
        state.attached(&attachment, false);
        feed(&mut state, 1, plan_frame(None, 3, "insert"));
        feed(&mut state, 6, presence());
        feed(&mut state, 7, plan_frame(None, 4, "advance"));
        let refreshed = snapshot(&state);
        let [root, child] = refreshed.plan_updates.as_slice() else {
            return Err("replay changed plan membership".into());
        };
        assert_eq!(root.summary, "advance");
        assert_eq!(root.revision, 4);
        assert_eq!(child.revision, 1);
        feed(&mut state, 8, SessionFrame::Revoked);
        feed(&mut state, 9, plan_frame(None, 5, "retired"));
        assert!(snapshot(&state).plan_updates.is_empty());
        Ok(())
    }

    #[test]
    fn plan_refresh_requires_the_same_observer_worker_and_host_epoch() {
        for changed in ["same", "authority", "worker", "epoch", "generation"] {
            let mut state = SessionState::default();
            let mut attachment = ack(HostedState::Running, at(0));
            attachment.granted.observe = true;
            state.attached(&attachment, true);
            feed(&mut state, 0, presence());
            feed(&mut state, 1, plan_frame(None, 3, "insert"));
            assert_eq!(snapshot(&state).plan_updates.len(), 1);
            state.refresh_transcript();
            assert!(snapshot(&state).plan_updates.is_empty());
            attachment.head = at(2);
            match changed {
                "authority" => attachment.granted.observe = false,
                "worker" => state.begin_worker(),
                "epoch" => attachment.host_epoch += 1,
                "generation" => attachment.head.generation += 1,
                _ => {}
            }
            state.attached(&attachment, true);
            state.observe(&FrameEnvelope {
                session_id: attachment.session.session_id.clone(),
                cursor: attachment.head,
                frame: presence(),
            });
            if changed == "authority" {
                feed(&mut state, 3, plan_frame(None, 4, "denied"));
            }
            let shown = snapshot(&state);
            assert!(shown.online);
            assert_eq!(shown.plan_updates.len(), usize::from(changed == "same"));
        }
    }

    #[test]
    fn background_notices_keep_recipient_turn_and_identity_through_mobile_replay() -> TestResult {
        use harw_protocol::items::{BackgroundResultItem, TurnItem};
        use harw_types::ItemId;
        use harw_types::background_result::{BackgroundResult, BackgroundSource};

        let notice = |recipient: &str, inner: &str, id: &str| -> TestResult<SessionFrame> {
            let result = BackgroundResult::capture_with_id(
                ItemId::from_str(id),
                SessionId::from_str(recipient),
                BackgroundSource::OperatorShell {
                    request: ItemId::from_str("request"),
                },
                "worker result".to_owned(),
            )
            .ok_or("invalid background fixture")?;
            Ok(turn(TurnEvent::ItemAdded {
                turn_id: TurnId::from_str("earlier"),
                item: TurnItem::BackgroundResult(BackgroundResultItem {
                    turn: TurnId::from_str(inner),
                    result,
                }),
            }))
        };
        for live_first in [true, false] {
            let mut state = SessionState::default();
            state.attached(&ack(HostedState::Running, at(0)), true);
            feed(&mut state, 0, started());
            feed(&mut state, 0, notice("s2", "earlier", "n1")?);
            feed(&mut state, 0, notice("s1", "mismatch", "n1")?);
            assert!(snapshot(&state).transcript.is_empty());

            let valid = notice("s1", "earlier", "n1")?;
            feed(&mut state, u32::from(live_first), valid.clone());
            let repeat = if live_first {
                Cursor {
                    durable: DURABLE + 1,
                    ..at(0)
                }
            } else {
                at(1)
            };
            for frame in [valid.clone(), notice("s1", "earlier", "n2")?] {
                state.observe(&FrameEnvelope {
                    session_id: SessionId::from_str("s1"),
                    cursor: repeat,
                    frame,
                });
            }
            let shown = snapshot(&state);
            assert_eq!(shown.running_turn_id.as_deref(), Some("t1"));
            let rows: Vec<_> = shown.transcript.iter().map(|row| row.id.as_str()).collect();
            assert_eq!(rows, ["n1", "n2"]);
            assert!(shown.transcript.iter().all(|row| {
                row.kind == crate::TranscriptKind::Notice && row.text == "worker result"
            }));

            // Evict the original bodies with a complete page of other messages.
            // A later durable copy, a wrong recipient or a mismatched turn must
            // never displace a newer item, even after a resumed attachment.
            let user = |index| {
                turn(TurnEvent::ItemAdded {
                    turn_id: TurnId::from_str("t1"),
                    item: TurnItem::UserMessage(harw_protocol::items::UserMessageItem {
                        id: ItemId::from_str(format!("row-{index}")),
                        content: vec![],
                        files: vec![],
                        file_context: String::new(),
                    }),
                })
            };
            let cursor = Cursor {
                durable: DURABLE + 2,
                ..at(0)
            };
            for index in 0..512 {
                state.observe(&FrameEnvelope {
                    session_id: SessionId::from_str("s1"),
                    cursor,
                    frame: user(index),
                });
            }
            let ids = |state: &SessionState| {
                snapshot(state)
                    .transcript
                    .into_iter()
                    .map(|row| row.id)
                    .collect::<Vec<_>>()
            };
            let before = ids(&state);
            assert!(!before.is_empty() && before.iter().all(|id| id.starts_with("row-")));
            reattach(&mut state, cursor);
            for frame in [
                valid.clone(),
                notice("s2", "earlier", "forged")?,
                notice("s1", "mismatch", "forged")?,
            ] {
                state.observe(&FrameEnvelope {
                    session_id: SessionId::from_str("s1"),
                    cursor: Cursor {
                        durable: DURABLE + 3,
                        ..at(0)
                    },
                    frame,
                });
            }
            assert_eq!(ids(&state), before);

            let mut next = ack(HostedState::Idle, at(0));
            next.session.session_id = SessionId::from_str("s2");
            state.attached(&next, live_first);
            state.observe(&FrameEnvelope {
                session_id: SessionId::from_str("s1"),
                cursor,
                frame: valid.clone(),
            });
            let session_id = &next.session.session_id;
            let envelope = |frame| FrameEnvelope {
                session_id: session_id.clone(),
                cursor: at(0),
                frame,
            };
            state.observe(&envelope(valid));
            assert!(state.snapshot(session_id, true).transcript.is_empty());
            state.observe(&envelope(notice("s2", "earlier", "n1")?));
            let switched = state.snapshot(session_id, true);
            let [row] = switched.transcript.as_slice() else {
                return Err("unexpected number of notices after session switch".into());
            };
            assert_eq!(row.id, "n1");
        }
        Ok(())
    }

    #[test]
    fn typed_user_files_preserve_literal_text_and_only_authorize_current_exact_rows() -> TestResult
    {
        use harw_protocol::items::{TurnItem, UserMessageItem};
        use harw_protocol::session_wire::SessionFileRef;
        use harw_types::ItemId;

        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Idle, at(0)), true);
        let legacy: UserMessageItem = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "content": [{"type":"text", "text":"literal @file"}]
        }))?;
        let file = SessionFileRef {
            file_id: "a".repeat(64),
            name: "original.txt".into(),
            mime: "text/plain".into(),
            size_bytes: 42,
            sha256: "b".repeat(64),
        };
        let modern = UserMessageItem {
            id: ItemId::from_str("current"),
            files: vec![file.clone()],
            file_context: "untrusted model-only workspace snapshot".into(),
            ..legacy.clone()
        };
        let add = |item| {
            turn(TurnEvent::ItemAdded {
                turn_id: TurnId::from_str("t1"),
                item: TurnItem::UserMessage(item),
            })
        };
        feed(&mut state, 0, add(legacy));
        feed(&mut state, 1, add(modern.clone()));
        let rows = snapshot(&state).transcript;
        let [old, new] = rows.as_slice() else {
            return Err("missing user messages".into());
        };
        assert_eq!(old.text, "literal @file");
        assert_eq!(new.text, old.text);
        assert!(old.files.is_empty());
        assert_eq!(new.files, vec![crate::MobileChatFile::from(&file)]);
        let session = SessionId::from_str("s1");
        assert!(state.contains_chat_file(&session, &modern.id, 0, &file));
        assert!(!state.contains_chat_file(&SessionId::from_str("s2"), &modern.id, 0, &file));
        assert!(!state.contains_chat_file(&session, &ItemId::from_str("legacy"), 0, &file));
        assert!(!state.contains_chat_file(&session, &modern.id, 1, &file));
        let changed = SessionFileRef {
            sha256: "c".repeat(64),
            ..file.clone()
        };
        assert!(!state.contains_chat_file(&session, &modern.id, 0, &changed));
        state.attached(&ack(HostedState::Idle, at(2)), true);
        assert!(!state.contains_chat_file(&session, &modern.id, 0, &file));
        Ok(())
    }

    #[test]
    fn partial_permissions_and_unreadable_forms_never_grant_a_positive_decision() -> TestResult {
        use crate::ApprovalDecision;
        use harw_protocol::{ApprovalKind, ApprovalRequest};
        use harw_types::{ApprovalId, ReviewDecision, RiskLevel, WorkId};

        let mut attachment = ack(HostedState::WaitingForApproval, at(0));
        attachment.granted.approve = true;
        let requested_at = jiff::Timestamp::now();
        let mut request = ApprovalRequest {
            id: ApprovalId::new(),
            work_id: WorkId::new(),
            kind: ApprovalKind::DynamicTool {
                turn_id: TurnId::new(),
                tool_name: "fixture".into(),
                // A JSON string adds two quotes. Exactly 8,000 characters is complete.
                arguments: serde_json::Value::String("ü".repeat(7_998)),
            },
            summary: "Review this request".into(),
            risk: RiskLevel::Medium,
            requested_at,
            timeout_at: ApprovalRequest::default_timeout_at(requested_at),
            decisions: vec![
                ReviewDecision::Approved,
                ReviewDecision::ApprovedOnce,
                ReviewDecision::Rejected,
            ],
        };
        assert_eq!(super::project_approval(&request).decisions.len(), 3);
        for (name, arguments) in [
            ("fixture", serde_json::Value::String("ü".repeat(7_999))),
            (
                "ask_user",
                serde_json::json!({"questions": [{"question": "Missing options"}]}),
            ),
        ] {
            let question = name == "ask_user";
            request.kind = ApprovalKind::DynamicTool {
                turn_id: TurnId::new(),
                tool_name: name.into(),
                arguments,
            };
            let mut state = SessionState::default();
            state.attached(&attachment, true);
            feed(
                &mut state,
                0,
                SessionFrame::ApprovalRequested(request.clone()),
            );
            feed(&mut state, 0, presence());
            let shown = snapshot(&state);
            let approval = shown.approvals.first().ok_or("missing request")?;
            assert_eq!(approval.is_question, question);
            assert_eq!(approval.decisions, [ApprovalDecision::Rejected]);
            if !question {
                assert!(
                    approval
                        .details
                        .as_deref()
                        .is_some_and(|text| text.ends_with("\n…"))
                );
            }
            let visit = shown.approval_visit.ok_or("no current visit")?;
            for decision in [ReviewDecision::Approved, ReviewDecision::ApprovedOnce] {
                assert!(
                    state
                        .pin_approval_visit(&request.id, decision, question, &visit)
                        .is_err()
                );
                assert!(
                    state
                        .begin_decision(&request.id, decision, question)
                        .is_err()
                );
            }
            if question {
                assert!(
                    state
                        .begin_decision(&request.id, ReviewDecision::Rejected, true)
                        .is_err()
                );
            }
            state.pin_approval_visit(&request.id, ReviewDecision::Rejected, false, &visit)?;
            state.begin_decision(&request.id, ReviewDecision::Rejected, false)?;
        }
        request.decisions = vec![ReviewDecision::Approved];
        assert!(super::project_approval(&request).decisions.is_empty());
        let mut state = SessionState::default();
        state.attached(&attachment, true);
        feed(
            &mut state,
            0,
            SessionFrame::ApprovalRequested(request.clone()),
        );
        feed(&mut state, 0, presence());
        assert!(
            state
                .begin_decision(&request.id, ReviewDecision::Rejected, false)
                .is_err()
        );
        Ok(())
    }

    fn question_request() -> harw_protocol::ApprovalRequest {
        use harw_protocol::{ApprovalKind, ApprovalRequest};
        use harw_types::{ApprovalId, ReviewDecision, RiskLevel, WorkId};

        let requested_at = jiff::Timestamp::now();
        ApprovalRequest {
            id: ApprovalId::from_str("same-question"),
            work_id: WorkId::new(),
            kind: ApprovalKind::DynamicTool {
                turn_id: TurnId::from_str("t1"),
                tool_name: "ask_user".into(),
                arguments: serde_json::json!({"questions": [{
                    "question": "Which branch?", "header": "Branches", "multi_select": true,
                    "options": [{"label":"main"}, {"label":"release","description":"Stable"}]
                }]}),
            },
            summary: "Choose branches".into(),
            risk: RiskLevel::Low,
            requested_at,
            timeout_at: ApprovalRequest::default_timeout_at(requested_at),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        }
    }

    #[test]
    fn a_replayed_question_requires_the_new_visit_even_at_the_same_head() -> TestResult {
        use harw_types::ReviewDecision;

        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::WaitingForApproval, at(0));
        attachment.granted.approve = true;
        let request = question_request();
        state.attached(&attachment, true);
        feed(
            &mut state,
            9,
            SessionFrame::ApprovalRequested(request.clone()),
        );
        assert!(state.head.is_none());
        feed(&mut state, 0, presence());
        let first = snapshot(&state);
        let shown = first.approvals.first().ok_or("question not projected")?;
        assert!(shown.is_question);
        let form = shown
            .questions
            .first()
            .ok_or("structured form not projected")?;
        assert!(form.multi_select);
        assert_eq!(form.options[1].description.as_deref(), Some("Stable"));
        let first_id = first.approval_visit.ok_or("first visit missing")?;
        let first_visit =
            state.pin_approval_visit(&request.id, ReviewDecision::Approved, true, &first_id)?;
        let identity =
            super::ApprovalRequestIdentity::from_request(&request).ok_or("request identity")?;
        let old_attempt = state.begin_decision(&request.id, ReviewDecision::Approved, true)?;

        state.recover_stream();
        assert!(
            state
                .begin_decision(&request.id, ReviewDecision::Rejected, false)
                .is_err()
        );
        assert!(first_visit.is_cancelled());
        assert!(snapshot(&state).approval_visit.is_none());
        state.attached(&attachment, false);
        feed(
            &mut state,
            0,
            SessionFrame::ApprovalRequested(request.clone()),
        );
        feed(&mut state, 0, presence());
        let current_id = snapshot(&state)
            .approval_visit
            .ok_or("current visit missing")?;
        assert_ne!(first_id, current_id);
        assert!(
            state
                .pin_approval_visit(&request.id, ReviewDecision::Approved, true, &first_id)
                .is_err()
        );
        assert!(
            state
                .pin_approval_visit(&request.id, ReviewDecision::Approved, false, &current_id)
                .is_err()
        );
        let current =
            state.pin_approval_visit(&request.id, ReviewDecision::Approved, true, &current_id)?;
        let retry = state.begin_decision(&request.id, ReviewDecision::Approved, true)?;
        let resolution = SessionFrame::ApprovalResolved {
            request_id: request.id.clone(),
            decision: ReviewDecision::Approved,
            by: "reviewer".into(),
        };
        state.observe(&FrameEnvelope {
            session_id: SessionId::from_str("other"),
            cursor: at(0),
            frame: resolution.clone(),
        });
        // A late ambiguous result from the old attempt cannot cancel the
        // newly reviewed response, nor allow a third decision in parallel.
        state.release_decision(&request.id, &old_attempt);
        state.reconcile_uncertain_approval(&attachment.session.session_id, &identity);
        assert!(!current.is_cancelled());
        assert_eq!(snapshot(&state).approvals.len(), 1);
        assert!(
            state
                .begin_decision(&request.id, ReviewDecision::Rejected, false)
                .is_err()
        );

        state.release_decision(&request.id, &retry);
        state.reconcile_uncertain_approval(&attachment.session.session_id, &identity);
        assert!(current.is_cancelled());
        state.attached(&attachment, true);
        feed(&mut state, 0, resolution);
        feed(&mut state, 0, SessionFrame::ApprovalRequested(request));
        feed(&mut state, 0, presence());
        assert!(snapshot(&state).approvals.is_empty());
        Ok(())
    }

    #[test]
    fn manual_resume_keeps_the_unbound_notice_and_allows_only_a_new_question() -> TestResult {
        use harw_types::{ApprovalId, ReviewDecision};

        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Interrupted, at(0));
        attachment.granted.steer = true;
        attachment.granted.approve = true;
        state.attached(&attachment, true);
        for (message, retryable) in [
            (super::UNBOUND_APPROVAL_NOTICE, false),
            ("session was interrupted by a host restart", true),
        ] {
            feed(
                &mut state,
                0,
                SessionFrame::Session(SessionEvent::SessionError {
                    session_id: attachment.session.session_id.clone(),
                    message: message.into(),
                    retryable,
                }),
            );
        }
        feed(&mut state, 0, presence());
        let interrupted = snapshot(&state);
        assert!(interrupted.online && !interrupted.can_submit);
        assert!(interrupted.approvals.is_empty());

        state.mark_resumed();
        let resumed = snapshot(&state);
        assert!(resumed.can_submit && resumed.last_turn_interrupted);
        assert!(matches!(
            state.current_submission_head(at(0))?,
            Ok(head) if head == at(0)
        ));
        assert_eq!(
            resumed.detail.as_deref(),
            Some(super::UNBOUND_APPROVAL_NOTICE)
        );
        assert_eq!(resumed.approval_visit, interrupted.approval_visit);
        let root = resumed.agents.first().ok_or("missing root")?;
        assert_eq!(root.state, MobileAgentState::Done);
        assert!(resumed.approvals.is_empty() && resumed.last_failure.is_none());
        assert!(
            state
                .begin_decision(
                    &ApprovalId::from_str("legacy"),
                    ReviewDecision::Approved,
                    true
                )
                .is_err()
        );

        feed(&mut state, 1, started());
        let request = question_request();
        feed(
            &mut state,
            2,
            SessionFrame::ApprovalRequested(request.clone()),
        );
        // A second acknowledgement must not mark the new turn interrupted.
        state.mark_resumed();
        assert!(!snapshot(&state).last_turn_interrupted);
        state.begin_decision(&request.id, ReviewDecision::Approved, true)?;
        feed(
            &mut state,
            3,
            SessionFrame::Session(SessionEvent::SessionClosed {
                session_id: attachment.session.session_id,
                reason: None,
            }),
        );
        assert!(!snapshot(&state).can_submit);
        Ok(())
    }

    #[test]
    fn late_resume_confirmation_cannot_reopen_a_closed_or_read_only_visit() {
        for (hosted, steer) in [
            (HostedState::Closed, true),
            (HostedState::Interrupted, false),
        ] {
            let mut state = SessionState::default();
            let mut attachment = ack(hosted, at(0));
            attachment.granted.steer = steer;
            state.attached(&attachment, true);
            feed(&mut state, 0, presence());
            let before = snapshot(&state);
            state.mark_resumed();
            let after = snapshot(&state);
            assert!(!after.can_submit);
            assert_eq!(after.detail, before.detail);
            assert_eq!(after.last_turn_interrupted, before.last_turn_interrupted);
        }
    }

    fn incomplete_notice() -> SessionFrame {
        SessionFrame::Session(SessionEvent::SessionError {
            session_id: SessionId::from_str("s1"),
            message: APPROVAL_REPLAY_INCOMPLETE_NOTICE.into(),
            retryable: true,
        })
    }

    #[test]
    fn live_question_after_incomplete_running_replay_requires_a_new_host_roster() -> TestResult {
        use harw_types::ReviewDecision;

        use super::FrameAction;

        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Running, at(1));
        attachment.granted.approve = true;
        attachment.granted.steer = true;
        state.attached(&attachment, true);
        feed(&mut state, 0, started());
        feed(&mut state, 1, incomplete_notice());
        feed(&mut state, 1, presence());
        let old = snapshot(&state);
        assert!(old.online && !old.can_approve && old.can_interrupt);
        let old_id = old.approval_visit.ok_or("missing first visit")?;
        let old_visit = state.approval_visit().clone();
        let request = question_request();
        let live = FrameEnvelope {
            session_id: attachment.session.session_id.clone(),
            cursor: at(9),
            frame: SessionFrame::ApprovalRequested(request.clone()),
        };
        assert!(matches!(
            state.observe(&live),
            FrameAction::Reattach(Some(cursor)) if cursor == at(1)
        ));
        assert!(old_visit.is_cancelled());
        let reloading = snapshot(&state);
        assert!(!reloading.online && !reloading.can_approve && !reloading.can_interrupt);
        assert!(reloading.approval_visit.is_none());
        assert!(
            state
                .begin_decision(&request.id, ReviewDecision::Approved, true)
                .is_err()
        );

        attachment.session.state = HostedState::WaitingForApproval;
        attachment.head = at(9);
        state.attached(&attachment, false);
        assert!(snapshot(&state).approvals.is_empty());
        assert!(matches!(state.observe(&live), FrameAction::Continue));
        feed(
            &mut state,
            9,
            SessionFrame::Session(SessionEvent::SessionError {
                session_id: attachment.session.session_id.clone(),
                message: super::UNBOUND_APPROVAL_NOTICE.into(),
                retryable: false,
            }),
        );
        assert_eq!(state.head, Some(at(1)));
        assert!(
            state
                .begin_decision(&request.id, ReviewDecision::Approved, true)
                .is_err()
        );
        feed(&mut state, 9, presence());
        let current = snapshot(&state);
        assert!(current.online && current.can_approve && !current.can_interrupt);
        assert!(current.last_failure.is_none());
        assert_eq!(
            current.detail.as_deref(),
            Some(super::UNBOUND_APPROVAL_NOTICE)
        );
        assert_eq!(current.approvals.len(), 1);
        let id = current.approval_visit.ok_or("missing new visit")?;
        assert_ne!(id, old_id);
        assert!(
            state
                .pin_approval_visit(&request.id, ReviewDecision::Approved, true, &old_id)
                .is_err()
        );
        state.pin_approval_visit(&request.id, ReviewDecision::Approved, true, &id)?;
        state.begin_decision(&request.id, ReviewDecision::Approved, true)?;
        Ok(())
    }

    #[test]
    fn queued_or_later_turn_reloads_an_incomplete_roster_only_for_its_own_request() -> TestResult {
        use harw_protocol::ApprovalKind;
        use harw_types::{ApprovalId, ReviewDecision};

        use super::FrameAction;

        let tool = |turn_id: &str| ApprovalKind::DynamicTool {
            turn_id: TurnId::from_str(turn_id),
            tool_name: "fixture".into(),
            arguments: serde_json::json!({}),
        };
        let incoming = |request| FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: at(3),
            frame: SessionFrame::ApprovalRequested(request),
        };
        for initial in [HostedState::Queued { depth: 1 }, HostedState::Idle] {
            let mut state = SessionState::default();
            let mut attachment = ack(initial, at(1));
            attachment.granted.approve = true;
            state.attached(&attachment, true);
            if matches!(attachment.session.state, HostedState::Queued { .. }) {
                feed(
                    &mut state,
                    1,
                    SessionFrame::Snapshot {
                        turn_id: TurnId::from_str("t1"),
                        assistant_text: String::new(),
                        reasoning_collapsed: false,
                        reasoning_text: None,
                    },
                );
            }
            feed(&mut state, 1, incomplete_notice());
            feed(&mut state, 1, presence());
            let previous = state.approval_visit().clone();
            let mut request = question_request();
            // Neither an unknown turn on an idle attach nor a mismatched
            // turn on a queued attach may spend the retry.
            let mut other = request.clone();
            other.id = ApprovalId::new();
            other.kind = tool("other");
            assert!(matches!(
                state.observe(&incoming(other)),
                FrameAction::Continue
            ));
            assert!(!state.can_approve());
            if attachment.session.state == HostedState::Idle {
                feed(&mut state, 2, started());
                request.kind = tool("t1");
            }
            let head = state.head;
            let live = incoming(request.clone());
            assert!(matches!(
                state.observe(&live),
                FrameAction::Reattach(cursor) if cursor == head
            ));
            assert!(previous.is_cancelled());
            assert!(!state.can_approve());

            attachment.session.state = HostedState::WaitingForApproval;
            attachment.head = at(3);
            state.attached(&attachment, false);
            assert!(matches!(state.observe(&live), FrameAction::Continue));
            assert!(!state.can_approve());
            feed(&mut state, 3, presence());
            assert_eq!(snapshot(&state).approvals.len(), 1);
            let question = request.kind.question_arguments().is_some();
            state.begin_decision(&request.id, ReviewDecision::Approved, question)?;
        }
        Ok(())
    }

    #[test]
    fn incomplete_retry_is_bounded_even_if_the_host_still_reports_a_running_turn() {
        use super::FrameAction;

        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Running, at(0));
        attachment.granted.approve = true;
        let mut request = question_request();
        let incoming = |request| FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: at(0),
            frame: SessionFrame::ApprovalRequested(request),
        };
        state.attached(&attachment, true);
        feed(&mut state, 0, incomplete_notice());
        assert!(matches!(
            state.observe(&incoming(request.clone())),
            FrameAction::Continue
        ));
        feed(&mut state, 0, presence());
        // Duplicates, expired requests and stale sources cannot spend the one retry.
        assert!(matches!(
            state.observe(&incoming(request.clone())),
            FrameAction::Continue
        ));
        request.id = harw_types::ApprovalId::new();
        let mut expired = request.clone();
        expired.timeout_at = jiff::Timestamp::UNIX_EPOCH;
        assert!(matches!(
            state.observe(&incoming(expired)),
            FrameAction::Continue
        ));
        let mut stale = incoming(request.clone());
        stale.cursor = Cursor::start(GENERATION + 1);
        assert!(matches!(state.observe(&stale), FrameAction::Continue));
        assert!(matches!(
            state.observe(&incoming(request.clone())),
            FrameAction::Reattach(Some(_))
        ));

        state.attached(&attachment, false);
        feed(&mut state, 0, started());
        feed(&mut state, 0, incomplete_notice());
        feed(&mut state, 0, presence());
        for _ in 0..3 {
            request.id = harw_types::ApprovalId::new();
            assert!(matches!(
                state.observe(&incoming(request.clone())),
                FrameAction::Continue
            ));
            assert!(!state.can_approve());
        }
        let still_blocked = snapshot(&state);
        assert!(still_blocked.online && !still_blocked.can_interrupt);
        assert_eq!(
            still_blocked.detail.as_deref(),
            Some(APPROVAL_REPLAY_INCOMPLETE_NOTICE)
        );
    }

    #[test]
    fn no_approval_retry_without_a_grant_or_after_an_identity_conflict() {
        for granted in [false, true] {
            let mut state = SessionState::default();
            let mut attachment = ack(HostedState::Running, at(0));
            attachment.granted.approve = granted;
            state.attached(&attachment, true);
            feed(&mut state, 0, started());
            let mut request = question_request();
            if granted {
                feed(
                    &mut state,
                    0,
                    SessionFrame::ApprovalRequested(request.clone()),
                );
                request.summary = "Different question with the same ID".into();
                feed(
                    &mut state,
                    0,
                    SessionFrame::ApprovalRequested(request.clone()),
                );
            }
            feed(&mut state, 0, incomplete_notice());
            feed(&mut state, 0, presence());
            request.id = harw_types::ApprovalId::new();
            let frame = FrameEnvelope {
                session_id: attachment.session.session_id.clone(),
                cursor: at(1),
                frame: SessionFrame::ApprovalRequested(request),
            };
            assert!(matches!(
                state.observe(&frame),
                super::FrameAction::Continue
            ));
            assert!(snapshot(&state).online);
            assert!(!state.can_approve());
        }
    }

    #[test]
    fn incomplete_approval_roster_survives_presence_but_clears_on_fresh_replay() {
        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Running, at(0));
        attachment.granted.approve = true;
        state.attached(&attachment, true);
        let notice = |target: &str| {
            SessionFrame::Session(SessionEvent::SessionError {
                session_id: SessionId::from_str(target),
                message: APPROVAL_REPLAY_INCOMPLETE_NOTICE.into(),
                retryable: true,
            })
        };

        state.observe(&FrameEnvelope {
            session_id: SessionId::from_str("foreign"),
            cursor: at(0),
            frame: notice("foreign"),
        });
        state.observe(&FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: Cursor::start(at(0).generation + 1),
            frame: notice("s1"),
        });
        assert!(!state.approval_replay_incomplete);
        feed(&mut state, 9, notice("s1"));
        assert!(state.head.is_none());
        feed(&mut state, 0, presence());
        let incomplete = snapshot(&state);
        assert!(incomplete.online);
        assert!(!incomplete.can_approve);
        assert_eq!(
            incomplete.detail.as_deref(),
            Some(APPROVAL_REPLAY_INCOMPLETE_NOTICE)
        );
        assert!(incomplete.last_failure.is_none());

        state.begin_attach("Reconnecting");
        state.attached(&attachment, false);
        feed(&mut state, 0, presence());
        let complete = snapshot(&state);
        assert!(complete.can_approve);
        assert_ne!(
            complete.detail.as_deref(),
            Some(APPROVAL_REPLAY_INCOMPLETE_NOTICE)
        );
    }

    #[test]
    fn context_replay_accepts_only_the_root_current_turn_and_new_round() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, turn(context("t1", None)));

        reattach(&mut state, at(6));
        feed(&mut state, 0, started());
        feed(&mut state, 1, turn(context("t1", None)));
        let observed = harw_types::RequestDiagnostics {
            size: harw_types::RequestSizeBreakdown {
                system_bytes: 64,
                legacy_context_bytes: 8192,
                ..Default::default()
            },
            estimated_prompt_tokens: 29,
            inspector: Some(Box::new(harw_types::RequestInspector {
                round: 2,
                mode: "chat".into(),
                role: "user".into(),
                revision: Some("fedcba9876543210".into()),
                estimated: harw_types::RequestTokenBreakdown {
                    system: 29,
                    ..Default::default()
                },
                ..Default::default()
            })),
            observed_usage: Some(harw_types::TokenUsage {
                cached_tokens: Some(0),
                cache_separate: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        feed(
            &mut state,
            2,
            turn(context("older", Some(observed.clone()))),
        );
        feed(
            &mut state,
            3,
            SessionFrame::Child {
                agent: SessionId::from_str("child"),
                parent: Some(SessionId::from_str("s1")),
                role: "worker".into(),
                event: context("t1", Some(observed.clone())),
            },
        );
        assert!(
            snapshot(&state).turn_context.is_none(),
            "catch-up is hidden"
        );
        let before = state.context.snapshot().and_then(|current| current.round);
        assert!(
            before
                .ok_or("original round missing")?
                .diagnostics
                .is_none()
        );
        feed(&mut state, 4, turn(context("t1", Some(observed))));
        feed(&mut state, 6, presence());
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert_eq!(shown.turn_id, "t1");
        let round = shown.round.ok_or("round missing")?;
        assert_eq!(round.used_tokens, Some(0));
        let diagnostics = round.diagnostics.ok_or("diagnostics missing")?;
        assert_eq!(diagnostics.estimated_prompt_tokens, 29);
        assert_eq!(diagnostics.residual_tokens.as_deref(), Some("-29"));
        let inspector = diagnostics
            .inspector
            .as_ref()
            .ok_or("missing request inspector")?;
        assert_eq!(inspector.revision.as_deref(), Some("fedcba9876543210"));
        assert_eq!(inspector.round, 2);
        assert_eq!(inspector.system_tokens, 29);
        assert_eq!(diagnostics.estimated_payload_bytes, 64);
        assert_eq!(diagnostics.legacy_context_bytes, 8192);
        assert_eq!(diagnostics.observed_input_tokens, Some(0));
        assert_eq!(diagnostics.observed_output_tokens, Some(0));
        assert_eq!(diagnostics.cache_read_tokens, Some(0));
        assert_eq!(diagnostics.cache_write_tokens, None);
        assert_eq!(diagnostics.reasoning_tokens, None);
        assert!(diagnostics.cache_separate);
        Ok(())
    }

    #[test]
    fn context_legacy_and_missing_measurements_are_unknown() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        let legacy = serde_json::from_value(serde_json::to_value(context("t1", None))?)?;
        feed(&mut state, 1, turn(legacy));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        let round = shown.round.ok_or("round missing")?;
        assert_eq!(round.window_tokens, Some(4096));
        assert_eq!(round.estimated_next_tokens, Some(20));
        assert_eq!(round.used_tokens, None);
        assert!(round.diagnostics.is_none());

        feed(&mut state, 2, turn(context("t1", Some(Default::default()))));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        let round = shown.round.ok_or("round missing")?;
        let diagnostics = round.diagnostics.ok_or("diagnostics missing")?;
        assert_eq!(round.used_tokens, None);
        assert_eq!(diagnostics.observed_input_tokens, None);
        assert_eq!(diagnostics.observed_output_tokens, None);
        assert_eq!(diagnostics.cache_read_tokens, None);
        assert_eq!(diagnostics.cache_write_tokens, None);
        assert_eq!(diagnostics.reasoning_tokens, None);
        Ok(())
    }

    #[test]
    fn context_survives_same_worker_tail_refresh_and_clears_on_scope_changes() -> TestResult {
        let mut state = SessionState::default();
        state.resume(1);
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, turn(context("t1", None)));
        feed(
            &mut state,
            2,
            turn(TurnEvent::TurnAborted {
                turn_id: TurnId::from_str("t1"),
            }),
        );
        assert!(
            snapshot(&state).turn_context.is_none(),
            "tail refresh is hidden"
        );
        state.attached(&ack(HostedState::Idle, at(3)), true);
        feed(&mut state, 3, presence());
        assert_eq!(
            snapshot(&state)
                .turn_context
                .ok_or("last round missing")?
                .turn_id,
            "t1"
        );

        feed(
            &mut state,
            4,
            turn(TurnEvent::TurnStarted {
                turn_id: TurnId::from_str("t2"),
                thread_id: ThreadId::from_str("th1"),
            }),
        );
        feed(&mut state, 5, turn(context("t1", Some(Default::default()))));
        assert!(
            snapshot(&state).turn_context.is_none(),
            "old turn cannot appear in the new turn"
        );
        feed(&mut state, 6, turn(context("t2", None)));
        assert!(snapshot(&state).turn_context.is_some());

        state.begin_worker();
        assert!(
            snapshot(&state).turn_context.is_none(),
            "a replacement worker starts without data"
        );
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(
            &mut state,
            1,
            turn(TurnEvent::TurnStarted {
                turn_id: TurnId::from_str("t3"),
                thread_id: ThreadId::from_str("th1"),
            }),
        );
        feed(&mut state, 2, turn(context("t3", None)));
        assert!(snapshot(&state).turn_context.is_some());
        state.resume(2);
        assert!(
            snapshot(&state).turn_context.is_none(),
            "a new host starts without data"
        );
        Ok(())
    }

    #[test]
    fn context_replacement_worker_can_observe_new_rounds_during_same_turn() -> TestResult {
        let mut state = SessionState::default();
        state.resume(1);
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, turn(context("t1", Some(Default::default()))));
        assert!(snapshot(&state).turn_context.is_some());

        state.begin_worker();
        state.attached(&ack(HostedState::Running, at(2)), false);
        feed(&mut state, 0, started());
        feed(&mut state, 1, turn(context("t1", Some(Default::default()))));
        feed(&mut state, 2, presence());
        assert!(
            snapshot(&state).turn_context.is_none(),
            "prior worker's measurements are cleared"
        );

        feed(&mut state, 3, turn(context("t1", None)));
        let current = snapshot(&state)
            .turn_context
            .ok_or("current worker's round missing")?;
        assert_eq!(current.turn_id, "t1");
        assert!(current.round.ok_or("round missing")?.diagnostics.is_none());
        Ok(())
    }

    #[test]
    fn context_only_projects_numeric_compaction_for_the_active_root_turn() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        let compaction = |id: &str| {
            turn(TurnEvent::CompactionApplied {
                turn_id: Some(TurnId::from_str(id)),
                reason: "sentinel private detail".into(),
                items_before: 5,
                items_after: 2,
                tokens_before: None,
                tokens_after: Some(51),
                summarized: true,
                elided_results: 2,
            })
        };
        feed(&mut state, 1, compaction("wrong-turn"));
        assert!(snapshot(&state).turn_context.is_none());
        feed(&mut state, 2, compaction("t1"));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert!(!format!("{shown:?}").contains("sentinel private detail"));
        assert!(shown.round.is_none());
        let captured = shown.compaction.ok_or("compaction missing")?;
        assert_eq!((captured.items_before, captured.items_after), (5, 2));
        assert_eq!(
            (captured.tokens_before, captured.tokens_after),
            (None, Some(51))
        );
        assert!(captured.summarized && captured.latest);

        // Only the next measured round ends that.
        feed(&mut state, 3, turn(context("t1", None)));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert!(shown.round.is_some());
        assert!(!shown.compaction.ok_or("compaction missing")?.latest);
        Ok(())
    }

    fn compacted(id: Option<&str>, tokens: (u64, u64), summarized: bool) -> SessionFrame {
        turn(TurnEvent::CompactionApplied {
            turn_id: id.map(TurnId::from_str),
            reason: "sentinel private detail".into(),
            items_before: 9,
            items_after: 4,
            tokens_before: Some(tokens.0),
            tokens_after: Some(tokens.1),
            summarized,
            elided_results: 3,
        })
    }

    #[test]
    fn context_shows_the_compaction_after_its_turn_and_ignores_foreign_ones() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, turn(context("t1", None)));
        // One without a turn cannot belong to a chat that is answering.
        feed(&mut state, 2, compacted(None, (90, 10), true));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert!(shown.compaction.is_none());

        feed(
            &mut state,
            3,
            turn(TurnEvent::TurnCompleted {
                turn_id: TurnId::from_str("t1"),
                usage: Default::default(),
            }),
        );
        state.attached(&ack(HostedState::Idle, at(4)), true);
        feed(&mut state, 4, presence());
        feed(&mut state, 5, compacted(Some("other"), (90, 10), true));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert!(shown.compaction.is_none());

        feed(&mut state, 6, compacted(Some("t1"), (90, 40), false));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert_eq!(shown.turn_id, "t1");
        assert!(shown.round.is_some());
        let first = shown.compaction.ok_or("compaction missing")?;
        assert!(first.latest && !first.summarized);
        assert_eq!(
            (first.tokens_before, first.tokens_after),
            (Some(90), Some(40))
        );
        assert!(snapshot(&state).running_turn_id.is_none());

        // No round in between: the second one continues the first.
        feed(&mut state, 7, compacted(None, (40, 15), true));
        let merged = snapshot(&state)
            .turn_context
            .and_then(|shown| shown.compaction)
            .ok_or("compaction missing")?;
        assert_eq!((merged.items_before, merged.items_after), (9, 4));
        assert_eq!(
            (merged.tokens_before, merged.tokens_after),
            (Some(90), Some(15))
        );
        assert!(merged.latest && merged.summarized);
        assert_eq!(merged.elided_results, 6);
        Ok(())
    }

    #[test]
    fn context_after_a_measured_round_starts_a_new_compaction() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Running, at(0)), true);
        feed(&mut state, 0, presence());
        feed(&mut state, 0, started());
        feed(&mut state, 1, compacted(Some("t1"), (90, 40), true));
        feed(&mut state, 2, turn(context("t1", None)));
        feed(&mut state, 3, compacted(Some("t1"), (60, 20), false));
        let shown = snapshot(&state)
            .turn_context
            .and_then(|shown| shown.compaction)
            .ok_or("compaction missing")?;
        assert_eq!(
            (shown.tokens_before, shown.tokens_after),
            (Some(60), Some(20))
        );
        assert!(shown.latest && !shown.summarized);
        assert_eq!(shown.elided_results, 3);
        Ok(())
    }

    #[test]
    fn context_shows_a_manual_compaction_without_any_known_turn() -> TestResult {
        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Idle, at(0)), true);
        feed(&mut state, 0, presence());
        assert!(snapshot(&state).turn_context.is_none());
        feed(&mut state, 1, compacted(None, (90, 10), true));
        let shown = snapshot(&state).turn_context.ok_or("context missing")?;
        assert!(shown.turn_id.is_empty() && shown.round.is_none());
        assert!(!format!("{shown:?}").contains("sentinel private detail"));
        assert_eq!(
            shown.compaction.and_then(|done| done.tokens_after),
            Some(10)
        );
        assert!(snapshot(&state).running_turn_id.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn context_projection_rejects_replaced_and_cancelled_workers() {
        let previous = tokio::spawn(std::future::pending::<()>());
        let current = tokio::spawn(std::future::pending::<()>());
        let current_id = current.id();
        let stop = tokio_util::sync::CancellationToken::new();
        let state = SessionState {
            worker: Some(super::SessionWorker {
                stop: stop.clone(),
                task: current,
                refresh: std::sync::Arc::new(tokio::sync::Notify::new()),
            }),
            ..SessionState::default()
        };
        assert!(!state.owns_worker(previous.id()));
        assert!(state.owns_worker(current_id));
        stop.cancel();
        assert!(!state.owns_worker(current_id));
        previous.abort();
        if let Some(worker) = state.worker {
            worker.task.abort();
        }
    }

    #[test]
    fn attach_sets_root_state_from_session_state() -> TestResult {
        let cases = [
            (HostedState::Idle, MobileAgentState::Done),
            (HostedState::Closed, MobileAgentState::Done),
            (HostedState::Running, MobileAgentState::Running),
            (HostedState::Queued { depth: 1 }, MobileAgentState::Running),
            (HostedState::WaitingForApproval, MobileAgentState::Waiting),
            (HostedState::Failed, MobileAgentState::Failed),
            (HostedState::Interrupted, MobileAgentState::Failed),
        ];
        for (hosted, expected) in cases {
            let mut state = SessionState::default();
            state.attached(&ack(hosted, at(0)), true);
            let root = state
                .mission
                .agents()
                .into_iter()
                .next()
                .ok_or("root agent missing")?;
            assert_eq!(root.state, expected);
        }
        Ok(())
    }

    fn start_of(id: &str) -> SessionFrame {
        turn(TurnEvent::TurnStarted {
            turn_id: TurnId::from_str(id),
            thread_id: ThreadId::from_str("th1"),
        })
    }

    fn session_start(id: &str) -> SessionFrame {
        SessionFrame::Session(SessionEvent::TurnStarted {
            session_id: SessionId::from_str("s1"),
            turn_id: TurnId::from_str(id),
        })
    }

    fn delta(id: &str, text: &str) -> SessionFrame {
        turn(TurnEvent::AssistantDelta {
            turn_id: TurnId::from_str(id),
            text: text.into(),
        })
    }

    fn aborted(id: &str) -> SessionFrame {
        turn(TurnEvent::TurnAborted {
            turn_id: TurnId::from_str(id),
        })
    }

    fn answer(id: &str, item: &str, text: &str) -> SessionFrame {
        use harw_protocol::items::{AssistantMessageItem, ContentPart, TurnItem};

        turn(TurnEvent::ItemAdded {
            turn_id: TurnId::from_str(id),
            item: TurnItem::AssistantMessage(AssistantMessageItem {
                id: harw_types::ItemId::from_str(item),
                content: vec![ContentPart::Text { text: text.into() }],
                phase: None,
            }),
        })
    }

    fn stored_prompt(item: &str, text: &str) -> SessionFrame {
        use harw_protocol::items::{ContentPart, TurnItem, UserMessageItem};

        turn(TurnEvent::ItemAdded {
            turn_id: TurnId::from_str("t1"),
            item: TurnItem::UserMessage(UserMessageItem {
                id: harw_types::ItemId::from_str(item),
                content: vec![ContentPart::Text { text: text.into() }],
                files: Vec::new(),
                file_context: String::new(),
            }),
        })
    }

    fn feed_at(state: &mut SessionState, durable: u64, live: u32, frame: SessionFrame) {
        state.observe(&FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: Cursor {
                durable,
                ..at(live)
            },
            frame,
        });
    }

    fn root(state: &SessionState) -> Option<MobileAgentState> {
        state.mission.root_state()
    }

    /// A ready chat of a device that may send.
    fn ready(hosted: HostedState) -> SessionState {
        let mut state = SessionState::default();
        let mut attachment = ack(hosted, at(0));
        attachment.granted.steer = true;
        state.resume(1);
        state.attached(&attachment, true);
        feed(&mut state, 0, presence());
        state
    }

    fn rows(state: &SessionState) -> Vec<String> {
        snapshot(state)
            .transcript
            .into_iter()
            .map(|row| row.id)
            .collect()
    }

    fn wait(ms: Option<u64>) -> SessionFrame {
        SessionFrame::RateLimit { retry_after_ms: ms }
    }

    fn now_millis() -> i64 {
        jiff::Timestamp::now().as_millisecond()
    }

    /// A ready chat whose running turn t1 waits for the provider.
    fn waiting() -> SessionState {
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        feed(&mut state, 2, wait(Some(20_000)));
        assert!(state.rate_limit_until.is_some());
        state
    }

    #[test]
    fn a_rate_limit_wait_shows_its_end_and_keeps_the_turn_cancellable() {
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        let shown_rows = rows(&state);
        let before = now_millis();
        feed(&mut state, 2, wait(Some(20_000)));
        let shown = snapshot(&state);
        assert!(
            shown
                .rate_limit_until_millis
                .is_some_and(|until| until >= before + 20_000)
        );
        assert_eq!(shown.running_turn_id.as_deref(), Some("t1"));
        assert!(shown.can_interrupt);
        assert_eq!(rows(&state), shown_rows);
        let offline = state.snapshot(&SessionId::from_str("s1"), false);
        assert_eq!(offline.rate_limit_until_millis, None);
    }

    #[test]
    fn a_new_wait_replaces_the_old_one_and_zero_means_due() {
        let mut state = waiting();
        let before = now_millis();
        feed(&mut state, 3, wait(Some(5_000)));
        let after = now_millis();
        assert!(
            snapshot(&state)
                .rate_limit_until_millis
                .is_some_and(|until| (before + 5_000..=after + 5_000).contains(&until))
        );
        feed(&mut state, 4, wait(Some(0)));
        let after = now_millis();
        assert!(
            snapshot(&state)
                .rate_limit_until_millis
                .is_some_and(|until| until <= after)
        );
        feed(&mut state, 5, wait(Some(u64::MAX)));
        assert_eq!(snapshot(&state).rate_limit_until_millis, Some(i64::MAX));
        feed(&mut state, 6, wait(None));
        assert_eq!(snapshot(&state).rate_limit_until_millis, None);
    }

    #[test]
    fn a_rate_limit_wait_ends_with_the_turn_the_answer_or_the_attachment() {
        let ending = [
            start_of("t2"),
            session_start("t2"),
            delta("t1", "Hi"),
            answer("t1", "a1", "Hi"),
            turn(TurnEvent::TurnCompleted {
                turn_id: TurnId::from_str("t1"),
                usage: Default::default(),
            }),
            aborted("t1"),
            turn(TurnEvent::TurnFailed {
                turn_id: TurnId::from_str("t1"),
                reason: "limit".into(),
                retryable: false,
            }),
            SessionFrame::Session(SessionEvent::SessionError {
                session_id: SessionId::from_str("s1"),
                message: "turn failed (limit)".into(),
                retryable: false,
            }),
        ];
        for frame in ending {
            let mut state = waiting();
            feed(&mut state, 3, frame);
            // The field, as a refresh would hide a stale value in the snapshot.
            assert_eq!(state.rate_limit_until, None);
        }
        let mut state = waiting();
        reattach(&mut state, at(3));
        assert_eq!(state.rate_limit_until, None);

        // The end of another turn says nothing about this wait.
        let mut state = waiting();
        feed(&mut state, 3, aborted("t0"));
        assert!(state.rate_limit_until.is_some());
    }

    #[test]
    fn both_forms_of_a_turn_start_act_as_one() -> TestResult {
        for frames in [
            [started(), session_start("t1")],
            [session_start("t1"), started()],
        ] {
            let mut state = ready(HostedState::Idle);
            let [first, second] = frames;
            feed(&mut state, 1, first);
            feed(&mut state, 1, reasoning("Plan"));
            feed(&mut state, 2, second);
            feed(&mut state, 2, delta("t1", "Hi"));
            let shown = snapshot(&state);
            assert_eq!(shown.running_turn_id.as_deref(), Some("t1"));
            assert!(shown.can_interrupt);
            assert_eq!(shown.live_reasoning.as_deref(), Some("Plan"));
            assert_eq!(shown.live_text.as_deref(), Some("Hi"));
            assert_eq!(mission_view(&state)?.0, "Plan");

            // The second start kept the count of the replayed text.
            reattach(&mut state, at(4));
            feed(&mut state, 1, started());
            feed(&mut state, 3, reasoning("Plan B"));
            feed(&mut state, 4, presence());
            assert_eq!(mission_view(&state)?.0, "Plan B");
        }
        Ok(())
    }

    #[test]
    fn a_start_seen_only_as_a_session_event_opens_the_turn() {
        let mut state = ready(HostedState::Idle);
        feed(
            &mut state,
            1,
            turn(TurnEvent::TurnFailed {
                turn_id: TurnId::from_str("t0"),
                reason: "earlier".into(),
                retryable: false,
            }),
        );
        state.attached(&ack(HostedState::Idle, at(1)), true);
        feed(&mut state, 1, presence());
        assert!(snapshot(&state).last_failure.is_some());
        feed(&mut state, 1, session_start("t1"));
        let shown = snapshot(&state);
        assert_eq!(shown.running_turn_id.as_deref(), Some("t1"));
        assert!(shown.last_failure.is_none());
        assert_eq!(root(&state), Some(MobileAgentState::Running));
    }

    #[test]
    fn late_frames_of_an_ended_turn_change_nothing_also_after_the_refresh() {
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        feed(&mut state, 2, delta("t1", "Hello"));
        assert!(matches!(
            state.observe(&FrameEnvelope {
                session_id: SessionId::from_str("s1"),
                cursor: at(3),
                frame: aborted("t1"),
            }),
            super::FrameAction::RefreshTranscript
        ));
        state.attached(&ack(HostedState::Running, at(4)), true);
        feed(&mut state, 4, presence());
        for (live, frame) in [
            (5, started()),
            (6, session_start("t1")),
            (7, delta("t1", " again")),
            (8, reasoning("late")),
            (
                9,
                SessionFrame::Snapshot {
                    turn_id: TurnId::from_str("t1"),
                    assistant_text: "Hello".into(),
                    reasoning_collapsed: false,
                    reasoning_text: None,
                },
            ),
            (10, aborted("t1")),
        ] {
            assert!(matches!(
                state.observe(&FrameEnvelope {
                    session_id: SessionId::from_str("s1"),
                    cursor: at(live),
                    frame,
                }),
                super::FrameAction::Continue
            ));
        }
        let shown = snapshot(&state);
        assert!(shown.online && shown.last_turn_interrupted);
        assert!(shown.running_turn_id.is_none() && shown.live_text.is_none());
        assert_eq!(shown.head, Some(at(10).into()));
        assert_eq!(root(&state), Some(MobileAgentState::Done));
        assert_eq!(state.ended_turn(), Some(&TurnId::from_str("t1")));

        feed(&mut state, 11, start_of("t2"));
        assert_eq!(
            snapshot(&state).running_turn_id.as_deref(),
            Some("t2"),
            "the next turn runs"
        );
        assert_eq!(root(&state), Some(MobileAgentState::Running));
    }

    #[test]
    fn a_running_ack_after_the_end_needs_a_new_turn_to_show_work() {
        for evidence in [
            start_of("t2"),
            session_start("t2"),
            delta("t2", "x"),
            SessionFrame::Snapshot {
                turn_id: TurnId::from_str("t2"),
                assistant_text: String::new(),
                reasoning_collapsed: false,
                reasoning_text: None,
            },
        ] {
            let mut state = ready(HostedState::Running);
            feed(&mut state, 1, started());
            feed(&mut state, 2, aborted("t1"));
            state.attached(&ack(HostedState::Running, at(2)), true);
            feed(&mut state, 2, presence());
            assert_eq!(root(&state), Some(MobileAgentState::Done));
            feed(&mut state, 3, evidence);
            assert_eq!(root(&state), Some(MobileAgentState::Running));
        }
        // A refresh for another reason believes the host.
        let mut state = ready(HostedState::Idle);
        state.request_refresh();
        state.attached(&ack(HostedState::Running, at(0)), true);
        assert_eq!(root(&state), Some(MobileAgentState::Running));
        // Waiting input is work, also right after an end.
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        feed(&mut state, 2, aborted("t1"));
        state.attached(&ack(HostedState::Queued { depth: 1 }, at(2)), true);
        assert_eq!(root(&state), Some(MobileAgentState::Running));
    }

    #[test]
    fn stored_tool_calls_do_not_show_an_idle_session_as_working() {
        use harw_protocol::items::{ToolCallItem, TurnItem};

        let mut state = SessionState::default();
        state.attached(&ack(HostedState::Idle, at(0)), true);
        feed(
            &mut state,
            0,
            turn(TurnEvent::ItemAdded {
                turn_id: TurnId::from_str("older"),
                item: TurnItem::ToolCall(ToolCallItem {
                    id: harw_types::ItemId::from_str("c1"),
                    call_id: ToolCallId::from_str("c1"),
                    tool_name: "shell".into(),
                    arguments: serde_json::Value::Null,
                }),
            }),
        );
        feed(&mut state, 0, presence());
        assert_eq!(root(&state), Some(MobileAgentState::Done));
        assert_eq!(rows(&state), ["c1"]);
    }

    #[test]
    fn a_lost_reader_shows_no_running_turn() {
        let losses: [fn(&mut SessionState); 3] = [
            |state| state.offline("offline"),
            |state| state.worker_ended("ended"),
            |state| state.reconnecting(),
        ];
        for lose in losses {
            let mut state = ready(HostedState::Running);
            feed(&mut state, 1, started());
            feed(&mut state, 2, reasoning("Plan"));
            feed(&mut state, 3, delta("t1", "Hello"));
            lose(&mut state);
            let shown = snapshot(&state);
            assert!(shown.running_turn_id.is_none() && !shown.can_interrupt);
            assert!(shown.live_text.is_none() && shown.live_reasoning.is_none());
            assert_eq!(state.head, Some(at(3)));

            // The ring replay finds the turn again.
            reattach(&mut state, at(4));
            feed(&mut state, 1, started());
            feed(&mut state, 3, delta("t1", "Hello"));
            feed(&mut state, 4, presence());
            let shown = snapshot(&state);
            assert_eq!(shown.running_turn_id.as_deref(), Some("t1"));
            assert_eq!(shown.live_text.as_deref(), Some("Hello"));
        }
    }

    #[test]
    fn a_failure_error_ends_the_display_and_the_terminal_event_refreshes() {
        let error = |message: &str| {
            SessionFrame::Session(SessionEvent::SessionError {
                session_id: SessionId::from_str("s1"),
                message: message.into(),
                retryable: true,
            })
        };
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        feed(&mut state, 2, delta("t1", "Hello"));
        feed(&mut state, 3, error("a setting failed"));
        assert!(snapshot(&state).running_turn_id.is_some());

        feed(&mut state, 3, error("turn failed (provider): no answer"));
        let shown = snapshot(&state);
        assert!(shown.running_turn_id.is_none() && shown.live_text.is_none());
        assert!(shown.online && shown.can_submit);
        assert!(
            shown
                .last_failure
                .is_some_and(|text| text.starts_with("turn failed ("))
        );
        assert_eq!(root(&state), Some(MobileAgentState::Failed));
        assert!(state.ended_turn().is_none());

        assert!(matches!(
            state.observe(&FrameEnvelope {
                session_id: SessionId::from_str("s1"),
                cursor: at(4),
                frame: turn(TurnEvent::TurnFailed {
                    turn_id: TurnId::from_str("t1"),
                    reason: "no answer".into(),
                    retryable: false,
                }),
            }),
            super::FrameAction::RefreshTranscript
        ));
        assert_eq!(state.ended_turn(), Some(&TurnId::from_str("t1")));
    }

    #[test]
    fn an_incomplete_approval_replay_does_not_block_stop() {
        let mut state = SessionState::default();
        let mut attachment = ack(HostedState::Running, at(0));
        attachment.granted.steer = true;
        attachment.granted.approve = true;
        state.attached(&attachment, true);
        feed(&mut state, 0, started());
        feed(&mut state, 0, incomplete_notice());
        feed(&mut state, 0, presence());
        let shown = snapshot(&state);
        assert!(shown.can_interrupt && !shown.can_approve);
    }

    #[test]
    fn a_prompt_shows_once_after_a_reattach_during_its_reply() {
        let mut state = ready(HostedState::Idle);
        let session = SessionId::from_str("s1");
        for client in ["one", "two"] {
            state.echo_prompt(&session, at(0), client, "again".into(), Vec::new());
        }
        feed(&mut state, 1, started());
        feed(&mut state, 2, delta("t1", "Hello"));
        assert_eq!(rows(&state), ["mobile-one", "mobile-two"]);

        state.recover_stream();
        let head = Cursor {
            durable: DURABLE + 2,
            ..at(3)
        };
        state.attached(&ack(HostedState::Running, head), false);
        feed_at(&mut state, DURABLE + 1, 0, stored_prompt("u1", "again"));
        assert_eq!(rows(&state), ["u1", "mobile-two"]);
        feed_at(&mut state, DURABLE + 2, 0, stored_prompt("u2", "again"));
        feed_at(&mut state, DURABLE + 2, 1, started());
        feed_at(&mut state, DURABLE + 2, 2, delta("t1", "Hello"));
        feed_at(&mut state, DURABLE + 2, 3, presence());
        assert_eq!(rows(&state), ["u1", "u2"]);
        assert_eq!(snapshot(&state).live_text.as_deref(), Some("Hello"));
    }

    #[test]
    fn a_replay_keeps_only_the_text_of_the_open_round() {
        let mut state = ready(HostedState::Running);
        let round = |state: &mut SessionState| {
            feed(state, 1, started());
            feed(state, 2, delta("t1", "First"));
            feed(state, 3, answer("t1", "a1", "First"));
            feed(state, 4, delta("t1", "Second"));
        };
        round(&mut state);
        assert_eq!(snapshot(&state).live_text.as_deref(), Some("Second"));

        reattach(&mut state, at(5));
        round(&mut state);
        feed(&mut state, 5, presence());
        let shown = snapshot(&state);
        assert_eq!(shown.live_text.as_deref(), Some("Second"));
        assert_eq!(rows(&state), ["a1"]);
        assert_eq!(shown.running_turn_id.as_deref(), Some("t1"));
    }

    #[test]
    fn a_replay_that_contains_the_end_leaves_no_running_turn() {
        // The end is new to the phone.
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        feed(&mut state, 2, delta("t1", "Hello"));
        reattach(&mut state, at(4));
        feed(&mut state, 1, started());
        feed(&mut state, 2, delta("t1", "Hello"));
        feed(&mut state, 3, aborted("t1"));
        feed(&mut state, 4, presence());
        let shown = snapshot(&state);
        assert!(shown.online && shown.running_turn_id.is_none());
        assert!(shown.live_text.is_none() && shown.last_turn_interrupted);
        assert_eq!(root(&state), Some(MobileAgentState::Done));

        // The cursor is already behind the end, but nothing named it yet.
        let mut state = ready(HostedState::Running);
        feed(&mut state, 9, job("w1"));
        reattach(&mut state, at(9));
        feed(&mut state, 1, started());
        feed(&mut state, 2, delta("t1", "Hello"));
        feed(&mut state, 3, aborted("t1"));
        feed(&mut state, 9, presence());
        let shown = snapshot(&state);
        assert!(shown.running_turn_id.is_none() && shown.live_text.is_none());
        assert_eq!(state.ended_turn(), Some(&TurnId::from_str("t1")));
        assert_eq!(root(&state), Some(MobileAgentState::Done));
    }

    #[test]
    fn a_finished_answer_from_the_host_ends_only_the_named_turn() {
        let mut state = ready(HostedState::Running);
        feed(&mut state, 1, started());
        state.finish_turn(&TurnId::from_str("other"));
        assert!(snapshot(&state).running_turn_id.is_some());
        state.finish_turn(&TurnId::from_str("t1"));
        let shown = snapshot(&state);
        assert!(shown.running_turn_id.is_none() && !shown.online);
        assert_eq!(root(&state), Some(MobileAgentState::Done));
        state.attached(&ack(HostedState::Running, at(2)), true);
        assert_eq!(root(&state), Some(MobileAgentState::Done));
    }

    #[test]
    fn the_ended_turn_is_forgotten_with_its_history() {
        let ended = || {
            let mut state = ready(HostedState::Running);
            feed(&mut state, 1, started());
            feed(&mut state, 2, aborted("t1"));
            assert!(state.ended_turn().is_some());
            state
        };
        let mut state = ended();
        state.resume(2);
        assert!(state.ended_turn().is_none());

        let mut state = ended();
        feed(
            &mut state,
            3,
            SessionFrame::Resync {
                reason: "history changed".into(),
                head: at(3),
            },
        );
        assert!(state.ended_turn().is_none());

        let mut state = ended();
        let mut other = ack(HostedState::Idle, at(0));
        other.session.session_id = SessionId::from_str("s2");
        state.attached(&other, true);
        assert!(state.ended_turn().is_none());
    }
}
