//! Process-local diagnostics with explicit export. Never record original identifiers or payloads.

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use harw_protocol::{TurnEvent, endpoint::UI_STALL_MS};
use harw_types::{SessionId, TurnId};

use crate::SessionCursor;

#[cfg(feature = "onion")]
mod remote;
#[cfg(feature = "onion")]
pub(crate) mod standing;

pub const MAX_EVENTS: usize = 256;
pub const MAX_EXPORT_BYTES: usize = 64 * 1024;
pub const MAX_TRACE_DURATION: Duration = Duration::from_secs(10 * 60);

/// Without a frame for this long after new data, the screen stands still.
const STALL: Duration = Duration::from_millis(UI_STALL_MS);
/// The closest distance between two recorded changes of the screen.
const PACE: Duration = Duration::from_millis(500);

const EXPORT_PREFIX: &str = "harw-diagnostics-v1 dropped=";
// Reserve space for a full u64 drop count even when it currently has fewer digits.
const EXPORT_HEADER_MAX_BYTES: usize = EXPORT_PREFIX.len() + 20 + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Domain {
    Chat,
    Stream,
    Onion,
    /// What the phone showed of the open chat. Off unless someone asks for it.
    Ui,
}

impl Domain {
    const fn index(self) -> usize {
        match self {
            Self::Chat => 0,
            Self::Stream => 1,
            Self::Onion => 2,
            Self::Ui => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Severity {
    const fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

/// Trace is intentionally not a persistent level; use `enable_trace`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Level {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum BaseLevel {
    Off,
    Error,
    #[default]
    Warn,
    Info,
    Debug,
}

impl From<BaseLevel> for Level {
    fn from(base: BaseLevel) -> Self {
        match base {
            BaseLevel::Off => Self::Off,
            BaseLevel::Error => Self::Error,
            BaseLevel::Warn => Self::Warn,
            BaseLevel::Info => Self::Info,
            BaseLevel::Debug => Self::Debug,
        }
    }
}

impl Level {
    fn accepts(self, severity: Severity) -> bool {
        let maximum = match self {
            Self::Off => return false,
            Self::Error => Severity::Error,
            Self::Warn => Severity::Warn,
            Self::Info => Severity::Info,
            Self::Debug => Severity::Debug,
            Self::Trace => Severity::Trace,
        };
        severity <= maximum
    }
}

/// Counter allocated by this process, not a hash or encoding of a session/turn ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnAlias(u64);

impl TurnAlias {
    pub const fn from_counter(counter: u64) -> Self {
        Self(counter)
    }
}

/// Counter allocated by this process, not a remote or device identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionEpoch(u64);

impl ConnectionEpoch {
    pub const fn from_counter(counter: u64) -> Self {
        Self(counter)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderOutcome {
    Unknown,
    Completed,
    Length,
    Policy,
    Interrupted,
    Failed,
}

impl ProviderOutcome {
    const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Completed => "completed",
            Self::Length => "length",
            Self::Policy => "policy",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatEvent {
    TurnStarted { turn: TurnAlias, attempt: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Attached {
        attachment: AttachmentEpoch,
    },
    AttachmentEnded {
        attachment: AttachmentEpoch,
    },
    Signal {
        attachment: AttachmentEpoch,
        signal: StreamSignal,
    },
    /// Counts only contiguous, accepted live events on this attachment.
    ObservedTurnEnd {
        attachment: AttachmentEpoch,
        local_turn: TurnAlias,
        outcome: WireTurnOutcome,
        answer_chunks: u64,
        answer_utf8_bytes: u64,
        reasoning_chunks: u64,
    },
    Finished {
        turn: TurnAlias,
        attempt: u32,
        outcome: ProviderOutcome,
        accepted: u64,
        replayed: u64,
        retained_visible_bytes: u64,
        durable_visible_bytes: Option<u64>,
        live_tail_capped: bool,
    },
}

/// Terminal evidence from the session wire, not an inferred provider reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireTurnOutcome {
    Completed,
    Aborted,
    Failed { retryable: bool },
}

impl WireTurnOutcome {
    const fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Aborted => "aborted",
            Self::Failed { retryable: true } => "failed_retryable",
            Self::Failed { retryable: false } => "failed_not_retryable",
        }
    }
}

/// Closed vocabulary: never put a provider message, cursor or identifier in logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamSignal {
    TurnStarted,
    TurnCompleted,
    TurnAborted,
    TurnFailed,
    AnswerDelta,
    ReasoningDelta,
    Reattach,
    Refresh,
    EndOfStream,
    ConnectionError,
    ProtocolError,
    Revoked,
}

impl StreamSignal {
    const fn label(self) -> &'static str {
        match self {
            Self::TurnStarted => "turn_started",
            Self::TurnCompleted => "turn_completed",
            Self::TurnAborted => "turn_aborted",
            Self::TurnFailed => "turn_failed",
            Self::AnswerDelta => "answer_delta",
            Self::ReasoningDelta => "reasoning_delta",
            Self::Reattach => "reattach",
            Self::Refresh => "refresh",
            Self::EndOfStream => "end_of_stream",
            Self::ConnectionError => "connection_error",
            Self::ProtocolError => "protocol_error",
            Self::Revoked => "revoked",
        }
    }

    const fn severity(self) -> Severity {
        match self {
            Self::TurnFailed | Self::ProtocolError => Severity::Error,
            Self::EndOfStream | Self::ConnectionError | Self::Revoked => Severity::Warn,
            Self::TurnStarted | Self::TurnCompleted | Self::TurnAborted => Severity::Info,
            Self::Reattach | Self::Refresh => Severity::Debug,
            Self::AnswerDelta | Self::ReasoningDelta => Severity::Trace,
        }
    }

    /// Whether the phone received something which the chat shows.
    const fn delivers(self) -> bool {
        matches!(
            self,
            Self::TurnStarted
                | Self::TurnCompleted
                | Self::TurnAborted
                | Self::TurnFailed
                | Self::AnswerDelta
                | Self::ReasoningDelta
        )
    }

    const fn domain(self) -> Domain {
        match self {
            Self::TurnStarted | Self::TurnCompleted | Self::TurnAborted | Self::TurnFailed => {
                Domain::Chat
            }
            _ => Domain::Stream,
        }
    }
}

/// Only fixed, non-secret stage labels may enter the diagnostic export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnionFailureStage {
    TorBootstrap,
    OnionStream,
    NodeTransport,
    Upgrade,
    SessionHello,
    Unknown,
}

impl OnionFailureStage {
    const fn label(self) -> &'static str {
        match self {
            Self::TorBootstrap => "tor_bootstrap",
            Self::OnionStream => "onion_stream",
            Self::NodeTransport => "node_transport",
            Self::Upgrade => "upgrade",
            Self::SessionHello => "session_hello",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnionEvent {
    Connecting {
        connection: ConnectionEpoch,
    },
    Connected {
        connection: ConnectionEpoch,
        elapsed_ms: u64,
    },
    Failed {
        connection: ConnectionEpoch,
        elapsed_ms: u64,
        stage: OnionFailureStage,
        retryable: bool,
    },
    Cancelled {
        connection: ConnectionEpoch,
        elapsed_ms: u64,
    },
    Disconnected {
        connection: ConnectionEpoch,
    },
}

/// Steps of the display. Never which chat or turn, and never its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiEvent {
    /// Received data became the state of the chat.
    Applied,
    /// A frame with that state was shown.
    Rendered,
    /// No frame followed for this long.
    Stalled { waited_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticEvent {
    Chat(ChatEvent),
    Stream(StreamEvent),
    Onion(OnionEvent),
    Ui(UiEvent),
}

impl DiagnosticEvent {
    const fn domain(self) -> Domain {
        match self {
            Self::Chat(_) => Domain::Chat,
            Self::Stream(StreamEvent::Signal { signal, .. }) => signal.domain(),
            Self::Stream(_) => Domain::Stream,
            Self::Onion(_) => Domain::Onion,
            Self::Ui(_) => Domain::Ui,
        }
    }

    fn fields(self) -> String {
        match self {
            Self::Chat(ChatEvent::TurnStarted { turn, attempt }) => {
                format!(
                    "domain=chat event=turn_started turn={} attempt={attempt}",
                    turn.0
                )
            }
            Self::Stream(StreamEvent::Attached { attachment }) => {
                format!("domain=stream event=attached attachment={}", attachment.0)
            }
            Self::Stream(StreamEvent::AttachmentEnded { attachment }) => {
                format!(
                    "domain=stream event=attachment_ended attachment={}",
                    attachment.0
                )
            }
            Self::Stream(StreamEvent::Signal { attachment, signal }) => {
                let domain = if signal.domain() == Domain::Chat {
                    "chat"
                } else {
                    "stream"
                };
                format!(
                    "domain={domain} event={} attachment={}",
                    signal.label(),
                    attachment.0
                )
            }
            Self::Stream(StreamEvent::ObservedTurnEnd {
                attachment,
                local_turn,
                outcome,
                answer_chunks,
                answer_utf8_bytes,
                reasoning_chunks,
            }) => {
                format!(
                    "domain=stream event=observed_turn_end attachment={} turn={} outcome={} answer_chunks={answer_chunks} answer_utf8_bytes={answer_utf8_bytes} reasoning_chunks={reasoning_chunks}",
                    attachment.0,
                    local_turn.0,
                    outcome.label(),
                )
            }
            Self::Stream(StreamEvent::Finished {
                turn,
                attempt,
                outcome,
                accepted,
                replayed,
                retained_visible_bytes,
                durable_visible_bytes,
                live_tail_capped,
            }) => {
                let durable =
                    durable_visible_bytes.map_or_else(|| "unknown".into(), |n| n.to_string());
                format!(
                    "domain=stream event=finished turn={} attempt={attempt} outcome={} accepted={accepted} replayed={replayed} retained_visible_bytes={retained_visible_bytes} durable_visible_bytes={durable} live_tail_capped={live_tail_capped}",
                    turn.0,
                    outcome.label(),
                )
            }
            Self::Onion(OnionEvent::Connecting { connection }) => {
                format!("domain=onion event=connecting connection={}", connection.0)
            }
            Self::Onion(OnionEvent::Connected {
                connection,
                elapsed_ms,
            }) => {
                format!(
                    "domain=onion event=connected connection={} elapsed_ms={elapsed_ms}",
                    connection.0
                )
            }
            Self::Onion(OnionEvent::Failed {
                connection,
                elapsed_ms,
                stage,
                retryable,
            }) => {
                format!(
                    "domain=onion event=failed connection={} elapsed_ms={elapsed_ms} stage={} retryable={retryable}",
                    connection.0,
                    stage.label()
                )
            }
            Self::Onion(OnionEvent::Cancelled {
                connection,
                elapsed_ms,
            }) => {
                format!(
                    "domain=onion event=cancelled connection={} elapsed_ms={elapsed_ms}",
                    connection.0
                )
            }
            Self::Onion(OnionEvent::Disconnected { connection }) => {
                format!(
                    "domain=onion event=disconnected connection={}",
                    connection.0
                )
            }
            Self::Ui(UiEvent::Applied) => "domain=ui event=reducer_applied".into(),
            Self::Ui(UiEvent::Rendered) => "domain=ui event=frame_rendered".into(),
            Self::Ui(UiEvent::Stalled { waited_ms }) => {
                format!("domain=ui event=ui_stalled waited_ms={waited_ms}")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordResult {
    Filtered,
    Stored(u64),
    Dropped,
}

#[derive(Clone, Copy, Debug, Default)]
struct DomainSetting {
    base: BaseLevel,
    trace_until: Option<Duration>,
}

/// The display is not even measured by default.
fn default_settings() -> [DomainSetting; 4] {
    let mut settings = [DomainSetting::default(); 4];
    settings[Domain::Ui.index()].base = BaseLevel::Off;
    settings
}

fn milliseconds(value: Duration) -> u64 {
    u64::try_from(value.as_millis()).unwrap_or(u64::MAX)
}

/// Compares what the phone received with what it showed of the open chat.
/// Nothing here runs on its own: stream events, reads and frames look at the
/// times. So a blocked main thread is noticed, and an idle phone does no work.
/// The ids stay in memory and are never formatted.
#[derive(Default)]
struct Screen {
    chat: Option<SessionId>,
    /// Whether the last look measured. Nothing from another time counts.
    active: bool,
    turn: Option<TurnId>,
    head: Option<SessionCursor>,
    /// The latest ticket for a frame, and the latest one that is settled.
    tickets: u64,
    settled: u64,
    /// When the latest ticket was given.
    published: Duration,
    /// Data arrived which no ticket covers yet.
    received: bool,
    /// Since when something was not shown yet.
    waiting: Option<Duration>,
    /// This wait is already reported.
    stalled: bool,
    /// A recorded change or stall still needs its frame.
    awaits_frame: bool,
    /// The last recorded change, and the last three records, newest first.
    applied: Option<Duration>,
    recorded: [Option<Duration>; 3],
}

impl Screen {
    /// Forget the measurement and refuse its tickets. The chat stays, and so
    /// does the pace of the records.
    fn restart(&mut self) {
        *self = Self {
            chat: self.chat.take(),
            active: self.active,
            tickets: self.tickets,
            settled: self.tickets,
            applied: self.applied,
            recorded: self.recorded,
            ..Self::default()
        };
    }

    /// Whether a change and its frame still fit into four records per second.
    fn paced(&self, now: Duration) -> bool {
        let since = |at: Duration| now.saturating_sub(at);
        self.applied.is_none_or(|at| since(at) >= PACE)
            && self.recorded[2].is_none_or(|at| since(at) >= Duration::from_secs(1))
    }

    fn receive(&mut self, now: Duration) {
        self.received = true;
        self.waiting.get_or_insert(now);
    }

    /// Nothing is applied without a connection. That is no frozen screen,
    /// unless a frame is still due.
    fn disconnect(&mut self) {
        self.received = false;
        if self.settled == self.tickets {
            self.waiting = None;
            self.stalled = false;
        }
    }
}

struct Entry {
    number: u64,
    elapsed: Duration,
    severity: Severity,
    event: DiagnosticEvent,
    bytes: usize,
}

impl Entry {
    fn serialize(&self) -> String {
        format!(
            "n={} t_ms={} severity={} {}\n",
            self.number,
            self.elapsed.as_millis(),
            self.severity.label(),
            self.event.fields(),
        )
    }
}

/// A bounded, RAM-only collector. The owner supplies elapsed time from one
/// process-local monotonic origin (for example, `Instant::elapsed`).
/// Synchronization and the explicit policy for when to reveal/share an export
/// belong to its owner; this type never writes files, logs, or emits I/O.
pub struct DiagnosticRing {
    #[cfg(feature = "onion")]
    remote: Option<remote::Window>,
    entries: VecDeque<Entry>,
    max_events: usize,
    max_event_bytes: usize,
    event_bytes: usize,
    dropped: u64,
    last_number: u64,
    last_elapsed: Duration,
    settings: [DomainSetting; 4],
    screen: Screen,
}

impl Default for DiagnosticRing {
    fn default() -> Self {
        Self::with_limits(MAX_EVENTS, MAX_EXPORT_BYTES)
    }
}

impl DiagnosticRing {
    /// Bounds are clamped to the product caps. The minimum export budget reserves
    /// the header alone; zero event capacity is allowed.
    pub fn with_limits(events: usize, export_bytes: usize) -> Self {
        Self {
            #[cfg(feature = "onion")]
            remote: None,
            entries: VecDeque::new(),
            max_events: events.min(MAX_EVENTS),
            max_event_bytes: export_bytes.clamp(EXPORT_HEADER_MAX_BYTES, MAX_EXPORT_BYTES)
                - EXPORT_HEADER_MAX_BYTES,
            event_bytes: 0,
            dropped: 0,
            last_number: 0,
            last_elapsed: Duration::ZERO,
            settings: default_settings(),
            screen: Screen::default(),
        }
    }

    pub fn set_level(&mut self, domain: Domain, level: BaseLevel) {
        self.settings[domain.index()] = DomainSetting {
            base: level,
            trace_until: None,
        };
    }

    pub fn enable_trace(&mut self, domain: Domain, elapsed: Duration, duration: Duration) {
        let now = self.advance_clock(elapsed);
        let deadline = now.saturating_add(duration.min(MAX_TRACE_DURATION));
        self.settings[domain.index()].trace_until = (deadline > now).then_some(deadline);
    }

    pub fn level(&mut self, domain: Domain, elapsed: Duration) -> Level {
        let now = self.advance_clock(elapsed);
        #[cfg(feature = "onion")]
        if self
            .remote
            .as_ref()
            .is_some_and(|window| window.tracing(domain, now))
        {
            return Level::Trace;
        }
        let setting = &mut self.settings[domain.index()];
        if setting.trace_until.is_some_and(|until| now < until) {
            return Level::Trace;
        }
        setting.trace_until = None;
        setting.base.into()
    }

    fn advance_clock(&mut self, elapsed: Duration) -> Duration {
        self.last_elapsed = self.last_elapsed.max(elapsed);
        self.last_elapsed
    }

    pub fn record(
        &mut self,
        elapsed: Duration,
        severity: Severity,
        event: DiagnosticEvent,
    ) -> RecordResult {
        if !self.level(event.domain(), elapsed).accepts(severity) {
            return RecordResult::Filtered;
        }
        #[cfg(feature = "onion")]
        if let Some(window) = self.remote.as_mut() {
            window.record(self.last_elapsed, event);
        }
        let Some(number) = self.last_number.checked_add(1) else {
            self.count_drop();
            return RecordResult::Dropped;
        };
        self.last_number = number;
        let mut entry = Entry {
            number,
            elapsed: self.last_elapsed,
            severity,
            event,
            bytes: 0,
        };
        entry.bytes = entry.serialize().len();
        if self.max_events == 0 || entry.bytes > self.max_event_bytes {
            self.count_drop();
            return RecordResult::Dropped;
        }
        while self.entries.len() >= self.max_events
            || self.event_bytes + entry.bytes > self.max_event_bytes
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.event_bytes -= evicted.bytes;
            self.count_drop();
        }
        self.event_bytes += entry.bytes;
        self.entries.push_back(entry);
        RecordResult::Stored(number)
    }

    /// Whether the display is measured now. A window of the owner's choice or
    /// a local level asks for it. Each change starts the measurement over.
    fn measuring(&mut self, elapsed: Duration) -> bool {
        let now = self.advance_clock(elapsed);
        let active = self.level(Domain::Ui, now) != Level::Off || self.shares_screen(now);
        if self.screen.active != active {
            self.screen.active = active;
            self.screen.restart();
        }
        active
    }

    /// Change what is measured, and notice a pause on either side of it.
    fn retune(&mut self, elapsed: Duration, change: impl FnOnce(&mut Self)) {
        self.measuring(elapsed);
        change(self);
        self.measuring(elapsed);
    }

    /// Which chat is on the screen. `None` also while the app is hidden.
    fn show(&mut self, chat: Option<SessionId>) {
        if self.screen.chat == chat {
            return;
        }
        self.screen.restart();
        self.screen.chat = chat;
        #[cfg(feature = "onion")]
        if let Some(window) = self.remote.as_mut() {
            window.show(self.screen.chat.clone());
        }
    }

    /// The state of the chat was published to the display. A ticket asks to be
    /// told about the frame which shows it.
    fn publish(
        &mut self,
        elapsed: Duration,
        chat: &SessionId,
        turn: Option<TurnId>,
        head: Option<SessionCursor>,
    ) -> Option<u64> {
        let now = self.advance_clock(elapsed);
        if self.screen.chat.as_ref() != Some(chat) || !self.measuring(now) {
            return None;
        }
        self.check_screen(now);
        let fresh = self.screen.head != head;
        self.screen.turn = turn;
        if !fresh && self.screen.waiting.is_none() {
            return None;
        }
        let ticket = self.screen.tickets.checked_add(1)?;
        self.screen.tickets = ticket;
        self.screen.head = head;
        self.screen.published = now;
        self.screen.received = false;
        self.screen.waiting.get_or_insert(now);
        if fresh {
            if self.screen.paced(now) {
                self.screen.applied = Some(now);
                self.screen.awaits_frame = true;
                self.display(now, Severity::Trace, UiEvent::Applied, Some(0));
            } else {
                self.mark(now, DiagnosticEvent::Ui(UiEvent::Applied));
            }
        }
        Some(ticket)
    }

    /// The frame of a ticket was shown. Older tickets are shown with it.
    fn rendered(&mut self, elapsed: Duration, ticket: u64) {
        let now = self.advance_clock(elapsed);
        if !self.measuring(now) || ticket <= self.screen.settled || ticket > self.screen.tickets {
            return;
        }
        // A freeze which ends with this frame comes before it.
        self.check_screen(now);
        let screen = &mut self.screen;
        let latest = ticket == screen.tickets;
        let late_ms = latest.then(|| milliseconds(now.saturating_sub(screen.published)));
        screen.settled = ticket;
        screen.waiting = (screen.received || !latest).then_some(now);
        screen.stalled = false;
        if std::mem::take(&mut screen.awaits_frame) {
            self.display(now, Severity::Trace, UiEvent::Rendered, late_ms);
        } else {
            self.mark(now, DiagnosticEvent::Ui(UiEvent::Rendered));
        }
    }

    /// Report a wait which is too long, once. Needs no call from the display.
    fn check_screen(&mut self, elapsed: Duration) {
        let now = self.advance_clock(elapsed);
        if !self.measuring(now) || self.screen.stalled {
            return;
        }
        let Some(over) = self
            .screen
            .waiting
            .and_then(|since| now.saturating_sub(since).checked_sub(STALL))
        else {
            return;
        };
        self.screen.stalled = true;
        self.screen.awaits_frame = true;
        let waited_ms = milliseconds(STALL.saturating_add(over));
        let event = UiEvent::Stalled { waited_ms };
        self.display(now, Severity::Warn, event, Some(milliseconds(over)));
    }

    fn display(&mut self, now: Duration, severity: Severity, event: UiEvent, late_ms: Option<u64>) {
        let [first, second, _] = self.screen.recorded;
        self.screen.recorded = [Some(now), first, second];
        let turn = self.screen.turn.clone();
        self.reveal(now, DiagnosticEvent::Ui(event), late_ms, turn.as_ref());
        self.record(now, severity, DiagnosticEvent::Ui(event));
    }

    /// Credit a stream event to its chat. Only the open chat counts.
    fn attribute(
        &mut self,
        elapsed: Duration,
        event: StreamEvent,
        chat: &SessionId,
        turn: Option<&TurnId>,
    ) {
        let now = self.advance_clock(elapsed);
        if self.screen.chat.as_ref() != Some(chat) || !self.measuring(now) {
            return;
        }
        self.check_screen(now);
        match event {
            StreamEvent::Attached { .. } => self.screen.receive(now),
            StreamEvent::Signal { signal, .. } if signal.delivers() => self.screen.receive(now),
            StreamEvent::AttachmentEnded { .. } => self.screen.disconnect(),
            _ => {}
        }
        self.reveal(now, DiagnosticEvent::Stream(event), Some(0), turn);
    }

    fn count_drop(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Remove retained events and reset the drop count, without reusing event
    /// numbers or changing the user's selected levels.
    pub fn clear(&mut self) {
        #[cfg(feature = "onion")]
        if let Some(window) = self.remote.as_mut() {
            window.clear();
        }
        self.entries.clear();
        self.event_bytes = 0;
        self.dropped = 0;
    }

    /// The same bounded versioned text serves preview and explicit export.
    pub fn export_text(&self) -> String {
        let mut text = String::with_capacity(EXPORT_HEADER_MAX_BYTES + self.event_bytes);
        text.push_str(&format!("{EXPORT_PREFIX}{}\n", self.dropped));
        for entry in &self.entries {
            text.push_str(&entry.serialize());
        }
        text
    }
}

/// The way to a window for the display. The grant is the consent, so the local
/// levels do not matter here.
#[cfg(feature = "onion")]
impl DiagnosticRing {
    fn shares_screen(&self, now: Duration) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|window| window.shows_screen(now))
    }

    /// Remember a step as the latest one without recording it.
    fn mark(&mut self, now: Duration, event: DiagnosticEvent) {
        if let Some(window) = self.remote.as_mut() {
            window.mark(now, event);
        }
    }

    fn reveal(
        &mut self,
        now: Duration,
        event: DiagnosticEvent,
        late_ms: Option<u64>,
        turn: Option<&TurnId>,
    ) {
        if let (Some(window), Some(chat)) = (self.remote.as_mut(), self.screen.chat.as_ref()) {
            window.reveal(now, event, late_ms, chat, turn);
        }
    }
}

/// Without Onion there is no remote window.
#[cfg(not(feature = "onion"))]
impl DiagnosticRing {
    fn shares_screen(&self, _now: Duration) -> bool {
        false
    }

    fn mark(&mut self, _now: Duration, _event: DiagnosticEvent) {}

    fn reveal(
        &mut self,
        _now: Duration,
        _event: DiagnosticEvent,
        _late_ms: Option<u64>,
        _turn: Option<&TurnId>,
    ) {
    }
}

/// Process-local attachment ordinal, never the host's session ID or cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachmentEpoch(u64);

/// Generated labels and numbers only. This is an explicit snapshot, not a log sink.
#[derive(uniffi::Record)]
pub struct DiagnosticSnapshot {
    pub text: String,
    pub retained: u32,
    pub dropped: u64,
}

#[derive(Default)]
struct DiagnosticState {
    ring: DiagnosticRing,
    /// Who read what over a remote window. Never part of an export.
    #[cfg(feature = "onion")]
    journal: standing::Journal,
    last_scope: u64,
    summary_barrier: u64,
}

/// One owner for the lifetime of a mobile core. Never persists or emits to logging.
pub(crate) struct DiagnosticLog {
    origin: Instant,
    state: Mutex<DiagnosticState>,
    #[cfg(feature = "onion")]
    standing: standing::Signals,
}

impl Default for DiagnosticLog {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            state: Mutex::default(),
            #[cfg(feature = "onion")]
            standing: standing::Signals::default(),
        }
    }
}

impl DiagnosticLog {
    fn state(&self) -> MutexGuard<'_, DiagnosticState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn snapshot(&self) -> DiagnosticSnapshot {
        let mut state = self.state();
        state.ring.check_screen(self.origin.elapsed());
        DiagnosticSnapshot {
            text: state.ring.export_text(),
            // The ring is bounded to MAX_EVENTS, far below u32::MAX.
            retained: state.ring.len() as u32,
            dropped: state.ring.dropped(),
        }
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state();
        state.ring.clear();
        state.summary_barrier = state.last_scope;
    }

    pub(crate) fn level(&self, domain: Domain) -> Level {
        self.state().ring.level(domain, self.origin.elapsed())
    }

    pub(crate) fn set_level(&self, domain: Domain, level: BaseLevel) {
        let mut state = self.state();
        state
            .ring
            .retune(self.origin.elapsed(), |ring| ring.set_level(domain, level));
        if domain == Domain::Stream && level == BaseLevel::Off {
            state.summary_barrier = state.last_scope;
        }
    }

    pub(crate) fn enable_trace(&self, domain: Domain) {
        let mut state = self.state();
        let now = self.origin.elapsed();
        state.ring.retune(now, |ring| {
            ring.enable_trace(domain, now, MAX_TRACE_DURATION);
        });
    }

    /// Which chat is on the screen, or `None` while the app is hidden. It is
    /// kept in memory even while nothing is measured.
    #[cfg_attr(not(feature = "onion"), allow(dead_code))] // Exported with the Onion visits.
    pub(crate) fn ui_shown(&self, chat: Option<SessionId>) {
        self.state().ring.show(chat);
    }

    /// `None` if no frame has to be reported, always while nothing is measured.
    #[cfg_attr(not(feature = "onion"), allow(dead_code))]
    pub(crate) fn ui_published(
        &self,
        chat: &SessionId,
        turn: Option<TurnId>,
        head: Option<SessionCursor>,
    ) -> Option<u64> {
        let mut state = self.state();
        let now = self.origin.elapsed();
        state.ring.publish(now, chat, turn, head)
    }

    #[cfg_attr(not(feature = "onion"), allow(dead_code))]
    pub(crate) fn ui_rendered(&self, ticket: u64) {
        let mut state = self.state();
        let now = self.origin.elapsed();
        state.ring.rendered(now, ticket);
    }

    fn next_scope(&self) -> Option<u64> {
        let mut state = self.state();
        let next = state.last_scope.checked_add(1)?;
        state.last_scope = next;
        Some(next)
    }

    fn begin_turn_alias(&self) -> Option<TurnAlias> {
        let mut state = self.state();
        if state.ring.level(Domain::Stream, self.origin.elapsed()) == Level::Off {
            return None;
        }
        let next = state.last_scope.checked_add(1)?;
        state.last_scope = next;
        Some(TurnAlias::from_counter(next))
    }

    fn info(&self, event: DiagnosticEvent) {
        self.state()
            .ring
            .record(self.origin.elapsed(), Severity::Info, event);
    }

    pub(crate) fn begin_onion(&self) -> Option<OnionDiagnostic<'_>> {
        let connection = ConnectionEpoch::from_counter(self.next_scope()?);
        let started = self.origin.elapsed();
        self.info(DiagnosticEvent::Onion(OnionEvent::Connecting {
            connection,
        }));
        Some(OnionDiagnostic {
            log: self,
            connection,
            started,
            connected: false,
            finished: false,
        })
    }

    pub(crate) fn begin_attachment(&self) -> Option<AttachmentDiagnostic<'_>> {
        let attachment = AttachmentEpoch(self.next_scope()?);
        self.info(DiagnosticEvent::Stream(StreamEvent::Attached {
            attachment,
        }));
        Some(AttachmentDiagnostic {
            log: self,
            attachment,
            observed_turn: None,
            chat: None,
            turn: None,
        })
    }
}

/// Records only observed route lifetime; a failed/cancelled dial is not a disconnect.
pub(crate) struct OnionDiagnostic<'a> {
    log: &'a DiagnosticLog,
    connection: ConnectionEpoch,
    started: Duration,
    connected: bool,
    finished: bool,
}

impl OnionDiagnostic<'_> {
    fn elapsed_ms(&self) -> u64 {
        self.log
            .origin
            .elapsed()
            .saturating_sub(self.started)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    pub(crate) fn failed(&mut self, stage: OnionFailureStage, retryable: bool) {
        if self.connected || self.finished {
            return;
        }
        self.finished = true;
        let event = DiagnosticEvent::Onion(OnionEvent::Failed {
            connection: self.connection,
            elapsed_ms: self.elapsed_ms(),
            stage,
            retryable,
        });
        self.log
            .state()
            .ring
            .record(self.log.origin.elapsed(), Severity::Warn, event);
    }

    pub(crate) fn cancelled(&mut self) {
        if self.connected || self.finished {
            return;
        }
        self.finished = true;
        self.log.info(DiagnosticEvent::Onion(OnionEvent::Cancelled {
            connection: self.connection,
            elapsed_ms: self.elapsed_ms(),
        }));
    }

    pub(crate) fn connected(&mut self) {
        if self.connected || self.finished {
            return;
        }
        self.connected = true;
        let elapsed = self.log.origin.elapsed().saturating_sub(self.started);
        self.log.info(DiagnosticEvent::Onion(OnionEvent::Connected {
            connection: self.connection,
            elapsed_ms: elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
        }));
    }
}

impl Drop for OnionDiagnostic<'_> {
    fn drop(&mut self) {
        if self.connected {
            self.log
                .info(DiagnosticEvent::Onion(OnionEvent::Disconnected {
                    connection: self.connection,
                }));
        }
    }
}

/// Tracks only the observed attachment lifecycle, without guessing why it ended.
pub(crate) struct AttachmentDiagnostic<'a> {
    log: &'a DiagnosticLog,
    attachment: AttachmentEpoch,
    observed_turn: Option<ObservedTurn>,
    /// Both only name the source of an event within the process. They reach a
    /// viewer as an alias of one capture, and never the ring or its export.
    chat: Option<SessionId>,
    turn: Option<TurnId>,
}

struct ObservedTurn {
    // Only used for in-memory equality; never sent to the ring or formatted.
    wire_id: TurnId,
    alias: TurnAlias,
    answer_chunks: u64,
    answer_utf8_bytes: u64,
    reasoning_chunks: u64,
}

impl AttachmentDiagnostic<'_> {
    /// Name the chat of this attachment. Its start is already recorded, so it
    /// is only credited to the chat here.
    pub(crate) fn for_session(mut self, chat: &SessionId) -> Self {
        self.credit(
            StreamEvent::Attached {
                attachment: self.attachment,
            },
            Some(chat),
        );
        self.chat = Some(chat.clone());
        self
    }

    fn credit(&self, event: StreamEvent, chat: Option<&SessionId>) {
        if let Some(chat) = chat {
            let mut state = self.log.state();
            let now = self.log.origin.elapsed();
            state.ring.attribute(now, event, chat, self.turn.as_ref());
        }
    }

    pub(crate) fn observe_turn(&mut self, event: &TurnEvent) {
        match event {
            TurnEvent::TurnStarted { turn_id, .. }
            | TurnEvent::AssistantDelta { turn_id, .. }
            | TurnEvent::ReasoningDelta { turn_id, .. } => {
                if self.turn.as_ref() != Some(turn_id) {
                    self.turn = Some(turn_id.clone());
                }
            }
            TurnEvent::TurnCompleted { .. }
            | TurnEvent::TurnAborted { .. }
            | TurnEvent::TurnFailed { .. } => self.turn = None,
            _ => {}
        }
        let (wire_id, outcome) = match event {
            TurnEvent::TurnStarted { turn_id, .. } => {
                if self
                    .observed_turn
                    .as_ref()
                    .is_some_and(|turn| &turn.wire_id == turn_id)
                {
                    return;
                }
                self.observed_turn = self.log.begin_turn_alias().map(|alias| ObservedTurn {
                    wire_id: turn_id.clone(),
                    alias,
                    answer_chunks: 0,
                    answer_utf8_bytes: 0,
                    reasoning_chunks: 0,
                });
                return;
            }
            TurnEvent::AssistantDelta { turn_id, text } => {
                if let Some(turn) = self
                    .observed_turn
                    .as_mut()
                    .filter(|turn| &turn.wire_id == turn_id)
                {
                    turn.answer_chunks = turn.answer_chunks.saturating_add(1);
                    turn.answer_utf8_bytes = turn
                        .answer_utf8_bytes
                        .saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
                }
                return;
            }
            TurnEvent::ReasoningDelta { turn_id, .. } => {
                if let Some(turn) = self
                    .observed_turn
                    .as_mut()
                    .filter(|turn| &turn.wire_id == turn_id)
                {
                    turn.reasoning_chunks = turn.reasoning_chunks.saturating_add(1);
                }
                return;
            }
            TurnEvent::TurnCompleted { turn_id, .. } => (turn_id, WireTurnOutcome::Completed),
            TurnEvent::TurnAborted { turn_id } => (turn_id, WireTurnOutcome::Aborted),
            TurnEvent::TurnFailed {
                turn_id, retryable, ..
            } => (
                turn_id,
                WireTurnOutcome::Failed {
                    retryable: *retryable,
                },
            ),
            _ => return,
        };
        if !self
            .observed_turn
            .as_ref()
            .is_some_and(|turn| &turn.wire_id == wire_id)
        {
            return;
        }
        let Some(turn) = self.observed_turn.take() else {
            return;
        };
        let severity = if matches!(outcome, WireTurnOutcome::Failed { .. }) {
            Severity::Error
        } else {
            Severity::Info
        };
        let mut state = self.log.state();
        if turn.alias.0 <= state.summary_barrier {
            return;
        }
        state.ring.record(
            self.log.origin.elapsed(),
            severity,
            DiagnosticEvent::Stream(StreamEvent::ObservedTurnEnd {
                attachment: self.attachment,
                local_turn: turn.alias,
                outcome,
                answer_chunks: turn.answer_chunks,
                answer_utf8_bytes: turn.answer_utf8_bytes,
                reasoning_chunks: turn.reasoning_chunks,
            }),
        );
    }

    pub(crate) fn signal(&self, signal: StreamSignal) {
        let event = StreamEvent::Signal {
            attachment: self.attachment,
            signal,
        };
        self.credit(event, self.chat.as_ref());
        self.log.state().ring.record(
            self.log.origin.elapsed(),
            signal.severity(),
            DiagnosticEvent::Stream(event),
        );
    }
}

impl Drop for AttachmentDiagnostic<'_> {
    fn drop(&mut self) {
        let event = StreamEvent::AttachmentEnded {
            attachment: self.attachment,
        };
        self.credit(event, self.chat.as_ref());
        self.log.info(DiagnosticEvent::Stream(event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn chat() -> DiagnosticEvent {
        DiagnosticEvent::Chat(ChatEvent::TurnStarted {
            turn: TurnAlias::from_counter(1),
            attempt: 2,
        })
    }

    fn onion() -> DiagnosticEvent {
        DiagnosticEvent::Onion(OnionEvent::Connected {
            connection: ConnectionEpoch::from_counter(3),
            elapsed_ms: 5,
        })
    }

    #[test]
    fn defaults_warn_and_filters_each_domain_independently() {
        let mut ring = DiagnosticRing::default();
        assert_eq!(ring.level(Domain::Chat, at(0)), Level::Warn);
        assert_eq!(ring.level(Domain::Onion, at(0)), Level::Warn);
        assert_eq!(ring.level(Domain::Stream, at(0)), Level::Warn);
        assert_eq!(ring.level(Domain::Ui, at(0)), Level::Off);
        assert_eq!(
            ring.record(at(1), Severity::Error, chat()),
            RecordResult::Stored(1)
        );
        assert_eq!(
            ring.record(at(2), Severity::Info, chat()),
            RecordResult::Filtered
        );
        assert_eq!(
            ring.record(at(3), Severity::Warn, chat()),
            RecordResult::Stored(2)
        );
        ring.set_level(Domain::Onion, BaseLevel::Info);
        assert_eq!(
            ring.record(at(4), Severity::Info, onion()),
            RecordResult::Stored(3)
        );
        assert_eq!(
            ring.record(at(5), Severity::Debug, onion()),
            RecordResult::Filtered
        );
        ring.set_level(Domain::Chat, BaseLevel::Off);
        assert_eq!(
            ring.record(at(6), Severity::Error, chat()),
            RecordResult::Filtered
        );
        assert_eq!(ring.dropped(), 0);
    }

    #[test]
    fn default_count_limit_is_256() {
        let mut ring = DiagnosticRing::default();
        for n in 1..=257 {
            assert_eq!(
                ring.record(at(n), Severity::Warn, chat()),
                RecordResult::Stored(n)
            );
        }
        assert_eq!(ring.len(), 256);
        assert_eq!(ring.dropped(), 1);
    }

    #[test]
    fn trace_expires_at_deadline_and_restores_domain_level() {
        let mut ring = DiagnosticRing::default();
        ring.set_level(Domain::Chat, BaseLevel::Info);
        ring.enable_trace(Domain::Chat, at(100), at(10));
        assert_eq!(ring.level(Domain::Chat, at(109)), Level::Trace);
        assert_eq!(ring.level(Domain::Onion, at(109)), Level::Warn);
        assert_eq!(ring.level(Domain::Chat, at(110)), Level::Info);
        assert_eq!(ring.level(Domain::Chat, at(105)), Level::Info);
        assert_eq!(
            ring.record(at(111), Severity::Trace, chat()),
            RecordResult::Filtered
        );
        assert_eq!(
            ring.record(at(112), Severity::Info, chat()),
            RecordResult::Stored(1)
        );
    }

    #[test]
    fn trace_is_capped_and_a_manual_selection_cancels_it() {
        let mut ring = DiagnosticRing::default();
        ring.enable_trace(Domain::Chat, at(0), Duration::MAX);
        assert_eq!(ring.level(Domain::Chat, at(599_999)), Level::Trace);
        assert_eq!(ring.level(Domain::Chat, at(600_000)), Level::Warn);
        ring.enable_trace(Domain::Chat, at(600_001), at(500));
        assert_eq!(ring.level(Domain::Chat, at(600_002)), Level::Trace);
        ring.set_level(Domain::Chat, BaseLevel::Error);
        assert_eq!(ring.level(Domain::Chat, at(600_002)), Level::Error);
    }

    #[test]
    fn evicts_oldest_on_count_limit_and_clear_does_not_reuse_numbers() {
        let mut ring = DiagnosticRing::with_limits(2, 1024);
        ring.set_level(Domain::Chat, BaseLevel::Info);
        for n in 1..=3 {
            assert_eq!(
                ring.record(at(n), Severity::Info, chat()),
                RecordResult::Stored(n)
            );
        }
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.dropped(), 1);
        let export = ring.export_text();
        assert!(!export.lines().any(|line| line.starts_with("n=1 ")));
        assert!(export.lines().any(|line| line.starts_with("n=2 ")));
        assert!(export.lines().any(|line| line.starts_with("n=3 ")));
        ring.clear();
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.dropped(), 0);
        assert_eq!(
            ring.record(at(4), Severity::Info, chat()),
            RecordResult::Stored(4)
        );
    }

    #[test]
    fn exact_byte_bound_includes_header_and_counts_unretained_events() {
        let mut ring = DiagnosticRing::with_limits(9_999, 170);
        ring.set_level(Domain::Chat, BaseLevel::Info);
        for n in 1..=40 {
            ring.record(at(n), Severity::Info, chat());
            assert!(ring.export_text().len() <= 170);
        }
        assert!(ring.len() > 0);
        assert_eq!(ring.len() as u64 + ring.dropped(), 40);

        let mut too_small = DiagnosticRing::with_limits(2, EXPORT_HEADER_MAX_BYTES);
        too_small.set_level(Domain::Chat, BaseLevel::Info);
        assert_eq!(
            too_small.record(at(1), Severity::Info, chat()),
            RecordResult::Dropped
        );
        assert_eq!(too_small.dropped(), 1);
        assert!(too_small.export_text().len() <= EXPORT_HEADER_MAX_BYTES);
    }

    #[test]
    fn wire_exports_only_fixed_labels_and_explicit_numeric_facts() {
        let mut ring = DiagnosticRing::default();
        ring.set_level(Domain::Stream, BaseLevel::Info);
        ring.record(
            at(4),
            Severity::Info,
            DiagnosticEvent::Stream(StreamEvent::Finished {
                turn: TurnAlias::from_counter(7),
                attempt: 2,
                outcome: ProviderOutcome::Unknown,
                accepted: 9,
                replayed: 2,
                retained_visible_bytes: 256,
                durable_visible_bytes: None,
                live_tail_capped: false,
            }),
        );
        assert_eq!(
            ring.export_text(),
            "harw-diagnostics-v1 dropped=0\nn=1 t_ms=4 severity=info domain=stream event=finished turn=7 attempt=2 outcome=unknown accepted=9 replayed=2 retained_visible_bytes=256 durable_visible_bytes=unknown live_tail_capped=false\n"
        );
    }

    #[test]
    fn exhausted_sequence_drops_instead_of_wrapping_or_reusing() {
        let mut ring = DiagnosticRing::default();
        ring.last_number = u64::MAX - 1;
        ring.set_level(Domain::Chat, BaseLevel::Info);
        assert_eq!(
            ring.record(at(1), Severity::Info, chat()),
            RecordResult::Stored(u64::MAX)
        );
        assert_eq!(
            ring.record(at(2), Severity::Info, chat()),
            RecordResult::Dropped
        );
        assert_eq!(ring.dropped(), 1);
    }
}

#[cfg(test)]
mod screen_tests {
    use super::*;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn head(live: u32) -> Option<SessionCursor> {
        Some(SessionCursor {
            generation: 1,
            durable: 2,
            live,
        })
    }

    fn signal(signal: StreamSignal) -> StreamEvent {
        StreamEvent::Signal {
            attachment: AttachmentEpoch(7),
            signal,
        }
    }

    fn watched(chat: &SessionId) -> DiagnosticRing {
        let mut ring = DiagnosticRing::default();
        ring.show(Some(chat.clone()));
        ring.retune(at(0), |ring| {
            ring.enable_trace(Domain::Ui, at(0), MAX_TRACE_DURATION);
        });
        ring
    }

    fn steps(ring: &DiagnosticRing) -> Vec<(u64, UiEvent)> {
        ring.entries
            .iter()
            .filter_map(|entry| match entry.event {
                DiagnosticEvent::Ui(event) => Some((milliseconds(entry.elapsed), event)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_stall_is_found_without_any_call_from_the_display_and_only_once() {
        let chat = SessionId::from_str("chat");
        let stalled = |waited_ms| UiEvent::Stalled { waited_ms };

        // By the next stream event.
        let mut ring = watched(&chat);
        ring.attribute(at(10), signal(StreamSignal::AnswerDelta), &chat, None);
        ring.attribute(at(3_009), signal(StreamSignal::AnswerDelta), &chat, None);
        assert!(steps(&ring).is_empty());
        ring.attribute(at(3_110), signal(StreamSignal::Refresh), &chat, None);
        ring.attribute(at(9_000), signal(StreamSignal::AnswerDelta), &chat, None);
        assert_eq!(steps(&ring), [(3_110, stalled(3_100))]);

        // By a read alone, also while the chat still loads.
        let mut ring = watched(&chat);
        let attached = StreamEvent::Attached {
            attachment: AttachmentEpoch(7),
        };
        ring.attribute(at(0), attached, &chat, None);
        ring.check_screen(at(2_999));
        assert!(steps(&ring).is_empty());
        ring.check_screen(at(3_000));
        ring.check_screen(at(8_000));
        assert_eq!(steps(&ring), [(3_000, stalled(3_000))]);
    }

    #[test]
    fn the_local_snapshot_reports_a_stall_by_itself() -> Result<(), &'static str> {
        let chat = SessionId::from_str("chat");
        let mut log = DiagnosticLog::default();
        log.ui_shown(Some(chat.clone()));
        log.set_level(Domain::Ui, BaseLevel::Warn);
        log.ui_published(&chat, None, head(1)).ok_or("no ticket")?;
        assert!(!log.snapshot().text.contains("ui_stalled"));
        log.origin = log
            .origin
            .checked_sub(STALL)
            .ok_or("the clock just started")?;
        assert!(log.snapshot().text.contains("domain=ui event=ui_stalled"));
        assert_eq!(log.snapshot().retained, 1);
        Ok(())
    }

    #[test]
    fn a_late_frame_ends_the_stall_which_it_reports_first() -> Result<(), &'static str> {
        let chat = SessionId::from_str("chat");
        let mut ring = watched(&chat);
        let ticket = ring
            .publish(at(0), &chat, None, head(1))
            .ok_or("no ticket")?;
        ring.rendered(at(5_000), ticket);
        assert_eq!(
            steps(&ring),
            [
                (0, UiEvent::Applied),
                (5_000, UiEvent::Stalled { waited_ms: 5_000 }),
                (5_000, UiEvent::Rendered),
            ]
        );
        ring.check_screen(at(20_000));
        assert_eq!(steps(&ring).len(), 3);
        // Nothing new and nothing due, so no frame is asked for.
        assert_eq!(ring.publish(at(20_000), &chat, None, head(1)), None);
        Ok(())
    }

    #[test]
    fn data_behind_a_shown_frame_still_waits() -> Result<(), &'static str> {
        let chat = SessionId::from_str("chat");
        let mut ring = watched(&chat);
        let first = ring
            .publish(at(0), &chat, None, head(1))
            .ok_or("no ticket")?;
        ring.attribute(at(5), signal(StreamSignal::AnswerDelta), &chat, None);
        ring.rendered(at(10), first);
        assert_eq!(ring.screen.waiting, Some(at(10)));
        // The same state again covers it, although nothing new was applied.
        let second = ring
            .publish(at(1_000), &chat, None, head(1))
            .ok_or("no ticket")?;
        ring.rendered(at(1_020), second);
        assert_eq!(ring.screen.waiting, None);
        assert_eq!(
            steps(&ring),
            [(0, UiEvent::Applied), (10, UiEvent::Rendered)]
        );
        Ok(())
    }

    #[test]
    fn the_display_records_at_most_four_paired_steps_per_second() -> Result<(), &'static str> {
        let chat = SessionId::from_str("chat");
        let mut ring = watched(&chat);
        let mut now = 0;
        for live in 1..=600 {
            // One freeze in between must not lead to a burst after it.
            now += if live == 300 { 4_000 } else { 17 };
            let ticket = ring
                .publish(at(now), &chat, None, head(live))
                .ok_or("no ticket")?;
            now += if live == 300 { 4_000 } else { 9 };
            ring.rendered(at(now), ticket);
        }
        let steps = steps(&ring);
        assert!(steps.len() > 20);
        for (index, (time, step)) in steps.iter().enumerate() {
            let within = steps[index..]
                .iter()
                .take_while(|(later, _)| later - time < 1_000)
                .count();
            assert!(within <= 4, "{within} steps from {time}");
            if !matches!(step, UiEvent::Rendered) {
                assert!(matches!(
                    steps.get(index + 1),
                    Some((_, UiEvent::Rendered | UiEvent::Stalled { .. }))
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn stale_repeated_and_foreign_tickets_change_nothing() -> Result<(), &'static str> {
        let (chat, other) = (SessionId::from_str("chat"), SessionId::from_str("other"));
        let mut ring = watched(&chat);
        assert_eq!(ring.publish(at(0), &other, None, head(1)), None);
        let first = ring
            .publish(at(0), &chat, None, head(1))
            .ok_or("no ticket")?;
        ring.rendered(at(1), first + 1);
        assert_eq!(ring.screen.waiting, Some(at(0)));
        ring.rendered(at(2), first);
        ring.attribute(at(3), signal(StreamSignal::AnswerDelta), &chat, None);
        ring.rendered(at(4), first);
        assert_eq!(ring.screen.waiting, Some(at(3)));
        let second = ring
            .publish(at(5), &chat, None, head(2))
            .ok_or("no ticket")?;
        ring.show(Some(other.clone()));
        ring.show(Some(chat.clone()));
        let third = ring
            .publish(at(600), &chat, None, head(2))
            .ok_or("no ticket")?;
        ring.rendered(at(601), second);
        assert_eq!(ring.screen.waiting, Some(at(600)));
        ring.rendered(at(602), third);
        assert_eq!(ring.screen.waiting, None);
        Ok(())
    }

    #[test]
    fn an_unmeasured_time_leaves_no_stall_behind() {
        let chat = SessionId::from_str("chat");
        let mut ring = DiagnosticRing::default();
        ring.show(Some(chat.clone()));
        assert_eq!(ring.publish(at(0), &chat, None, head(1)), None);
        ring.attribute(at(0), signal(StreamSignal::AnswerDelta), &chat, None);
        assert_eq!(ring.screen.waiting, None);
        let level = |ring: &mut DiagnosticRing, ms, level| {
            ring.retune(at(ms), |ring| ring.set_level(Domain::Ui, level));
        };
        level(&mut ring, 1_000, BaseLevel::Warn);
        assert!(ring.publish(at(1_000), &chat, None, head(1)).is_some());
        level(&mut ring, 1_100, BaseLevel::Off);
        level(&mut ring, 9_000, BaseLevel::Warn);
        ring.check_screen(at(9_000));
        assert!(steps(&ring).is_empty());

        // The same if a trace just ran out.
        level(&mut ring, 9_000, BaseLevel::Off);
        ring.retune(at(9_000), |ring| {
            ring.enable_trace(Domain::Ui, at(9_000), at(100));
        });
        assert!(ring.publish(at(9_000), &chat, None, head(2)).is_some());
        ring.retune(at(20_000), |ring| {
            ring.enable_trace(Domain::Ui, at(20_000), at(100));
        });
        ring.check_screen(at(20_000));
        assert_eq!(steps(&ring), [(9_000, UiEvent::Applied)]);
    }

    #[test]
    fn a_hidden_app_or_a_lost_connection_is_no_frozen_screen() {
        let chat = SessionId::from_str("chat");
        let ended = StreamEvent::AttachmentEnded {
            attachment: AttachmentEpoch(7),
        };
        let mut ring = watched(&chat);
        ring.attribute(at(0), signal(StreamSignal::AnswerDelta), &chat, None);
        ring.show(None);
        ring.check_screen(at(10_000));
        ring.show(Some(chat.clone()));
        ring.attribute(at(10_000), signal(StreamSignal::AnswerDelta), &chat, None);
        ring.attribute(at(10_001), ended, &chat, None);
        ring.check_screen(at(20_000));
        assert!(steps(&ring).is_empty());
        // A frame which was asked for before is still due.
        assert!(ring.publish(at(20_000), &chat, None, head(1)).is_some());
        ring.attribute(at(20_001), ended, &chat, None);
        ring.check_screen(at(23_000));
        assert_eq!(steps(&ring).len(), 2);
    }

    #[test]
    fn an_attachment_names_its_turn_in_memory_only() -> Result<(), &'static str> {
        let chat = SessionId::from_str("secret-chat");
        let turn = TurnId::from_str("secret-turn");
        let log = DiagnosticLog::default();
        for domain in [Domain::Chat, Domain::Stream, Domain::Ui] {
            log.enable_trace(domain);
        }
        log.ui_shown(Some(chat.clone()));
        {
            let mut attachment = log
                .begin_attachment()
                .ok_or("no attachment")?
                .for_session(&chat);
            assert!(log.state().ring.screen.received);
            attachment.signal(StreamSignal::AnswerDelta);
            attachment.observe_turn(&TurnEvent::AssistantDelta {
                turn_id: turn.clone(),
                text: "secret-text".into(),
            });
            assert_eq!(attachment.turn.as_ref(), Some(&turn));
            let ticket = log
                .ui_published(&chat, Some(turn.clone()), head(1))
                .ok_or("no ticket")?;
            log.ui_rendered(ticket);
            attachment.observe_turn(&TurnEvent::TurnAborted { turn_id: turn });
            assert!(attachment.turn.is_none());
        }
        let text = log.snapshot().text;
        assert_eq!(text.matches("event=attached").count(), 1);
        assert_eq!(text.matches("event=attachment_ended").count(), 1);
        assert_eq!(text.matches("event=answer_delta").count(), 1);
        assert!(text.contains("domain=ui event=reducer_applied\n"));
        assert!(text.contains("domain=ui event=frame_rendered\n"));
        assert!(!text.contains("secret"));
        Ok(())
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;

    #[test]
    fn owner_keeps_state_isolated_and_exports_only_explicit_stage_facts() {
        let first = DiagnosticLog::default();
        let second = DiagnosticLog::default();
        first.set_level(Domain::Onion, BaseLevel::Info);
        first.set_level(Domain::Stream, BaseLevel::Info);

        let mut onion = first.begin_onion().expect("first onion attempt");
        onion.connected();
        onion.connected(); // Duplicate notification is not a second connection.
        {
            let _attachment = first.begin_attachment().expect("first attachment");
        }
        drop(onion);
        let snapshot = first.snapshot();
        assert_eq!(snapshot.retained, 5);
        assert_eq!(snapshot.dropped, 0);
        assert!(snapshot.text.contains("event=connecting connection=1\n"));
        assert_eq!(
            snapshot
                .text
                .matches("event=connected connection=1 ")
                .count(),
            1
        );
        assert!(snapshot.text.contains("event=disconnected connection=1\n"));
        assert!(snapshot.text.contains("event=attached attachment=2\n"));
        assert!(
            snapshot
                .text
                .contains("event=attachment_ended attachment=2\n")
        );
        assert!(!snapshot.text.contains("outcome="));

        assert_eq!(second.snapshot().retained, 0);
        first.clear();
        assert_eq!(first.snapshot().retained, 0);
        assert_eq!(first.level(Domain::Stream), Level::Info);
    }

    #[test]
    fn explicit_failed_and_cancelled_dials_are_distinct_and_terminal() {
        let log = DiagnosticLog::default();
        log.set_level(Domain::Onion, BaseLevel::Info);
        {
            let mut attempt = log.begin_onion().expect("first attempt");
            attempt.failed(OnionFailureStage::OnionStream, true);
            attempt.cancelled();
            attempt.connected();
        }
        {
            let mut attempt = log.begin_onion().expect("second attempt");
            attempt.cancelled();
            attempt.failed(OnionFailureStage::Unknown, false);
        }
        let snapshot = log.snapshot();
        assert_eq!(snapshot.retained, 4);
        assert!(snapshot.text.contains("event=failed connection=1"));
        assert!(snapshot.text.contains("stage=onion_stream retryable=true"));
        assert!(snapshot.text.contains("event=cancelled connection=2"));
        assert!(!snapshot.text.contains("event=disconnected"));
        assert!(!snapshot.text.contains("event=connected"));
    }

    #[test]
    fn cancelled_dial_is_not_a_disconnect_or_guessed_provider_stop() {
        let log = DiagnosticLog::default();
        log.set_level(Domain::Onion, BaseLevel::Info);
        {
            let _attempt = log.begin_onion().expect("first onion attempt");
        }
        let snapshot = log.snapshot();
        assert_eq!(snapshot.retained, 1);
        assert!(snapshot.text.contains("event=connecting "));
        assert!(!snapshot.text.contains("event=disconnected "));
        assert!(!snapshot.text.contains("outcome="));
    }

    #[test]
    fn explicit_trace_does_not_change_the_base_level() {
        let log = DiagnosticLog::default();
        assert_eq!(log.level(Domain::Chat), Level::Warn);
        log.enable_trace(Domain::Chat);
        assert_eq!(log.level(Domain::Chat), Level::Trace);
        assert_eq!(log.level(Domain::Onion), Level::Warn);
        log.set_level(Domain::Chat, BaseLevel::Warn);
        assert_eq!(log.level(Domain::Chat), Level::Warn);
    }
}
