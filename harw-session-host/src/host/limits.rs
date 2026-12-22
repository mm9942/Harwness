//! Manual compaction and the user's limits of one hosted session.
//!
//! Both need the session's core while no turn runs. [`begin`] occupies the
//! idle session (lease, runner, cancel channel) and [`maintain`] is the only
//! way on from there: whatever happens to the work, it ends in [`finish`],
//! which gives the session back and starts what was queued meanwhile. The
//! record never says `Running` for this, so a host restart finds it idle.

use std::sync::Arc;
use std::time::Duration;

use harw_protocol::events::SessionEvent;
use harw_protocol::session_wire::{CommandEffect, CommandRunResult, refusal_codes};
use harw_protocol::{HostedState, SessionFrame, TurnEvent};
use harw_types::SessionId;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    HostConnection, HostInner, Need, Slot, SlotSink, SlotState, folder_lost, pump, refused_run,
};
use crate::driver::{
    CancelSignal, CompactionEnd, DriverEvent, EventSink, MAX_COMPACT_PERCENT, MAX_NOTICE_CHARS,
    MIN_COMPACT_PERCENT, SessionLimits, SessionLimitsPatch, SessionLimitsView, Setting,
    sanitize_notice,
};
use crate::error::HostError;

/// Longest a compaction or a core start may take.
const MAINTENANCE_LIMIT: Duration = Duration::from_secs(600);
/// How long cancelled work may take to stop before it is aborted.
const MAINTENANCE_GRACE: Duration = Duration::from_secs(30);

const TEXT_STARTED: &str = "Verdichtung gestartet";
const TEXT_DRAINING: &str = "Der Server wird gerade beendet";
const TEXT_EPHEMERAL: &str = "Diese Sitzung gehört nicht diesem Server";
const TEXT_CLOSED: &str = "Die Sitzung ist geschlossen";
const TEXT_INTERRUPTED: &str = "Die Sitzung wurde unterbrochen; bitte zuerst fortsetzen";
const TEXT_WAITING: &str = "Die Sitzung wartet auf eine Freigabe";
const TEXT_COMPACTING: &str = "Der Verlauf wird bereits verdichtet";
const TEXT_RUNNING: &str = "Es läuft gerade eine Antwort; bitte danach erneut versuchen";
const TEXT_QUEUED: &str = "Es warten noch Nachrichten; bitte danach erneut versuchen";
const TEXT_FOLDER_LOST: &str = "Der Ordner der Sitzung fehlt";
const TEXT_BUSY: &str = "gerade beschäftigt, bitte erneut versuchen";
const TEXT_UNSUPPORTED: &str = "Dieser Server unterstützt das nicht";
const TEXT_NOT_SAVED: &str = "Die Grenzen konnten nicht gespeichert werden";
const TEXT_DAMAGED: &str = "Gespeicherte Grenzen sind beschädigt; es gelten die Obergrenzen des \
     Hosts. /budget reset setzt sie zurück.";

/// Why a command has no result: a refusal for the client, or a host error.
enum Stop {
    Refused(&'static str, String),
    Host(HostError),
}

impl From<HostError> for Stop {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

/// The session's state does not allow it.
fn unavailable(text: impl Into<String>) -> Stop {
    Stop::Refused(refusal_codes::NOT_AVAILABLE, text.into())
}

/// The value or the operation is no good.
fn failed(text: impl Into<String>) -> Stop {
    Stop::Refused(refusal_codes::OP_FAILED, text.into())
}

fn answer(result: Result<CommandRunResult, Stop>) -> Result<CommandRunResult, HostError> {
    match result {
        Ok(result) => Ok(result),
        Err(Stop::Refused(code, text)) => Ok(refused_run(code, &text)),
        Err(Stop::Host(error)) => Err(error),
    }
}

fn accepted(effect: CommandEffect, text: String, data: Option<Value>) -> CommandRunResult {
    CommandRunResult {
        ok: true,
        text,
        data,
        effect,
        reason_code: None,
        stepup: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Compact,
    /// Load the core, so that the driver knows the host's ceilings.
    Load,
}

/// How a maintenance job ended.
enum End {
    Done(CompactionEnd),
    Failed(HostError),
    TimeLimit,
    /// The work panicked.
    Broken,
}

/// Occupy the idle session. After `Ok` only [`maintain`] may end it.
fn begin(
    host: &HostInner,
    id: &SessionId,
    state: &mut SlotState,
) -> Result<watch::Receiver<bool>, Stop> {
    let leased_now = state.lease.is_none();
    match host.ensure_lease(id, state) {
        Ok(()) => {}
        Err(HostError::Busy(reason)) => return Err(unavailable(reason)),
        Err(error) => return Err(error.into()),
    }
    if !state.arbiter.begin_maintenance() {
        if leased_now {
            host.release_lease(id, state, false);
        }
        return Err(unavailable(TEXT_BUSY));
    }
    let (cancel_tx, cancel_rx) = watch::channel(false);
    state.cancel = Some(cancel_tx);
    Ok(cancel_rx)
}

/// Run `job` on a session that [`begin`] occupied and give the session back.
/// The work is a task of its own, so that neither a panic nor a driver that
/// ignores its cancel signal keeps the session busy.
async fn maintain(host: Arc<HostInner>, slot: Arc<Slot>, job: Job, cancel: CancelSignal) -> End {
    let mut stop = cancel.clone();
    let stopped = async move {
        let gone = stop.wait_for(|on| *on).await.is_err();
        if gone {
            std::future::pending::<()>().await;
        }
    };
    let mut task = tokio::spawn(work(Arc::clone(&host), Arc::clone(&slot), job, cancel));
    let mut timed_out = false;
    let early = tokio::select! {
        biased;
        done = &mut task => Some(done),
        () = stopped => None,
        () = tokio::time::sleep(MAINTENANCE_LIMIT) => {
            timed_out = true;
            None
        }
    };
    let done = match early {
        Some(done) => done,
        None => {
            if timed_out
                && let Ok(state) = slot.lock()
                && let Some(cancel) = &state.cancel
            {
                let _ = cancel.send(true);
            }
            match tokio::time::timeout(MAINTENANCE_GRACE, &mut task).await {
                Ok(done) => done,
                Err(_) => {
                    task.abort();
                    task.await
                }
            }
        }
    };
    // Work that did not return may have left its core half changed.
    let forget = done.is_err();
    let end = match done {
        Ok(Ok(CompactionEnd::Cancelled)) if timed_out => End::TimeLimit,
        Ok(Ok(end)) => End::Done(end),
        Ok(Err(error)) => End::Failed(error),
        Err(error) if error.is_panic() => End::Broken,
        Err(_) if timed_out => End::TimeLimit,
        Err(_) => End::Done(CompactionEnd::Cancelled),
    };
    finish(&host, &slot, job, &end, forget);
    end
}

async fn work(
    host: Arc<HostInner>,
    slot: Arc<Slot>,
    job: Job,
    cancel: CancelSignal,
) -> Result<CompactionEnd, HostError> {
    host.prepare_execution(&slot).await?;
    let settings = std::mem::take(&mut slot.lock()?.pending_settings);
    for setting in settings {
        if let Err(error) = host.driver.apply_setting(&slot.id, setting).await {
            tracing::warn!(%error, "session host: setting failed");
        }
    }
    let pushed = push_stored_limits(&host, &slot).await;
    let stopped = *cancel.borrow();
    if stopped {
        return Ok(CompactionEnd::Cancelled);
    }
    match job {
        Job::Compact => {
            let sink = Arc::new(CompactionSink(SlotSink {
                host: Arc::downgrade(&host),
                slot: Arc::clone(&slot),
                rewrite_receipt: None,
            }));
            host.driver.compact_session(&slot.id, cancel, sink).await
        }
        Job::Load => {
            if !pushed {
                // Any setting makes the driver load its core.
                host.driver
                    .apply_setting(&slot.id, Setting::Limits(SessionLimits::default()))
                    .await?;
            }
            Ok(CompactionEnd::Nothing)
        }
    }
}

/// The single end of maintenance: the runner and the lease are free again, or
/// belong to the input that was queued meanwhile.
fn finish(host: &Arc<HostInner>, slot: &Arc<Slot>, job: Job, end: &End, forget: bool) {
    let id = &slot.id;
    let run = {
        let Ok(mut state) = slot.lock() else { return };
        let mut known = !forget;
        if forget {
            match host.forget_driver_state(id) {
                Ok(()) => state.core_outdated = false,
                Err(error) => {
                    tracing::warn!(%error, session = %id.as_str(), "session host: core not dropped");
                }
            }
        }
        match host.transcripts.head(id) {
            Ok(head) => state.durable_head = head,
            Err(error) => {
                known = false;
                tracing::warn!(%error, session = %id.as_str(), "session host: head read failed");
            }
        }
        state.driver_head = known.then_some(state.durable_head);
        state.cancel = None;
        state.arbiter.end_maintenance();
        let closed = state.record.state.is_terminal();
        let depth = state.arbiter.depth();
        if !closed {
            if job == Job::Compact
                && let Some(message) = notice(end)
            {
                publish_notice(id, &mut state, message);
            }
            // A core can be loaded for an interrupted session; only
            // `session.resume` ends that state.
            if state.record.state != HostedState::Interrupted {
                state.set_state(if depth > 0 {
                    HostedState::Queued { depth }
                } else {
                    HostedState::Idle
                });
            }
            host.save(&mut state);
            // Same rule as after a turn: everyone needs the new head.
            if state.lease.is_some() || host.share().is_none() {
                state.publish_heartbeat(id);
            }
        }
        let run = !closed && depth > 0;
        if !run {
            let applied = matches!(end, End::Done(CompactionEnd::Applied { .. }));
            host.release_lease(id, &mut state, applied);
        }
        run
    };
    if run {
        pump(Arc::clone(host), Arc::clone(slot));
    }
}

/// What a client is told about a compaction that changed nothing. A finished
/// one was announced by its `CompactionApplied` event.
fn notice(end: &End) -> Option<String> {
    Some(match end {
        End::Done(CompactionEnd::Applied { .. }) => return None,
        End::Done(CompactionEnd::Nothing) => "Nichts zu verdichten".to_owned(),
        End::Done(CompactionEnd::Cancelled) => "Verdichtung abgebrochen".to_owned(),
        End::TimeLimit => "Verdichtung abgebrochen: Zeitlimit erreicht".to_owned(),
        End::Broken => "Verdichtung fehlgeschlagen: interner Fehler".to_owned(),
        End::Failed(HostError::NotImplemented(_)) => {
            "Dieser Server kann den Verlauf nicht verdichten".to_owned()
        }
        End::Failed(error) => format!(
            "Verdichtung fehlgeschlagen: {}",
            sanitize_notice(&error.to_string(), MAX_NOTICE_CHARS)
        ),
    })
}

fn publish_notice(id: &SessionId, state: &mut SlotState, message: String) {
    state.publish_side(
        id,
        SessionFrame::Session(SessionEvent::SessionError {
            session_id: id.clone(),
            message,
            retryable: true,
        }),
    );
}

/// Sink of a compaction. It belongs to no turn, so nothing may open one.
struct CompactionSink(SlotSink);

impl EventSink for CompactionSink {
    fn emit(&self, event: DriverEvent) {
        match event {
            DriverEvent::Turn(mut event @ TurnEvent::CompactionApplied { .. }) => {
                if let TurnEvent::CompactionApplied { turn_id, .. } = &mut event {
                    *turn_id = None;
                }
                let Ok(mut state) = self.0.slot.lock() else {
                    return;
                };
                let id = &self.0.slot.id;
                if let Some(host) = self.0.host.upgrade()
                    && let Ok(head) = host.transcripts.head(id)
                {
                    state.durable_head = head;
                }
                state.publish_side(id, SessionFrame::Turn(event));
            }
            // Child agents of an earlier turn may still report through here.
            DriverEvent::DurableAdvanced
            | DriverEvent::RateLimit { .. }
            | DriverEvent::Child { .. }
            | DriverEvent::Job { .. }
            | DriverEvent::ChildApprovalRequested(_)
            | DriverEvent::ChildApprovalClosed { .. }
            | DriverEvent::BackgroundResultsReady => self.0.emit(event),
            _ => {}
        }
    }
}

/// Hand the stored limits to the driver before it works for the session.
/// After a reset these are the defaults, until limits are stored again.
/// `false`: nothing to hand over, or the driver did not take it.
pub(super) async fn push_stored_limits(host: &HostInner, slot: &Slot) -> bool {
    let limits = match host.records.load_limits(&slot.id) {
        Ok(None) => {
            if !slot.lock().is_ok_and(|state| state.limits_reset) {
                return false;
            }
            SessionLimits::default()
        }
        Ok(Some(limits)) => limits,
        Err(error) => {
            tracing::warn!(%error, session = %slot.id.as_str(), "session host: stored limits unusable");
            if let Ok(mut state) = slot.lock() {
                publish_notice(&slot.id, &mut state, TEXT_DAMAGED.to_owned());
            }
            SessionLimits::default()
        }
    };
    match host
        .driver
        .apply_setting(&slot.id, Setting::Limits(limits))
        .await
    {
        Ok(()) => true,
        Err(HostError::NotImplemented(_)) => {
            tracing::debug!(session = %slot.id.as_str(), "session host: driver has no limits");
            false
        }
        Err(error) => {
            tracing::warn!(%error, session = %slot.id.as_str(), "session host: limits not applied");
            false
        }
    }
}

impl HostConnection {
    /// Start a compaction (needs `steer`). The answer does not wait for it: the
    /// end arrives as `CompactionApplied` or as a notice. A repeated request
    /// with the same id starts nothing.
    pub(super) fn compact_action(
        &self,
        id: &SessionId,
        client_msg_id: &str,
    ) -> Result<CommandRunResult, HostError> {
        answer(self.start_compaction(id, client_msg_id))
    }

    fn start_compaction(
        &self,
        id: &SessionId,
        client_msg_id: &str,
    ) -> Result<CommandRunResult, Stop> {
        let slot = self.admitted_slot(id, Need::Steer)?;
        let started = || accepted(CommandEffect::Staged, TEXT_STARTED.to_owned(), None);
        let request = (
            self.identity.principal.id().to_owned(),
            client_msg_id.to_owned(),
        );
        let cancel = {
            let mut state = slot.lock()?;
            if state.last_compact.as_ref() == Some(&request) {
                return Ok(started());
            }
            self.check_open(&state)?;
            if state.record.state == HostedState::Interrupted {
                return Err(unavailable(TEXT_INTERRUPTED));
            }
            if state.parked || state.record.state == HostedState::WaitingForApproval {
                return Err(unavailable(TEXT_WAITING));
            }
            if state.arbiter.is_maintaining() {
                return Err(unavailable(TEXT_COMPACTING));
            }
            if state.arbiter.is_running() {
                return Err(unavailable(TEXT_RUNNING));
            }
            if state.arbiter.depth() > 0 {
                return Err(unavailable(TEXT_QUEUED));
            }
            if self
                .host
                .share()
                .is_some_and(|share| folder_lost(share, id))
            {
                return Err(unavailable(TEXT_FOLDER_LOST));
            }
            let cancel = begin(&self.host, id, &mut state)?;
            state.last_compact = Some(request);
            cancel
        };
        tokio::spawn(maintain(Arc::clone(&self.host), slot, Job::Compact, cancel));
        Ok(started())
    }

    /// Refuse what the host may not change any more. Read under the slot lock:
    /// a drain that starts later finds the cancel channel.
    fn check_open(&self, state: &SlotState) -> Result<(), Stop> {
        if self.host.is_draining() {
            return Err(unavailable(TEXT_DRAINING));
        }
        if state.ephemeral {
            return Err(unavailable(TEXT_EPHEMERAL));
        }
        if state.record.state.is_terminal() {
            return Err(unavailable(TEXT_CLOSED));
        }
        Ok(())
    }

    /// Change the user's limits (needs `control`); they hold from the next
    /// turn on.
    pub(super) async fn budget_set(
        &self,
        id: &SessionId,
        patch: &SessionLimitsPatch,
    ) -> Result<CommandRunResult, HostError> {
        answer(self.change_limits(id, patch).await)
    }

    async fn change_limits(
        &self,
        id: &SessionId,
        patch: &SessionLimitsPatch,
    ) -> Result<CommandRunResult, Stop> {
        let slot = self.admitted_slot(id, Need::Control)?;
        self.check_open(&*slot.lock()?)?;
        let view = self.known_limits(id, &slot).await?;
        let wanted = patch.apply(SessionLimits::default());
        if let Some(text) = above_ceiling(&wanted, &view) {
            return Err(failed(text));
        }
        let limits = {
            let mut state = slot.lock()?;
            self.check_open(&state)?;
            let stored = self.host.records.load_limits(id).map_err(|error| {
                tracing::warn!(%error, session = %id.as_str(), "session host: stored limits unusable");
                failed(TEXT_DAMAGED)
            })?;
            let limits = patch.apply(stored.unwrap_or_default());
            limits.check().map_err(failed)?;
            self.host.records.save_limits(id, &limits).map_err(|error| {
                tracing::warn!(%error, session = %id.as_str(), "session host: limits not saved");
                failed(TEXT_NOT_SAVED)
            })?;
            // Queued under the same lock, so the last saved limits also are
            // the last ones the driver gets.
            state.pending_settings.push(Setting::Limits(limits));
            limits
        };
        self.apply_limits_now(id).await;
        self.limits_answer(&slot, Some(limits), CommandEffect::Staged)
    }

    /// Remove the user's limits, also damaged ones (needs `control`).
    pub(super) async fn budget_reset(&self, id: &SessionId) -> Result<CommandRunResult, HostError> {
        answer(self.remove_limits(id).await)
    }

    async fn remove_limits(&self, id: &SessionId) -> Result<CommandRunResult, Stop> {
        let slot = self.admitted_slot(id, Need::Control)?;
        {
            let mut state = slot.lock()?;
            self.check_open(&state)?;
            self.host.records.remove_limits(id).map_err(|error| {
                tracing::warn!(%error, session = %id.as_str(), "session host: limits not removed");
                failed(TEXT_NOT_SAVED)
            })?;
            // The queued setting can get lost behind one that fails.
            state.limits_reset = true;
            state
                .pending_settings
                .push(Setting::Limits(SessionLimits::default()));
        }
        // A session that is not loaded gets it with its next turn; applying it
        // now would load the core only for this.
        if matches!(self.host.driver.session_limits(id), Ok(Some(_))) {
            self.apply_limits_now(id).await;
        }
        self.limits_answer(&slot, Some(SessionLimits::default()), CommandEffect::Staged)
    }

    /// Every turn gets the stored limits, or the defaults after a reset, again.
    /// So a driver that does not take them yet is no failure of the command.
    async fn apply_limits_now(&self, id: &SessionId) {
        if let Err(error) = self.apply_settings_now(id).await {
            tracing::warn!(%error, session = %id.as_str(), "session host: limits not applied yet");
        }
    }

    /// Limits, ceilings and usage as they are known now (needs `observe`).
    /// Never loads a core and never waits for a turn.
    pub(super) fn budget_show(&self, id: &SessionId) -> Result<CommandRunResult, HostError> {
        answer(self.show_limits(id))
    }

    fn show_limits(&self, id: &SessionId) -> Result<CommandRunResult, Stop> {
        let slot = self.admitted_slot(id, Need::Observe)?;
        let stored = match self.host.records.load_limits(id) {
            Ok(limits) => Some(limits.unwrap_or_default()),
            Err(error) => {
                tracing::warn!(%error, session = %id.as_str(), "session host: stored limits unusable");
                None
            }
        };
        self.limits_answer(&slot, stored, CommandEffect::Applied)
    }

    /// The driver's view, with the core loaded for it when nobody did yet.
    async fn known_limits(
        &self,
        id: &SessionId,
        slot: &Arc<Slot>,
    ) -> Result<SessionLimitsView, Stop> {
        let read = || match self.host.driver.session_limits(id) {
            Ok(view) => Ok(view),
            Err(HostError::NotImplemented(_)) => Err(unavailable(TEXT_UNSUPPORTED)),
            Err(error) => Err(Stop::Host(error)),
        };
        if let Some(view) = read()? {
            return Ok(view);
        }
        let cancel = {
            let mut state = slot.lock()?;
            self.check_open(&state)?;
            if state.parked || state.arbiter.is_running() || state.arbiter.depth() > 0 {
                return Err(unavailable(TEXT_BUSY));
            }
            begin(&self.host, id, &mut state)?
        };
        // A task: the session comes free even if this client goes away.
        let end = tokio::spawn(maintain(
            Arc::clone(&self.host),
            Arc::clone(slot),
            Job::Load,
            cancel,
        ))
        .await;
        match end {
            Ok(End::Failed(HostError::NotImplemented(_))) => {
                return Err(unavailable(TEXT_UNSUPPORTED));
            }
            Ok(End::Failed(error)) => {
                return Err(failed(format!(
                    "Die Sitzung konnte nicht geladen werden: {}",
                    sanitize_notice(&error.to_string(), MAX_NOTICE_CHARS)
                )));
            }
            _ => {}
        }
        read()?.ok_or_else(|| unavailable(TEXT_BUSY))
    }

    /// `limits`: the stored ones, `None` when the file is damaged.
    fn limits_answer(
        &self,
        slot: &Slot,
        limits: Option<SessionLimits>,
        effect: CommandEffect,
    ) -> Result<CommandRunResult, Stop> {
        let view = self.host.driver.session_limits(&slot.id).unwrap_or_else(|error| {
            tracing::debug!(%error, session = %slot.id.as_str(), "session host: no limits view");
            None
        });
        let data = limits_data(&*slot.lock()?, limits.as_ref(), view.as_ref());
        let mut text = limits_text(limits.as_ref(), view.as_ref());
        if effect == CommandEffect::Staged {
            text.insert_str(0, "Gilt ab der nächsten Nachricht.\n");
        }
        Ok(accepted(effect, text, Some(data)))
    }
}

/// Text about the first wanted limit the host does not allow.
fn above_ceiling(wanted: &SessionLimits, view: &SessionLimitsView) -> Option<String> {
    [
        (
            "rounds",
            wanted.turn_rounds.map(u64::from),
            view.ceiling_rounds.map(u64::from),
        ),
        ("tokens", wanted.turn_tokens, view.ceiling_tokens),
        (
            "minutes",
            wanted.turn_minutes.map(u64::from),
            view.ceiling_minutes.map(u64::from),
        ),
    ]
    .into_iter()
    .find_map(|(key, wanted, ceiling)| {
        let ceiling = ceiling?;
        (wanted? > ceiling).then(|| format!("{key}: auf diesem Server höchstens {ceiling}"))
    })
}

/// Machine-readable answer of `/budget`; `null` = unknown, never 0.
fn limits_data(
    state: &SlotState,
    limits: Option<&SessionLimits>,
    view: Option<&SessionLimitsView>,
) -> Value {
    let compacting = state.arbiter.is_maintaining();
    json!({
        "v": 1,
        "window_tokens": view.and_then(|view| view.window_tokens),
        "threshold_tokens": view.and_then(|view| view.threshold_tokens),
        "default_threshold_tokens": view.and_then(|view| view.default_threshold_tokens),
        "reserve_tokens": view.and_then(|view| view.reserve_tokens),
        "compact_percent_min": MIN_COMPACT_PERCENT,
        "compact_percent_max": MAX_COMPACT_PERCENT,
        "limits": {
            "turn_rounds": limits.and_then(|limits| limits.turn_rounds),
            "turn_tokens": limits.and_then(|limits| limits.turn_tokens),
            "turn_minutes": limits.and_then(|limits| limits.turn_minutes),
            "agents_tokens": limits.and_then(|limits| limits.agents_tokens),
            "compact_percent": limits.and_then(|limits| limits.compact_percent),
        },
        "ceilings": {
            "turn_rounds": view.and_then(|view| view.ceiling_rounds),
            "turn_tokens": view.and_then(|view| view.ceiling_tokens),
            "turn_minutes": view.and_then(|view| view.ceiling_minutes),
        },
        "used": {
            "turn_rounds": view.and_then(|view| view.used_rounds),
            "turn_tokens": view.and_then(|view| view.used_tokens),
            "turn_seconds": view.and_then(|view| view.used_seconds),
            "agents_tokens": view.and_then(|view| view.used_agents_tokens),
        },
        "last_compaction": view.and_then(|view| view.last_compaction).map(|last| json!({
            "tokens_before": last.tokens_before,
            "tokens_after": last.tokens_after,
            "summarized": last.summarized,
        })),
        "compacting": compacting,
        "running": state.parked || (state.arbiter.is_running() && !compacting),
        "delegation": view.and_then(|view| view.delegation),
    })
}

/// The same answer for people.
fn limits_text(limits: Option<&SessionLimits>, view: Option<&SessionLimitsView>) -> String {
    let own = limits.copied().unwrap_or_default();
    let known =
        |value: Option<u64>| value.map_or_else(|| "unbekannt".to_owned(), |n| n.to_string());
    // No view: nothing is known. A view without a ceiling: the host sets none.
    let ceiling = |value: Option<u64>| match (view, value) {
        (None, _) => "unbekannt".to_owned(),
        (Some(_), None) => "keine".to_owned(),
        (Some(_), Some(value)) => value.to_string(),
    };
    let left = |limit: Option<u64>, used: Option<u64>| match (limit, used) {
        (Some(limit), Some(used)) => format!(", übrig {}", limit.saturating_sub(used)),
        _ => String::new(),
    };
    let chosen = |value: Option<u64>| value.map_or_else(|| "Vorgabe".to_owned(), |n| n.to_string());
    let lower = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let empty = SessionLimitsView::default();
    let seen = view.unwrap_or(&empty);

    let rounds = own.turn_rounds.map(u64::from);
    let max_rounds = seen.ceiling_rounds.map(u64::from);
    let used_rounds = seen.used_rounds.map(u64::from);
    let minutes = own.turn_minutes.map(u64::from);
    let max_minutes = seen.ceiling_minutes.map(u64::from);
    let seconds = |minutes: Option<u64>| minutes.map(|minutes| minutes.saturating_mul(60));

    let mut lines = Vec::new();
    if limits.is_none() {
        lines.push(TEXT_DAMAGED.to_owned());
    }
    lines.push(format!(
        "Kontextfenster: {} Tokens, Reserve für die Antwort {}",
        known(seen.window_tokens),
        known(seen.reserve_tokens),
    ));
    lines.push(format!(
        "Verdichtung (compact): ab {} Tokens, Vorgabe {}{}",
        known(seen.threshold_tokens),
        known(seen.default_threshold_tokens),
        own.compact_percent
            .map(|percent| format!(", eingestellt {percent} %"))
            .unwrap_or_default(),
    ));
    lines.push(format!(
        "Runden je Nachricht (rounds): Grenze {}, Obergrenze des Hosts {}, verbraucht {}{}",
        chosen(rounds),
        ceiling(max_rounds),
        known(used_rounds),
        left(lower(rounds, max_rounds), used_rounds),
    ));
    lines.push(format!(
        "Tokens je Nachricht (tokens): Grenze {}, verbraucht {}{} (neue Eingabe plus Ausgabe); \
         Obergrenze des Hosts {} (nur Ausgabe)",
        chosen(own.turn_tokens),
        known(seen.used_tokens),
        left(own.turn_tokens, seen.used_tokens),
        ceiling(seen.ceiling_tokens),
    ));
    lines.push(format!(
        "Minuten je Nachricht (minutes): Grenze {}, Obergrenze des Hosts {}, verbraucht {} \
         Sekunden{}",
        chosen(minutes),
        ceiling(max_minutes),
        known(seen.used_seconds),
        left(seconds(lower(minutes, max_minutes)), seen.used_seconds),
    ));
    lines.push(if seen.delegation == Some(false) {
        "Unteragenten (agents): in dieser Sitzung nicht verfügbar".to_owned()
    } else {
        format!(
            "Tokens aller Unteragenten (agents): Grenze {}, verbraucht {}{}",
            chosen(own.agents_tokens),
            known(seen.used_agents_tokens),
            left(own.agents_tokens, seen.used_agents_tokens),
        )
    });
    if let Some(last) = seen.last_compaction {
        lines.push(format!(
            "Letzte Verdichtung: von {} auf {} Tokens{}",
            last.tokens_before,
            last.tokens_after,
            if last.summarized {
                ", mit Zusammenfassung"
            } else {
                ""
            },
        ));
    }
    lines.join("\n")
}
