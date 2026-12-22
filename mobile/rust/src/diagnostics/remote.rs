//! Grant-local, in-memory projection of recorder events. The projector starts
//! empty on each affirmative owner decision. It never reads serialized log
//! lines, turn aliases, text, byte counts, underlying cursors or earlier events.
//! A window for the display keeps the chat and turn of its events in memory.
//! Only a correlated capture gets an alias of them, computed on the answer. The
//! ids themselves never leave.
//! A person can ask for one frozen bundle of these events. It lives only in
//! memory, until its deadline or the end of the grant.
use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

use harw_protocol::endpoint::{
    BUNDLE_FORMAT, BundleCapture, BundleManifest, CaptureBudget, CapturePurpose, CaptureState,
    CorrelatedPage, CorrelationId, DiagnosticBundle, DiagnosticDestination, DiagnosticDomain,
    DiagnosticEvent as Event, DiagnosticEventV2 as EventV2, DiagnosticOperation as Op,
    DiagnosticResult as Reply, DiagnosticStage as Stage, EndpointDescriptor, EndpointKind,
    GrantTerms, LastProgress, MAX_BUNDLE_CAPTURES, MAX_LEASE_SECS, MAX_PAGE_EVENTS, Observed,
    SessionInspect, SessionOwner,
};
use harw_types::{ContentDigest, SessionId, TurnId};
use tokio_util::sync::CancellationToken;

use super::{
    DiagnosticEvent, DiagnosticLog, Domain, MAX_EVENTS, OnionEvent, StreamEvent, StreamSignal,
    UiEvent, milliseconds, standing::AccessKind,
};

const MAX_KEYS: usize = 16;
/// A standing window drops old keys, but may see more of them in ten minutes.
const MAX_STANDING_KEYS: usize = 64;
const LEASE: Duration = Duration::from_secs(MAX_LEASE_SECS as u64);
const MAX_CONCURRENT: usize = 4;
/// Unix milliseconds have this many digits until the year 2286. An event is
/// charged with them, because its wall time is known only with the answer.
const LONGEST_WALL_TIME: u64 = 9_999_999_999_999;

impl From<Domain> for DiagnosticDomain {
    fn from(value: Domain) -> Self {
        match value {
            Domain::Chat => Self::Chat,
            Domain::Stream => Self::Stream,
            Domain::Onion => Self::Onion,
            Domain::Ui => Self::Ui,
        }
    }
}

impl From<DiagnosticDomain> for Domain {
    fn from(value: DiagnosticDomain) -> Self {
        match value {
            DiagnosticDomain::Chat => Self::Chat,
            DiagnosticDomain::Stream => Self::Stream,
            DiagnosticDomain::Onion => Self::Onion,
            DiagnosticDomain::Ui => Self::Ui,
        }
    }
}

fn stage(event: DiagnosticEvent) -> Option<Stage> {
    Some(match event {
        // Chat progress comes from accepted live normal-session frames only.
        // They are no evidence of a provider request or of its first byte.
        DiagnosticEvent::Chat(_) | DiagnosticEvent::Stream(StreamEvent::ObservedTurnEnd { .. }) => {
            return None;
        }
        // Only the closed milestone of a provider summary leaves, never its
        // counters, turn alias or outcome.
        DiagnosticEvent::Stream(StreamEvent::Finished { .. }) => Stage::ProviderStreamFinished,
        DiagnosticEvent::Stream(StreamEvent::Attached { .. }) => Stage::Attached,
        DiagnosticEvent::Stream(StreamEvent::AttachmentEnded { .. }) => Stage::Detached,
        DiagnosticEvent::Stream(StreamEvent::Signal { signal, .. }) => match signal {
            StreamSignal::TurnStarted => Stage::TurnStarted,
            StreamSignal::TurnCompleted => Stage::TurnCompleted,
            StreamSignal::TurnAborted => Stage::TurnAborted,
            StreamSignal::TurnFailed => Stage::TurnFailed,
            StreamSignal::AnswerDelta => Stage::AnswerProgress,
            StreamSignal::ReasoningDelta => Stage::ReasoningProgress,
            StreamSignal::Reattach => Stage::Reattach,
            StreamSignal::Refresh => Stage::Refresh,
            StreamSignal::EndOfStream => Stage::EndOfStream,
            StreamSignal::ConnectionError => Stage::ConnectionError,
            StreamSignal::ProtocolError => Stage::ProtocolError,
            StreamSignal::Revoked => Stage::Revoked,
        },
        DiagnosticEvent::Onion(event) => match event {
            OnionEvent::Connecting { .. } => Stage::Connecting,
            OnionEvent::Connected { .. } => Stage::Connected,
            OnionEvent::Failed { .. } => Stage::ConnectionError,
            OnionEvent::Cancelled { .. } => Stage::Cancelled,
            OnionEvent::Disconnected { .. } => Stage::Disconnected,
        },
        DiagnosticEvent::Ui(event) => match event {
            UiEvent::Applied => Stage::ReducerApplied,
            UiEvent::Rendered => Stage::FrameRendered,
            UiEvent::Stalled { .. } => Stage::UiStalled,
        },
    })
}

/// Progress is part of the grant only while a capture runs. A stall is kept
/// without one, because a freeze starts before anyone looks.
fn needs_capture(stage: Stage) -> bool {
    stage.is_provider()
        || matches!(
            stage,
            Stage::AnswerProgress
                | Stage::ReasoningProgress
                | Stage::ReducerApplied
                | Stage::FrameRendered
        )
}

/// An event with what only a correlated capture may tell about it. The ids are
/// known in a window for the display only.
struct Recorded {
    event: Event,
    late_ms: Option<u64>,
    chat: Option<SessionId>,
    turn: Option<TurnId>,
}

impl Recorded {
    fn correlated(&self, epoch: u64, wall_time: Option<u64>, id: CorrelationId) -> EventV2 {
        EventV2 {
            source_epoch: epoch,
            sequence: self.event.sequence,
            elapsed_ms: self.event.elapsed_ms,
            wall_time,
            uncertainty_ms: self.late_ms,
            alias: self
                .chat
                .as_ref()
                .map(|chat| id.alias(chat, self.turn.as_ref())),
            stage: self.event.stage,
        }
    }
}

/// The latest step of one lane and when it was seen.
type Latest = Option<(Stage, Duration)>;

fn latest(lane: Latest, now: Duration) -> Observed<Stage> {
    lane.map_or(Observed::Unknown, |(value, at)| Observed::Known {
        value,
        age_ms: milliseconds(now.saturating_sub(at)),
    })
}

struct Lease {
    id: u64,
    duration: u16,
    after: u64,
    deadline: Duration,
    /// Set once by a stop or a reached limit. A later deadline changes nothing.
    ended: Option<CaptureState>,
    /// `None` if the viewer did not state it, and for subscriptions.
    purpose: Option<CapturePurpose>,
    /// As requested and what is left of it. Only captures have a budget.
    limits: CaptureBudget,
    left: CaptureBudget,
    /// Only for a correlated capture: the last event before it started.
    correlated: Option<u64>,
    /// Events recorded under this capture are `from < sequence <= until`.
    from: u64,
    until: u64,
}

impl Lease {
    fn new(now: Duration, id: u64, duration: u16, after: u64) -> Self {
        Self {
            id,
            duration,
            after,
            deadline: now.saturating_add(Duration::from_secs(u64::from(duration))),
            ended: None,
            purpose: None,
            limits: CaptureBudget::default(),
            left: CaptureBudget::default(),
            correlated: None,
            from: 0,
            until: 0,
        }
    }

    fn limited(mut self, purpose: Option<CapturePurpose>, limits: CaptureBudget) -> Self {
        self.purpose = purpose;
        self.limits = limits;
        self.left = limits;
        self
    }

    /// Whether the next event of this capture might not fit.
    fn exceeds(&self, budget: &CaptureBudget) -> bool {
        if self.correlated.is_some() {
            budget.spent_v2()
        } else {
            budget.spent()
        }
    }

    fn remaining(&self, now: Duration) -> u16 {
        if self.ended.is_some() {
            0
        } else {
            remaining(self.deadline, now)
        }
    }

    fn state(&self, now: Duration) -> CaptureState {
        match self.ended {
            Some(state) => state,
            None if self.remaining(now) == 0 => CaptureState::Expired,
            None => CaptureState::Active,
        }
    }

    fn end(&mut self, now: Duration, state: CaptureState) {
        if self.state(now) == CaptureState::Active {
            self.ended = Some(state);
        }
    }
}

fn remaining(until: Duration, now: Duration) -> u16 {
    let left = until.saturating_sub(now);
    u16::try_from(left.as_secs() + u64::from(left.subsec_nanos() != 0)).unwrap_or_default()
}

/// A known id is never restarted or extended, however it ended.
fn begin(rows: &mut Vec<Lease>, now: Duration, keys: usize, lease: Lease) -> Result<(), Reply> {
    if let Some(known) = rows.iter().find(|row| row.id == lease.id) {
        return if known.duration == lease.duration
            && known.after == lease.after
            && known.purpose == lease.purpose
            && known.limits == lease.limits
            && known.correlated.is_some() == lease.correlated.is_some()
        {
            Ok(())
        } else {
            Err(Reply::Conflict)
        };
    }
    if rows.len() >= keys
        || rows.iter().filter(|row| row.remaining(now) > 0).count() >= MAX_CONCURRENT
    {
        return Err(Reply::Busy);
    }
    rows.push(lease);
    Ok(())
}

/// The one bundle under review. It is no capture and records nothing.
struct Frozen {
    digest: ContentDigest,
    bundle: Box<DiagnosticBundle>,
    until: Duration,
}

impl Frozen {
    fn reply(&self) -> Reply {
        Reply::Bundle {
            digest: self.digest,
            bundle: self.bundle.clone(),
        }
    }
}

pub(super) struct Window {
    source: EndpointDescriptor,
    terms: GrantTerms,
    /// Whether the relay can parse the stages of v2. A v1 relay cannot.
    milestones: bool,
    origin: Duration,
    deadline: Duration,
    stop: CancellationToken,
    events: VecDeque<Recorded>,
    sequence: u64,
    dropped: u64,
    /// What all captures of this grant together may still record.
    budget: CaptureBudget,
    captures: Vec<Lease>,
    subscribers: Vec<Lease>,
    /// The device id of the viewer, for the access journal only.
    viewer: Option<String>,
    /// Belongs to a standing grant. Only such a window can be renewed.
    standing: bool,
    budget_since: Duration,
    /// The open chat and its latest steps. They are current even if the event
    /// itself was skipped, and only a window for the display knows them.
    shown: Option<SessionId>,
    last_ui: Latest,
    last_stream: Latest,
    frozen: Option<Frozen>,
    /// The wall clock at the current query, if it is readable.
    wall_ms: Option<u64>,
}

impl Window {
    fn new(
        source: EndpointDescriptor,
        terms: GrantTerms,
        milestones: bool,
        origin: Duration,
        stop: CancellationToken,
    ) -> Self {
        Self {
            deadline: origin.saturating_add(Duration::from_secs(u64::from(source.remaining_secs))),
            budget: CaptureBudget::new(terms.max_events, terms.max_bytes),
            source,
            terms,
            milestones,
            origin,
            stop,
            events: VecDeque::new(),
            sequence: 0,
            dropped: 0,
            captures: Vec::new(),
            subscribers: Vec::new(),
            viewer: None,
            standing: false,
            budget_since: origin,
            shown: None,
            last_ui: None,
            last_stream: None,
            frozen: None,
            wall_ms: None,
        }
    }

    fn keys(&self) -> usize {
        if self.standing {
            MAX_STANDING_KEYS
        } else {
            MAX_KEYS
        }
    }

    /// Extend the lease under a standing grant by one served poll. The limits
    /// of a grant then hold for each lease length instead of forever.
    fn renew(&mut self, now: Duration) -> bool {
        self.purge(now);
        if !self.standing || !self.live(now) {
            return false;
        }
        self.deadline = now.saturating_add(LEASE);
        let recent = |row: &Lease| now < row.deadline.saturating_add(LEASE);
        self.captures.retain(recent);
        self.subscribers.retain(recent);
        if now.saturating_sub(self.budget_since) >= LEASE
            && self.captures.iter().all(|row| row.remaining(now) == 0)
        {
            self.budget = CaptureBudget::new(self.terms.max_events, self.terms.max_bytes);
            self.budget_since = now;
        }
        true
    }

    fn live(&self, now: Duration) -> bool {
        now < self.deadline && !self.stop.is_cancelled()
    }

    /// Whether the owner named exactly this chat in the terms.
    fn inspects(&self, now: Duration, session: &SessionId) -> bool {
        let operation = Op::InspectV2 {
            session: session.clone(),
        };
        self.live(now)
            && self.terms.session.as_ref() == Some(session)
            && self.source.allows_under(&self.terms, &operation)
    }

    /// Drop the frozen bundle at its deadline or with the grant.
    fn purge(&mut self, now: Duration) {
        if !self.live(now)
            || self
                .frozen
                .as_ref()
                .is_some_and(|frozen| now >= frozen.until)
        {
            self.frozen = None;
        }
    }

    pub(super) fn tracing(&self, domain: Domain, now: Duration) -> bool {
        self.live(now)
            && self.source.domain == domain.into()
            && self.captures.iter().any(|lease| lease.remaining(now) > 0)
    }

    pub(super) fn shows_screen(&self, now: Duration) -> bool {
        self.live(now) && self.source.domain == DiagnosticDomain::Ui
    }

    /// Another chat is open. The latest steps belong to the one before.
    pub(super) fn show(&mut self, chat: Option<SessionId>) {
        self.shown = chat;
        self.last_ui = None;
        self.last_stream = None;
    }

    /// Random, because the revision is a nonce of the visit, and a visit has
    /// one window at most. A valid source never has 0.
    fn epoch(&self) -> u64 {
        self.source.target.grant_revision
    }

    /// An event counts once for the grant and once for each running capture.
    /// False if no capture was running.
    fn charge(&mut self, now: Duration, recorded: &Recorded) -> bool {
        if !self.captures.iter().any(|lease| lease.remaining(now) > 0) {
            return false;
        }
        let epoch = self.epoch();
        let longer = |id| recorded.correlated(epoch, Some(LONGEST_WALL_TIME), id);
        // The longer form counts for the grant as soon as one capture gets it.
        let id = self
            .captures
            .iter()
            .filter(|lease| lease.remaining(now) > 0 && lease.correlated.is_some())
            .find_map(|lease| CorrelationId::new(lease.id));
        match id {
            Some(id) => self.budget.charge(&longer(id)),
            None => self.budget.charge(&recorded.event),
        }
        for lease in &mut self.captures {
            if lease.remaining(now) > 0 {
                // Also the event which exhausts this capture belongs to it.
                lease.until = recorded.event.sequence;
                match lease.correlated.and(CorrelationId::new(lease.id)) {
                    Some(id) => lease.left.charge(&longer(id)),
                    None => lease.left.charge(&recorded.event),
                }
                if lease.exceeds(&self.budget) || lease.exceeds(&lease.left) {
                    lease.end(now, CaptureState::Exhausted);
                }
            }
        }
        true
    }

    /// A window for the display takes nothing here. It gets the events of the
    /// open chat with [`Self::reveal`], each of them once.
    pub(super) fn record(&mut self, now: Duration, event: DiagnosticEvent) {
        if !self.live(now)
            || self.source.domain == DiagnosticDomain::Ui
            || self.source.domain != event.domain().into()
        {
            return;
        }
        if let Some(stage) = stage(event) {
            self.keep(now, stage, None, None, None);
        }
    }

    /// Remember the latest step of the display or of the stream that feeds it.
    pub(super) fn mark(&mut self, now: Duration, event: DiagnosticEvent) {
        if !self.shows_screen(now) {
            return;
        }
        if let Some(stage) = stage(event) {
            let lane = if stage.is_ui() {
                &mut self.last_ui
            } else {
                &mut self.last_stream
            };
            *lane = Some((stage, now));
        }
    }

    /// An event of the open chat. The caller has compared the chat.
    pub(super) fn reveal(
        &mut self,
        now: Duration,
        event: DiagnosticEvent,
        late_ms: Option<u64>,
        chat: &SessionId,
        turn: Option<&TurnId>,
    ) {
        if !self.shows_screen(now) {
            return;
        }
        self.mark(now, event);
        if let Some(stage) = stage(event) {
            self.keep(now, stage, late_ms, Some(chat.clone()), turn.cloned());
        }
    }

    fn keep(
        &mut self,
        now: Duration,
        stage: Stage,
        late_ms: Option<u64>,
        chat: Option<SessionId>,
        turn: Option<TurnId>,
    ) {
        if stage.requires_v2() && !self.milestones {
            return;
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.stop.cancel();
            return;
        };
        let recorded = Recorded {
            event: Event {
                sequence,
                elapsed_ms: milliseconds(now.saturating_sub(self.origin)),
                stage,
            },
            late_ms,
            chat,
            turn,
        };
        // A locally enabled trace also delivers progress, which includes the
        // provider milestones. Without a running capture it is not part of the
        // grant.
        if !self.charge(now, &recorded) && needs_capture(stage) {
            return;
        }
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.sequence = sequence;
        self.events.push_back(recorded);
    }

    pub(super) fn clear(&mut self) {
        self.dropped = self.dropped.saturating_add(self.events.len() as u64);
        self.events.clear();
        self.last_ui = None;
        self.last_stream = None;
        self.frozen = None;
    }

    /// The first retained event, or the next one if none is retained.
    fn oldest(&self) -> u64 {
        self.events.front().map_or_else(
            || self.sequence.saturating_add(1),
            |recorded| recorded.event.sequence,
        )
    }

    fn page(&self, after: u64, remaining_secs: Option<u16>) -> Reply {
        let gap = after > self.sequence || after.saturating_add(1) < self.oldest();
        let events: Vec<_> = self
            .events
            .iter()
            .map(|recorded| recorded.event)
            .filter(|event| event.sequence > after)
            .take(MAX_PAGE_EVENTS)
            .collect();
        let cursor = events.last().map_or(self.sequence, |event| event.sequence);
        Reply::Events {
            cursor,
            dropped: self.dropped,
            gap,
            remaining_secs,
            events,
        }
    }

    /// Only events after `first`, the last one before the capture. The time
    /// before is described by the latest steps and their age, nothing else.
    fn correlated(&self, now: Duration, id: CorrelationId, after: u64) -> Reply {
        let Some((lease, first)) = self
            .captures
            .iter()
            .find(|row| row.id == id.get())
            .and_then(|row| row.correlated.map(|first| (row, first)))
        else {
            return Reply::Unavailable;
        };
        let state = lease.state(now);
        let remaining_secs = lease.remaining(now);
        if state != CaptureState::Active {
            return Reply::Capture {
                id: lease.id,
                state,
                remaining_secs,
            };
        }
        let from = after.max(first);
        // A cursor from another recording is a gap. It names no event here.
        let (gap, events) = if after > self.sequence {
            (true, Vec::new())
        } else {
            let events: Vec<_> = self
                .events
                .iter()
                .filter(|recorded| recorded.event.sequence > from)
                .take(MAX_PAGE_EVENTS)
                .map(|recorded| recorded.correlated(self.epoch(), None, id))
                .collect();
            (from.saturating_add(1) < self.oldest(), events)
        };
        Reply::Correlated {
            page: Box::new(CorrelatedPage {
                id,
                source_epoch: self.epoch(),
                elapsed_ms: milliseconds(now.saturating_sub(self.origin)),
                session: self.shown.as_ref().map(|chat| id.alias(chat, None)),
                last: LastProgress {
                    ui: latest(self.last_ui, now),
                    stream: latest(self.last_stream, now),
                    server: Observed::Unknown,
                },
                cursor: events.last().map_or(self.sequence, |event| event.sequence),
                gap,
                remaining_secs,
                events,
            }),
        }
    }

    fn active(&self, now: Duration) -> (u8, u8) {
        let count = |rows: &[Lease]| {
            u8::try_from(rows.iter().filter(|row| row.remaining(now) > 0).count())
                .unwrap_or_default()
        };
        (count(&self.captures), count(&self.subscribers))
    }

    /// Distinct and sorted. `None` stands for an unstated purpose.
    fn purposes(&self, now: Duration) -> Vec<Option<CapturePurpose>> {
        self.captures
            .iter()
            .filter(|row| row.remaining(now) > 0)
            .map(|row| row.purpose)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn stop_captures(&mut self, now: Duration) {
        for lease in &mut self.captures {
            lease.end(now, CaptureState::Stopped);
        }
    }

    fn start_capture(&mut self, now: Duration, mut lease: Lease) -> Reply {
        let id = lease.id;
        if lease.duration > remaining(self.deadline, now)
            && !self.captures.iter().any(|row| row.id == id)
        {
            return Reply::Unavailable;
        }
        if lease.exceeds(&self.budget) || lease.exceeds(&lease.left) {
            lease.end(now, CaptureState::Exhausted);
        }
        lease.from = self.sequence;
        lease.until = self.sequence;
        let keys = self.keys();
        if let Err(failure) = begin(&mut self.captures, now, keys, lease) {
            return failure;
        }
        self.capture(now, id, false)
    }

    fn capture(&mut self, now: Duration, id: u64, stop: bool) -> Reply {
        let Some(row) = self.captures.iter_mut().find(|row| row.id == id) else {
            return Reply::Unavailable;
        };
        if stop {
            row.end(now, CaptureState::Stopped);
        }
        Reply::Capture {
            id,
            state: row.state(now),
            remaining_secs: row.remaining(now),
        }
    }

    /// Without ids, everything readable now and the latest captures. An
    /// unknown id freezes nothing.
    fn freeze(
        &self,
        now: Duration,
        ids: &[u64],
        destination: DiagnosticDestination,
        retention_secs: u16,
    ) -> Option<Frozen> {
        if retention_secs > remaining(self.deadline, now) {
            return None;
        }
        let leases: Vec<&Lease> = if ids.is_empty() {
            let older = self.captures.len().saturating_sub(MAX_BUNDLE_CAPTURES);
            self.captures.iter().skip(older).collect()
        } else {
            ids.iter()
                .map(|id| self.captures.iter().find(|lease| lease.id == *id))
                .collect::<Option<_>>()?
        };
        let events = self
            .events
            .iter()
            .map(|recorded| recorded.event)
            .filter(|event| {
                ids.is_empty()
                    || leases
                        .iter()
                        .any(|lease| event.sequence > lease.from && event.sequence <= lease.until)
            })
            .collect();
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Android,
            domain: self.source.domain,
            runtime_epoch: self.source.target.runtime_epoch,
            grant_revision: self.source.target.grant_revision,
            created_at: self.wall_ms.filter(|at| *at != 0),
            elapsed_ms: milliseconds(now.saturating_sub(self.origin)),
            destination,
            retention_secs,
            captures: leases
                .iter()
                .map(|lease| BundleCapture {
                    purpose: lease.purpose,
                    state: lease.state(now),
                    after: lease.from,
                    until: lease.until,
                    complete: false,
                })
                .collect(),
            dropped: self.dropped,
            omitted: 0,
            gap: false,
        };
        // A phone never observes a session of the server.
        let bundle = DiagnosticBundle::fit(manifest, None, events)?;
        Some(Frozen {
            digest: bundle.digest()?,
            bundle: Box::new(bundle),
            until: now.saturating_add(Duration::from_secs(u64::from(retention_secs))),
        })
    }

    fn query(&mut self, now: Duration, operation: Op) -> Reply {
        self.purge(now);
        if !self.live(now) || !self.source.allows_under(&self.terms, &operation) {
            return Reply::Unavailable;
        }
        match operation {
            Op::Status => {
                let (active_captures, subscriptions) = self.active(now);
                let elapsed = milliseconds(now.saturating_sub(self.origin));
                let last_event_age_ms = self
                    .events
                    .back()
                    .map(|recorded| elapsed.saturating_sub(recorded.event.elapsed_ms));
                Reply::Status {
                    last_event_age_ms,
                    active_captures,
                    subscriptions,
                }
            }
            Op::Snapshot { after } => self.page(after, None),
            Op::Subscribe {
                id,
                after,
                duration_secs,
            } => {
                if duration_secs > remaining(self.deadline, now)
                    && !self.subscribers.iter().any(|row| row.id == id)
                {
                    return Reply::Unavailable;
                }
                let lease = Lease::new(now, id, duration_secs, after);
                let keys = self.keys();
                if let Err(failure) = begin(&mut self.subscribers, now, keys, lease) {
                    return failure;
                }
                self.query(now, Op::Next { id, after })
            }
            Op::Next { id, after } => {
                let Some(row) = self.subscribers.iter().find(|row| row.id == id) else {
                    return Reply::Unavailable;
                };
                let left = row.remaining(now).min(remaining(self.deadline, now));
                if left == 0 {
                    return Reply::Unavailable;
                }
                self.page(after, Some(left))
            }
            Op::Unsubscribe { id } => {
                let Some(row) = self.subscribers.iter_mut().find(|row| row.id == id) else {
                    return Reply::Unavailable;
                };
                row.end(now, CaptureState::Stopped);
                Reply::Unsubscribed { id }
            }
            Op::StartCapture { id, duration_secs } => {
                let limits = CaptureBudget::new(self.terms.max_events, self.terms.max_bytes);
                let lease = Lease::new(now, id, duration_secs, 0).limited(None, limits);
                self.start_capture(now, lease)
            }
            Op::StartCaptureV2 {
                id,
                purpose,
                duration_secs,
                max_events,
                max_bytes,
            } => {
                let limits = CaptureBudget::new(max_events, max_bytes);
                let lease = Lease::new(now, id, duration_secs, 0).limited(Some(purpose), limits);
                self.start_capture(now, lease)
            }
            Op::StartCorrelated {
                id,
                purpose,
                duration_secs,
                max_events,
                max_bytes,
            } => {
                let limits = CaptureBudget::new(max_events, max_bytes);
                let mut lease =
                    Lease::new(now, id.get(), duration_secs, 0).limited(Some(purpose), limits);
                lease.correlated = Some(self.sequence);
                self.start_capture(now, lease)
            }
            Op::ReadCorrelated { id, after } => self.correlated(now, id, after),
            Op::StopCapture { id } => self.capture(now, id, true),
            Op::CaptureStatus { id } => self.capture(now, id, false),
            Op::BundlePreview {
                captures,
                destination,
                retention_secs,
            } => {
                // A failed preview leaves no older bundle behind.
                self.frozen = None;
                self.frozen = self.freeze(now, &captures, destination, retention_secs);
                self.frozen
                    .as_ref()
                    .map_or(Reply::Unavailable, Frozen::reply)
            }
            // Exactly the bundle which was reviewed, as often as it is asked for.
            Op::BundleExport { digest } => self
                .frozen
                .as_ref()
                .filter(|frozen| frozen.digest == digest)
                .map_or(Reply::Unavailable, Frozen::reply),
            // The log knows no session, see `DiagnosticLog::remote_inspect`.
            Op::Inspect { .. } | Op::InspectV2 { .. } | Op::Capabilities => Reply::Unavailable,
        }
    }
}

/// Place the events of a page on the wall clock of this phone. Without one
/// their time stays unknown.
fn date(page: &mut CorrelatedPage, at_ms: Option<u64>) {
    for event in &mut page.events {
        let age = page.elapsed_ms.saturating_sub(event.elapsed_ms);
        event.wall_time = at_ms.and_then(|at| at.checked_sub(age));
    }
}

impl DiagnosticLog {
    pub(crate) fn remote_start(
        &self,
        source: EndpointDescriptor,
        terms: GrantTerms,
        milestones: bool,
        stop: CancellationToken,
        viewer: String,
        standing: bool,
    ) -> bool {
        let mut state = self.state();
        let now = self.origin.elapsed();
        if source.kind != EndpointKind::Android
            || !source.valid()
            || !terms.valid()
            || source.allow_capture != terms.rights.capture
            // An older relay would lose the share with the first such stage.
            || (source.domain == DiagnosticDomain::Ui && !milestones)
            || stop.is_cancelled()
            || state
                .ring
                .remote
                .as_ref()
                .is_some_and(|window| window.live(now))
        {
            return false;
        }
        let mut window = Window::new(source, terms, milestones, now, stop);
        window.viewer = Some(viewer);
        window.standing = standing;
        window.show(state.ring.screen.chat.clone());
        state.ring.retune(now, |ring| ring.remote = Some(window));
        true
    }

    /// Whether any share of this phone is live.
    pub(crate) fn remote_sharing(&self) -> bool {
        let state = self.state();
        let now = self.origin.elapsed();
        state
            .ring
            .remote
            .as_ref()
            .is_some_and(|window| window.live(now))
    }

    /// False if the window is gone, over or not part of a standing grant.
    pub(crate) fn remote_renew(&self, revision: u64) -> bool {
        let mut state = self.state();
        let now = self.origin.elapsed();
        state
            .ring
            .remote
            .as_mut()
            .filter(|window| window.source.target.grant_revision == revision)
            .is_some_and(|window| window.renew(now))
    }

    pub(crate) fn remote_stop(&self, revision: u64) {
        let mut state = self.state();
        if let Some(window) = state
            .ring
            .remote
            .take_if(|window| window.source.target.grant_revision == revision)
        {
            window.stop.cancel();
        }
    }

    /// End running captures only. Subscriptions and the share stay.
    pub(crate) fn remote_stop_captures(&self, revision: u64) {
        let mut state = self.state();
        let now = self.origin.elapsed();
        if let Some(window) = state
            .ring
            .remote
            .as_mut()
            .filter(|window| window.source.target.grant_revision == revision)
        {
            window.stop_captures(now);
        }
    }

    /// `at_ms` is the wall clock for the access journal, for a compared page
    /// and for a bundle, if it is readable.
    pub(crate) fn remote_query(&self, revision: u64, operation: Op, at_ms: Option<u64>) -> Reply {
        let mut state = self.state();
        let now = self.origin.elapsed();
        // The answer includes a freeze which the blocked display cannot report.
        state.ring.check_screen(now);
        let Some(window) = state
            .ring
            .remote
            .as_mut()
            .filter(|window| window.source.target.grant_revision == revision)
        else {
            return Reply::Unavailable;
        };
        let access = AccessKind::of(&operation).zip(window.viewer.clone());
        window.wall_ms = at_ms;
        let mut reply = window.query(now, operation);
        if let Reply::Correlated { page } = &mut reply {
            date(page, at_ms);
        }
        if let Some((kind, viewer)) = access
            && !matches!(reply, Reply::Unavailable | Reply::Busy | Reply::Conflict)
        {
            self.note_access(&mut state.journal, viewer, kind, at_ms);
        }
        reply
    }

    /// Whether the live share of this revision covers this exact session.
    pub(crate) fn remote_inspects(&self, revision: u64, session: &SessionId) -> bool {
        let state = self.state();
        let now = self.origin.elapsed();
        state.ring.remote.as_ref().is_some_and(|window| {
            window.source.target.grant_revision == revision && window.inspects(now, session)
        })
    }

    /// The one inspection a share may answer. The caller has just read the
    /// sample, and nothing of this log is part of it.
    pub(crate) fn remote_inspect(
        &self,
        revision: u64,
        session: &SessionId,
        sample: Option<(SessionInspect, Option<u64>)>,
        at_ms: Option<u64>,
    ) -> Reply {
        let mut state = self.state();
        let now = self.origin.elapsed();
        let Some(window) = state.ring.remote.as_ref().filter(|window| {
            window.source.target.grant_revision == revision && window.inspects(now, session)
        }) else {
            return Reply::Unavailable;
        };
        let viewer = window.viewer.clone();
        let Some((inspect, last_event_age_ms)) = sample.filter(|(inspect, _)| {
            inspect.valid() && inspect.session == *session && inspect.owner == SessionOwner::Device
        }) else {
            return Reply::Unavailable;
        };
        if let Some(viewer) = viewer {
            self.note_access(&mut state.journal, viewer, AccessKind::Status, at_ms);
        }
        Reply::InspectionV2 {
            last_event_age_ms,
            inspect: Box::new(inspect),
        }
    }

    /// Remaining seconds, captures, subscriptions and the capture purposes.
    /// The app asks every second while it shares, so an expired bundle does
    /// not stay in memory until the next query.
    pub(crate) fn remote_activity(
        &self,
        revision: u64,
    ) -> Option<(u16, u8, u8, Vec<Option<CapturePurpose>>)> {
        let mut state = self.state();
        let now = self.origin.elapsed();
        let window = state
            .ring
            .remote
            .as_mut()
            .filter(|window| window.source.target.grant_revision == revision)?;
        window.purge(now);
        if !window.live(now) {
            return None;
        }
        let (captures, subscriptions) = window.active(now);
        Some((
            remaining(window.deadline, now),
            captures,
            subscriptions,
            window.purposes(now),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        AttachmentEpoch, BaseLevel, DiagnosticRing, Level, ProviderOutcome, STALL, Severity,
        TurnAlias,
    };
    use super::*;
    use crate::SessionCursor;
    use harw_protocol::endpoint::{
        EndpointRef, MAX_CAPTURE_BYTES, MAX_CAPTURE_EVENTS, MAX_EVENT_V2_BYTES,
    };

    fn fixture(allow_capture: bool) -> Result<Window, Box<dyn std::error::Error>> {
        let descriptor = EndpointDescriptor {
            target: EndpointRef {
                node: harw_types::NodeId::try_from_str("phone")?,
                runtime_epoch: 1,
                grant_revision: 2,
                route_epoch: 3,
            },
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            remaining_secs: 600,
            allow_capture,
        };
        Ok(Window::new(
            descriptor,
            GrantTerms::legacy(allow_capture),
            true,
            Duration::ZERO,
            CancellationToken::new(),
        ))
    }

    fn signal(signal: StreamSignal) -> DiagnosticEvent {
        DiagnosticEvent::Stream(StreamEvent::Signal {
            attachment: AttachmentEpoch(7),
            signal,
        })
    }

    fn finished(outcome: ProviderOutcome) -> DiagnosticEvent {
        DiagnosticEvent::Stream(StreamEvent::Finished {
            turn: TurnAlias::from_counter(987_651),
            attempt: 987_652,
            outcome,
            accepted: 987_653,
            replayed: 987_654,
            retained_visible_bytes: 987_655,
            durable_visible_bytes: Some(987_656),
            live_tail_capped: true,
        })
    }

    fn limited(id: u64, purpose: CapturePurpose, max_events: u16) -> Op {
        Op::StartCaptureV2 {
            id,
            purpose,
            duration_secs: 60,
            max_events,
            max_bytes: MAX_CAPTURE_BYTES,
        }
    }

    fn state(reply: Reply) -> Option<CaptureState> {
        match reply {
            Reply::Capture { state, .. } => Some(state),
            _ => None,
        }
    }

    #[test]
    fn an_exhausted_capture_stays_exhausted_and_leaks_no_later_progress()
    -> Result<(), Box<dyn std::error::Error>> {
        use CapturePurpose::{Slow, Stalled};
        let mut window = fixture(true)?;
        let now = Duration::from_secs(1);
        window.record(now, signal(StreamSignal::AnswerDelta));
        assert!(window.events.is_empty() && window.sequence == 0);
        window.query(now, limited(1, Slow, 1));
        window.query(now, limited(2, Stalled, 2));
        assert_eq!(window.purposes(now), [Some(Stalled), Some(Slow)]);
        for other in [limited(1, Stalled, 1), limited(1, Slow, 2)] {
            assert_eq!(window.query(now, other), Reply::Conflict);
        }
        window.record(now, signal(StreamSignal::AnswerDelta));
        assert_eq!(window.active(now), (1, 0));
        assert_eq!(window.purposes(now), [Some(Stalled)]);
        window.record(now, signal(StreamSignal::ReasoningDelta));
        assert_eq!(window.sequence, 2);
        window.record(now, signal(StreamSignal::ReasoningDelta));
        assert_eq!(window.sequence, 2);
        window.record(now, signal(StreamSignal::TurnCompleted));
        assert_eq!(window.sequence, 3);
        assert!(!window.tracing(Domain::Stream, now));
        for time in [now, Duration::from_secs(300)] {
            for operation in [
                limited(1, Slow, 1),
                Op::CaptureStatus { id: 2 },
                Op::StopCapture { id: 2 },
            ] {
                assert_eq!(
                    state(window.query(time, operation)),
                    Some(CaptureState::Exhausted)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_provider_milestone_needs_a_capture_and_leaves_without_its_counters()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        let now = Duration::from_secs(1);
        window.record(now, finished(ProviderOutcome::Completed));
        assert!(window.events.is_empty() && window.sequence == 0);
        window.query(now, limited(1, CapturePurpose::Slow, 5));
        window.record(now, finished(ProviderOutcome::Failed));
        let page = window.query(now, Op::Snapshot { after: 0 });
        let text = serde_json::to_string(&page)?;
        assert!(!text.contains("98765") && !text.contains("failed"));
        let Reply::Events { events, .. } = page else {
            return Err("page missing".into());
        };
        assert_eq!(
            events,
            [Event {
                sequence: 1,
                elapsed_ms: 1_000,
                stage: Stage::ProviderStreamFinished,
            }]
        );
        Ok(())
    }

    #[test]
    fn a_v1_relay_never_receives_a_provider_milestone() -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        window.milestones = false;
        let now = Duration::from_secs(1);
        window.query(now, limited(1, CapturePurpose::Slow, 1));
        window.record(now, finished(ProviderOutcome::Completed));
        assert!(window.events.is_empty() && window.sequence == 0);
        // It is not charged either, so the next event is still recorded.
        assert_eq!(
            state(window.query(now, Op::CaptureStatus { id: 1 })),
            Some(CaptureState::Active)
        );
        window.record(now, signal(StreamSignal::AnswerDelta));
        assert_eq!(window.sequence, 1);
        Ok(())
    }

    #[test]
    fn a_phone_window_answers_no_inspection() -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        let session = harw_types::SessionId::try_from_str("session")?;
        for operation in [
            Op::Inspect {
                session: session.clone(),
            },
            Op::InspectV2 { session },
        ] {
            assert_eq!(window.query(Duration::ZERO, operation), Reply::Unavailable);
        }
        Ok(())
    }

    fn inspected(
        session: &SessionId,
        owner: SessionOwner,
    ) -> Option<(SessionInspect, Option<u64>)> {
        let inspect = SessionInspect {
            session: session.clone(),
            owner,
            observed_at: 1,
            attached: Observed::Unknown,
            state: Observed::Unknown,
            stage: Observed::Unknown,
            approval: Observed::Unknown,
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        };
        Some((inspect, Some(5)))
    }

    #[test]
    fn a_share_answers_for_its_one_named_session() -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::try_from_str("session")?;
        let other = SessionId::try_from_str("other")?;
        let device = |id| inspected(id, SessionOwner::Device);
        for named in [false, true] {
            let log = DiagnosticLog::default();
            let mut window = fixture(false)?;
            window.terms.session = named.then(|| session.clone());
            let stop = CancellationToken::new();
            assert!(!log.remote_inspects(2, &session));
            assert!(log.remote_start(
                window.source,
                window.terms,
                true,
                stop.clone(),
                "laptop".into(),
                false,
            ));
            assert_eq!(log.remote_inspects(2, &session), named);
            assert!(!log.remote_inspects(2, &other) && !log.remote_inspects(3, &session));

            let refused = [
                (2, &other, device(&other)),
                (3, &session, device(&session)),
                (2, &session, None),
                (2, &session, device(&other)),
                (2, &session, inspected(&session, SessionOwner::Server)),
            ];
            for (revision, id, sample) in refused {
                let reply = log.remote_inspect(revision, id, sample, Some(1_000));
                assert_eq!(reply, Reply::Unavailable);
            }
            assert!(log.accesses().0.is_empty());

            let reply = log.remote_inspect(2, &session, device(&session), Some(1_000));
            let rows = log.accesses().0;
            if named {
                let (inspect, last_event_age_ms) = device(&session).ok_or("sample")?;
                assert_eq!(
                    reply,
                    Reply::InspectionV2 {
                        last_event_age_ms,
                        inspect: Box::new(inspect),
                    }
                );
                assert_eq!(rows.len(), 1);
                assert_eq!((rows[0].kind, rows[0].count), (AccessKind::Status, 1));
                assert_eq!(rows[0].viewer, "laptop");
            } else {
                assert_eq!(reply, Reply::Unavailable);
                assert!(rows.is_empty());
            }
            // The log itself still answers no inspection.
            let direct = Op::InspectV2 {
                session: session.clone(),
            };
            assert_eq!(log.remote_query(2, direct, None), Reply::Unavailable);

            stop.cancel();
            assert!(!log.remote_inspects(2, &session));
            let late = log.remote_inspect(2, &session, device(&session), Some(1_000));
            assert_eq!(late, Reply::Unavailable);
        }

        let mut window = fixture(false)?;
        window.terms.session = Some(session.clone());
        assert!(window.inspects(Duration::from_secs(599), &session));
        assert!(!window.inspects(Duration::from_secs(600), &session));
        Ok(())
    }

    #[test]
    fn a_denied_subscription_is_unavailable_and_reading_stays_possible()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(false)?;
        window.terms.rights.subscribe = false;
        let now = Duration::ZERO;
        assert_eq!(
            window.query(
                now,
                Op::Subscribe {
                    id: 1,
                    after: 0,
                    duration_secs: 5
                }
            ),
            Reply::Unavailable
        );
        assert!(window.subscribers.is_empty());
        assert!(matches!(
            window.query(now, Op::Snapshot { after: 0 }),
            Reply::Events { .. }
        ));
        assert_eq!(
            window.query(now, limited(1, CapturePurpose::Other, 1)),
            Reply::Unavailable
        );
        Ok(())
    }

    #[test]
    fn a_local_stop_ends_captures_and_keeps_subscriptions() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut window = fixture(true)?;
        let now = Duration::ZERO;
        window.query(
            now,
            Op::Subscribe {
                id: 1,
                after: 0,
                duration_secs: 60,
            },
        );
        window.query(now, limited(1, CapturePurpose::Connection, 5));
        assert_eq!(window.active(now), (1, 1));
        window.stop_captures(now);
        assert_eq!(window.active(now), (0, 1));
        assert!(window.purposes(now).is_empty());
        assert_eq!(
            state(window.query(now, limited(1, CapturePurpose::Connection, 5))),
            Some(CaptureState::Stopped)
        );
        assert!(window.live(now));
        Ok(())
    }

    #[test]
    fn subscriptions_do_not_record_or_elevate_and_trace_leases_restore_the_local_baseline()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ring = DiagnosticRing::default();
        ring.set_level(Domain::Stream, BaseLevel::Error);
        ring.set_level(Domain::Chat, BaseLevel::Off);
        let mut window = fixture(true)?;
        let zero = Duration::ZERO;
        assert!(matches!(
            window.query(
                zero,
                Op::Subscribe {
                    id: 1,
                    after: 0,
                    duration_secs: 90
                }
            ),
            Reply::Events { .. }
        ));
        assert!(!window.tracing(Domain::Stream, zero));
        let start = |id, duration_secs| Op::StartCapture { id, duration_secs };
        assert!(matches!(
            window.query(zero, start(1, 60)),
            Reply::Capture {
                state: CaptureState::Active,
                ..
            }
        ));
        assert!(matches!(
            window.query(Duration::from_secs(30), start(1, 60)),
            Reply::Capture {
                remaining_secs: 30,
                ..
            }
        ));
        assert_eq!(window.query(zero, start(1, 61)), Reply::Conflict);
        assert!(matches!(
            window.query(zero, start(2, 120)),
            Reply::Capture { .. }
        ));
        assert_eq!(
            window.query(zero, Op::Unsubscribe { id: 1 }),
            Reply::Unsubscribed { id: 1 }
        );
        assert!(matches!(
            window.query(zero, Op::StopCapture { id: 1 }),
            Reply::Capture {
                state: CaptureState::Stopped,
                ..
            }
        ));
        assert!(matches!(
            window.query(zero, start(1, 60)),
            Reply::Capture {
                state: CaptureState::Stopped,
                ..
            }
        ));
        ring.remote = Some(window);
        assert_eq!(
            ring.level(Domain::Stream, Duration::from_secs(60)),
            Level::Trace
        );
        assert_eq!(
            ring.level(Domain::Chat, Duration::from_secs(60)),
            Level::Off
        );
        assert_eq!(
            ring.level(Domain::Stream, Duration::from_secs(120)),
            Level::Error
        );
        Ok(())
    }

    #[test]
    fn independent_grant_cursors_redact_aliases_and_report_loss_without_breaking_local_collection()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ring = DiagnosticRing::default();
        ring.set_level(Domain::Stream, BaseLevel::Debug);
        let event = DiagnosticEvent::Stream(StreamEvent::Attached {
            attachment: AttachmentEpoch(999_999),
        });
        let time = Duration::from_secs(1);
        ring.record(time, Severity::Info, event);
        let mut window = fixture(false)?;
        let stop = window.stop.clone();
        assert_eq!(
            window.query(
                time,
                Op::StartCapture {
                    id: 1,
                    duration_secs: 10
                }
            ),
            Reply::Unavailable
        );
        assert!(matches!(
            window.query(time, Op::Snapshot { after: 0 }),
            Reply::Events { cursor: 0, .. }
        ));
        for id in [1, 2] {
            window.query(
                time,
                Op::Subscribe {
                    id,
                    after: 0,
                    duration_secs: 90,
                },
            );
        }
        ring.remote = Some(window);
        for _ in 0..MAX_EVENTS + 1 {
            ring.record(time, Severity::Info, event);
        }
        let window = ring.remote.as_mut().ok_or("projection missing")?;
        let first = window.query(time, Op::Next { id: 1, after: 0 });
        assert!(matches!(
            first,
            Reply::Events {
                gap: true,
                dropped: 1,
                cursor: 25,
                ..
            }
        ));
        assert!(!serde_json::to_string(&first)?.contains("999999"));
        assert!(ring.export_text().contains("999999"));
        let window = ring.remote.as_mut().ok_or("projection missing")?;
        window.query(time, Op::Unsubscribe { id: 1 });
        assert_eq!(
            window.query(time, Op::Next { id: 1, after: 0 }),
            Reply::Unavailable
        );
        assert_eq!(window.query(time, Op::Next { id: 2, after: 0 }), first);
        window.clear();
        assert!(
            matches!(window.query(time,Op::Next{id:2,after:25}),Reply::Events{gap:true,events,..} if events.is_empty())
        );
        stop.cancel();
        assert_eq!(window.query(time, Op::Status), Reply::Unavailable);
        assert_eq!(ring.level(Domain::Stream, time), Level::Debug);
        Ok(())
    }

    #[test]
    fn event_budget_stop_and_process_restart_never_replay_the_old_window()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        let now = Duration::from_secs(2);
        let op = Op::StartCapture {
            id: 3,
            duration_secs: 180,
        };
        window.query(now, op.clone());
        for _ in 0..MAX_CAPTURE_EVENTS {
            window.record(now, signal(StreamSignal::AnswerDelta));
        }
        assert!(!window.tracing(Domain::Stream, now));
        assert!(matches!(
            window.query(now, op),
            Reply::Capture {
                state: CaptureState::Exhausted,
                ..
            }
        ));
        // The budget covers the whole grant, so a new capture gets nothing.
        assert_eq!(
            state(window.query(now, limited(4, CapturePurpose::Other, 1))),
            Some(CaptureState::Exhausted)
        );
        assert_eq!(
            window.query(Duration::from_secs(600), Op::Status),
            Reply::Unavailable
        );
        let mut replacement = fixture(true)?;
        assert_eq!(
            replacement.query(now, Op::CaptureStatus { id: 3 }),
            Reply::Unavailable
        );
        assert!(matches!(
            replacement.query(now, Op::Snapshot { after: 24 }),
            Reply::Events {
                gap: true,
                cursor: 0,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn only_a_live_standing_window_is_renewed() -> Result<(), Box<dyn std::error::Error>> {
        let second = Duration::from_secs(1);
        let mut timed = fixture(true)?;
        assert!(!timed.renew(second));
        assert!(!timed.live(LEASE));
        let mut window = fixture(true)?;
        window.standing = true;
        assert!(window.renew(LEASE - second));
        assert!(window.live(LEASE * 2 - second * 2));
        // A lapsed lease stays lapsed. Only a new offer starts another one.
        assert!(!window.renew(LEASE * 2 - second));
        let mut stopped = fixture(true)?;
        stopped.standing = true;
        stopped.stop.cancel();
        assert!(!stopped.renew(second));
        Ok(())
    }

    #[test]
    fn a_spent_budget_returns_after_ten_minutes_without_a_running_capture()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        window.standing = true;
        let start = Duration::from_secs(1);
        window.query(
            start,
            Op::StartCapture {
                id: 1,
                duration_secs: 300,
            },
        );
        for _ in 0..MAX_CAPTURE_EVENTS {
            window.record(start, signal(StreamSignal::AnswerDelta));
        }
        assert!(window.budget.spent());
        assert!(window.renew(LEASE - start) && window.budget.spent());
        assert!(window.renew(LEASE) && !window.budget.spent());

        // A running capture keeps the budget it started with.
        window.query(LEASE, limited(2, CapturePurpose::Slow, 1));
        window.budget_since = Duration::ZERO;
        window.budget = CaptureBudget::new(1, MAX_CAPTURE_BYTES);
        assert!(window.renew(LEASE));
        assert_eq!(window.budget, CaptureBudget::new(1, MAX_CAPTURE_BYTES));
        Ok(())
    }

    #[test]
    fn old_keys_of_a_standing_window_make_room() -> Result<(), Box<dyn std::error::Error>> {
        let fill = |window: &mut Window, now: Duration, first: u64, count: usize| {
            (first..)
                .take(count)
                .filter(|id| {
                    let capture = limited(*id, CapturePurpose::Other, 1);
                    let started = state(window.query(now, capture)).is_some();
                    window.query(now, Op::StopCapture { id: *id });
                    started
                })
                .count()
        };
        let mut timed = fixture(true)?;
        assert_eq!(fill(&mut timed, Duration::ZERO, 1, MAX_KEYS + 1), MAX_KEYS);
        let mut window = fixture(true)?;
        window.standing = true;
        assert_eq!(
            fill(&mut window, Duration::ZERO, 1, MAX_STANDING_KEYS + 1),
            MAX_STANDING_KEYS
        );
        let minute = Duration::from_secs(60);
        assert!(window.renew(minute * 5));
        assert_eq!(fill(&mut window, minute * 5, 100, 1), 0);
        // A capture of one minute, kept for ten more minutes.
        assert!(window.renew(minute * 11));
        assert!(window.captures.is_empty());
        assert_eq!(fill(&mut window, minute * 11, 100, 1), 1);
        Ok(())
    }

    #[test]
    fn the_journal_keeps_reads_through_a_clear_and_skips_refused_ones()
    -> Result<(), Box<dyn std::error::Error>> {
        let log = DiagnosticLog::default();
        let window = fixture(false)?;
        assert!(!log.remote_sharing());
        assert!(log.remote_start(
            window.source,
            window.terms,
            true,
            CancellationToken::new(),
            "laptop".into(),
            false,
        ));
        assert!(log.remote_sharing() && !log.remote_renew(2));
        for operation in [
            Op::Status,
            Op::Snapshot { after: 0 },
            // Not granted, unknown, and never a read.
            limited(1, CapturePurpose::Slow, 1),
            Op::Next { id: 4, after: 0 },
            Op::Unsubscribe { id: 4 },
        ] {
            log.remote_query(2, operation, Some(1_000));
        }
        // Another grant has no window here.
        assert_eq!(log.remote_query(3, Op::Status, None), Reply::Unavailable);
        log.clear();
        log.set_level(Domain::Stream, BaseLevel::Off);
        let (rows, dropped, change) = log.accesses();
        let kinds: Vec<_> = rows.iter().map(|row| (row.kind, row.count)).collect();
        assert_eq!(kinds, [(AccessKind::Status, 1), (AccessKind::Events, 1)]);
        assert!(rows.iter().all(|row| row.viewer == "laptop"));
        assert_eq!((dropped, change), (0, 2));
        assert!(!log.snapshot().text.contains("laptop"));
        Ok(())
    }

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

    fn stream(signal: StreamSignal) -> StreamEvent {
        StreamEvent::Signal {
            attachment: AttachmentEpoch(7),
            signal,
        }
    }

    /// A window for the display of an open chat. The local log level is off.
    fn screen(chat: &SessionId) -> Result<DiagnosticRing, Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        window.source.domain = DiagnosticDomain::Ui;
        window.show(Some(chat.clone()));
        let mut ring = DiagnosticRing::default();
        for domain in [Domain::Chat, Domain::Stream, Domain::Ui] {
            ring.set_level(domain, BaseLevel::Off);
        }
        ring.show(Some(chat.clone()));
        ring.retune(Duration::ZERO, |ring| ring.remote = Some(window));
        Ok(ring)
    }

    fn compare(id: CorrelationId, max_events: u16, max_bytes: u32) -> Op {
        Op::StartCorrelated {
            id,
            purpose: CapturePurpose::Stalled,
            duration_secs: 60,
            max_events,
            max_bytes,
        }
    }

    fn ask(ring: &mut DiagnosticRing, ms: u64, operation: Op) -> Reply {
        ring.check_screen(at(ms));
        let reply = ring.remote.as_mut().map_or(Reply::Unavailable, |window| {
            window.query(at(ms), operation.clone())
        });
        assert!(reply.valid_for(&operation), "{reply:?}");
        reply
    }

    fn read(
        ring: &mut DiagnosticRing,
        ms: u64,
        id: CorrelationId,
        after: u64,
    ) -> Result<CorrelatedPage, &'static str> {
        match ask(ring, ms, Op::ReadCorrelated { id, after }) {
            Reply::Correlated { page } => Ok(*page),
            _ => Err("no page"),
        }
    }

    fn stages(page: &CorrelatedPage) -> Vec<Stage> {
        page.events.iter().map(|event| event.stage).collect()
    }

    #[test]
    fn a_stall_is_kept_without_a_capture_and_progress_only_with_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let chat = SessionId::try_from_str("chat")?;
        let mut ring = screen(&chat)?;
        let ticket = ring
            .publish(at(0), &chat, None, head(1))
            .ok_or("no ticket")?;
        ring.rendered(at(5), ticket);
        ring.attribute(at(10), stream(StreamSignal::AnswerDelta), &chat, None);
        // Only this read notices it, because the display is blocked.
        let page = ask(&mut ring, 3_010, Op::Snapshot { after: 0 });
        let Reply::Events { events, .. } = page else {
            return Err("no events".into());
        };
        assert_eq!(
            events,
            [Event {
                sequence: 1,
                elapsed_ms: 3_010,
                stage: Stage::UiStalled,
            }]
        );
        // The local log stays as the owner set it.
        assert!(ring.is_empty());

        let id = CorrelationId::new(9).ok_or("zero")?;
        ask(&mut ring, 3_100, compare(id, 100, MAX_CAPTURE_BYTES));
        let before = read(&mut ring, 3_100, id, 0)?;
        assert!(before.events.is_empty() && !before.gap);
        assert_eq!(before.cursor, 1);
        assert_eq!(
            before.last,
            LastProgress {
                ui: Observed::Known {
                    value: Stage::UiStalled,
                    age_ms: 90,
                },
                stream: Observed::Known {
                    value: Stage::AnswerProgress,
                    age_ms: 3_090,
                },
                server: Observed::Unknown,
            }
        );
        let ticket = ring
            .publish(at(3_200), &chat, None, head(2))
            .ok_or("no ticket")?;
        ring.rendered(at(3_210), ticket);
        ring.attribute(at(3_300), stream(StreamSignal::AnswerDelta), &chat, None);
        let page = read(&mut ring, 3_400, id, before.cursor)?;
        assert_eq!(
            stages(&page),
            [
                Stage::ReducerApplied,
                Stage::FrameRendered,
                Stage::AnswerProgress
            ]
        );
        assert_eq!(page.events[1].uncertainty_ms, Some(10));
        Ok(())
    }

    #[test]
    fn a_page_names_chat_and_turn_only_by_aliases() -> Result<(), Box<dyn std::error::Error>> {
        let chat = SessionId::try_from_str("secret-chat")?;
        let turn = TurnId::try_from_str("secret-turn")?;
        let mut ring = screen(&chat)?;
        let id = CorrelationId::new(9).ok_or("zero")?;
        ask(&mut ring, 0, compare(id, 100, MAX_CAPTURE_BYTES));
        ring.attribute(at(10), stream(StreamSignal::Refresh), &chat, None);
        ring.attribute(
            at(20),
            stream(StreamSignal::TurnStarted),
            &chat,
            Some(&turn),
        );
        let mut page = read(&mut ring, 50, id, 0)?;
        date(&mut page, Some(1_700_000_000_000));
        assert_eq!(page.session, Some(id.alias(&chat, None)));
        assert_eq!(page.events[0].alias, page.session);
        assert_eq!(page.events[1].alias, Some(id.alias(&chat, Some(&turn))));
        assert_eq!(page.events[1].wall_time, Some(1_699_999_999_970));
        assert!(!serde_json::to_string(&page)?.contains("secret"));
        date(&mut page, None);
        assert!(page.events.iter().all(|event| event.wall_time.is_none()));

        ring.show(None);
        let hidden = read(&mut ring, 60, id, page.cursor)?;
        assert_eq!(hidden.session, None);
        assert_eq!(hidden.last.stream, Observed::Unknown);
        assert_eq!(hidden.last.ui, Observed::Unknown);
        Ok(())
    }

    #[test]
    fn a_display_window_holds_the_open_chat_only_and_nothing_twice()
    -> Result<(), Box<dyn std::error::Error>> {
        let (chat, other) = (
            SessionId::try_from_str("chat")?,
            SessionId::try_from_str("other")?,
        );
        let mut ring = screen(&chat)?;
        ring.set_level(Domain::Stream, BaseLevel::Debug);
        ring.attribute(at(1), stream(StreamSignal::Refresh), &other, None);
        for event in [signal(StreamSignal::Refresh), signal(StreamSignal::Revoked)] {
            ring.record(at(2), Severity::Warn, event);
        }
        assert_eq!(ring.len(), 2);
        let empty =
            |reply: Reply| matches!(reply, Reply::Events { events, .. } if events.is_empty());
        assert!(empty(ask(&mut ring, 3, Op::Snapshot { after: 0 })));

        ring.set_level(Domain::Stream, BaseLevel::Off);
        ring.attribute(at(4), stream(StreamSignal::Refresh), &chat, None);
        ring.record(at(4), Severity::Warn, signal(StreamSignal::Refresh));
        let Reply::Events { events, .. } = ask(&mut ring, 5, Op::Snapshot { after: 0 }) else {
            return Err("no events".into());
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, Stage::Refresh);

        // Another window keeps out of it, and never knows a comparison.
        let mut plain = fixture(true)?;
        plain.reveal(
            at(4),
            DiagnosticEvent::Ui(UiEvent::Stalled { waited_ms: 3_000 }),
            None,
            &chat,
            None,
        );
        assert!(plain.events.is_empty());
        let id = CorrelationId::new(9).ok_or("zero")?;
        assert_eq!(
            plain.query(at(4), compare(id, 9, MAX_CAPTURE_BYTES)),
            Reply::Unavailable
        );
        Ok(())
    }

    #[test]
    fn a_correlated_capture_ends_like_any_other_and_never_extends()
    -> Result<(), Box<dyn std::error::Error>> {
        let chat = SessionId::try_from_str("chat")?;
        let mut ring = screen(&chat)?;
        let (id, plain) = (
            CorrelationId::new(1).ok_or("zero")?,
            CorrelationId::new(2).ok_or("zero")?,
        );
        let start = compare(id, 100, MAX_CAPTURE_BYTES);
        ask(&mut ring, 0, start.clone());
        ask(&mut ring, 0, limited(2, CapturePurpose::Stalled, 100));
        for other in [
            limited(1, CapturePurpose::Stalled, 100),
            compare(plain, 100, MAX_CAPTURE_BYTES),
        ] {
            assert_eq!(ask(&mut ring, 0, other), Reply::Conflict);
        }
        let foreign = Op::ReadCorrelated {
            id: plain,
            after: 0,
        };
        assert_eq!(ask(&mut ring, 0, foreign), Reply::Unavailable);

        ring.attribute(at(5_000), stream(StreamSignal::Refresh), &chat, None);
        let Reply::Capture { remaining_secs, .. } = ask(&mut ring, 20_000, start) else {
            return Err("no capture".into());
        };
        assert_eq!(remaining_secs, 40);
        // The repeated start did not move the first event either.
        assert_eq!(read(&mut ring, 20_000, id, 0)?.events.len(), 1);
        let late = read(&mut ring, 20_000, id, 77)?;
        assert!(late.gap && late.events.is_empty());

        ask(&mut ring, 21_000, Op::StopCapture { id: 1 });
        assert_eq!(
            state(ask(&mut ring, 22_000, Op::ReadCorrelated { id, after: 0 })),
            Some(CaptureState::Stopped)
        );
        Ok(())
    }

    #[test]
    fn a_correlated_capture_stays_within_its_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let chat = SessionId::try_from_str("chat")?;
        let mut ring = screen(&chat)?;
        let id = CorrelationId::new(u64::MAX).ok_or("zero")?;
        let limit = 3 * MAX_EVENT_V2_BYTES;
        ask(&mut ring, 0, compare(id, 100, limit));
        let mut size = 0;
        let mut cursor = 0;
        for ms in 1..100 {
            ring.attribute(at(ms), stream(StreamSignal::AnswerDelta), &chat, None);
            let Ok(mut page) = read(&mut ring, ms, id, cursor) else {
                break;
            };
            date(&mut page, Some(1_700_000_000_000));
            for event in &page.events {
                size += serde_json::to_vec(event)?.len();
            }
            cursor = page.cursor;
        }
        assert!(size > 0 && size <= limit as usize);
        assert_eq!(
            state(ask(&mut ring, 100, Op::CaptureStatus { id: u64::MAX })),
            Some(CaptureState::Exhausted)
        );
        Ok(())
    }

    #[test]
    fn an_older_relay_gets_no_display_window_and_a_query_finds_the_freeze()
    -> Result<(), Box<dyn std::error::Error>> {
        let chat = SessionId::try_from_str("chat")?;
        let mut log = DiagnosticLog::default();
        log.ui_shown(Some(chat.clone()));
        for milestones in [false, true] {
            let mut window = fixture(true)?;
            window.source.domain = DiagnosticDomain::Ui;
            assert_eq!(
                log.remote_start(
                    window.source,
                    window.terms,
                    milestones,
                    CancellationToken::new(),
                    "laptop".into(),
                    false,
                ),
                milestones
            );
        }
        assert!(log.ui_published(&chat, None, head(1)).is_some());
        log.origin = log
            .origin
            .checked_sub(STALL)
            .ok_or("the clock just started")?;
        let Reply::Events { events, .. } = log.remote_query(2, Op::Snapshot { after: 0 }, None)
        else {
            return Err("no events".into());
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, Stage::UiStalled);
        // The local level is still off.
        assert_eq!(log.snapshot().retained, 0);
        Ok(())
    }

    fn exporting(allow_capture: bool) -> Result<Window, Box<dyn std::error::Error>> {
        let mut window = fixture(allow_capture)?;
        window.terms.rights.export = true;
        window.terms.destinations.push(DiagnosticDestination::File);
        assert!(window.terms.valid());
        Ok(window)
    }

    fn preview(captures: &[u64], retention_secs: u16) -> Op {
        Op::BundlePreview {
            captures: captures.to_vec(),
            destination: DiagnosticDestination::File,
            retention_secs,
        }
    }

    /// Checked like the relay and the viewer do.
    fn bundle(
        window: &mut Window,
        now: Duration,
        operation: Op,
    ) -> Result<(ContentDigest, DiagnosticBundle), &'static str> {
        let reply = window.query(now, operation.clone());
        assert!(reply.valid_for(&operation), "{reply:?}");
        match reply {
            Reply::Bundle { digest, bundle } => Ok((digest, *bundle)),
            _ => Err("no bundle"),
        }
    }

    #[test]
    fn a_bundle_needs_the_export_right() -> Result<(), Box<dyn std::error::Error>> {
        let mut window = fixture(true)?;
        let now = Duration::from_secs(1);
        window.record(now, signal(StreamSignal::Refresh));
        for operation in [
            preview(&[], 30),
            Op::BundleExport {
                digest: ContentDigest::of(b"bundle"),
            },
        ] {
            assert_eq!(window.query(now, operation), Reply::Unavailable);
        }
        assert!(window.frozen.is_none());
        Ok(())
    }

    #[test]
    fn an_export_is_the_reviewed_bundle_and_nothing_newer() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut window = exporting(false)?;
        let now = Duration::from_secs(1);
        window.record(now, signal(StreamSignal::Refresh));
        let (digest, reviewed) = bundle(&mut window, now, preview(&[], 30))?;
        assert_eq!(reviewed.events.len(), 1);
        assert!(!reviewed.manifest.gap && reviewed.inspection.is_none());
        let later = Duration::from_secs(2);
        window.record(later, signal(StreamSignal::Reattach));
        let export = Op::BundleExport { digest };
        // It can be read again, for example after a lost answer.
        for _ in 0..2 {
            assert_eq!(
                bundle(&mut window, later, export.clone())?,
                (digest, reviewed.clone())
            );
        }
        let foreign = Op::BundleExport {
            digest: ContentDigest::of(b"other"),
        };
        assert_eq!(window.query(later, foreign), Reply::Unavailable);
        let (newer, replaced) = bundle(&mut window, later, preview(&[], 30))?;
        assert!(newer != digest && replaced.events.len() == 2);
        assert_eq!(window.query(later, export), Reply::Unavailable);
        Ok(())
    }

    #[test]
    fn a_frozen_bundle_ends_with_its_deadline_a_clear_or_the_grant()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = Duration::from_secs(1);
        let mut window = exporting(false)?;
        window.record(now, signal(StreamSignal::Refresh));
        let (digest, _) = bundle(&mut window, now, preview(&[], 30))?;
        let export = Op::BundleExport { digest };
        let end = now + Duration::from_secs(30);
        bundle(&mut window, end - at(1), export.clone())?;
        // Without any query, too.
        window.purge(end);
        assert!(window.frozen.is_none());
        assert_eq!(window.query(end, export), Reply::Unavailable);

        bundle(&mut window, end, preview(&[], 30))?;
        window.clear();
        assert!(window.frozen.is_none());

        // The whole lease was 600 seconds, but only 10 of them are left.
        let late = Duration::from_secs(590);
        bundle(&mut window, late, preview(&[], 10))?;
        assert_eq!(window.query(late, preview(&[], 11)), Reply::Unavailable);
        assert!(window.frozen.is_none());

        let (digest, _) = bundle(&mut window, late, preview(&[], 10))?;
        window.stop.cancel();
        assert_eq!(
            window.query(late, Op::BundleExport { digest }),
            Reply::Unavailable
        );
        assert!(window.frozen.is_none());
        Ok(())
    }

    #[test]
    fn chosen_captures_hold_exactly_their_own_events() -> Result<(), Box<dyn std::error::Error>> {
        use CapturePurpose::{Slow, Stalled};
        let mut window = exporting(true)?;
        let now = Duration::from_secs(1);
        window.record(now, signal(StreamSignal::Refresh));
        window.query(now, limited(1, Slow, 2));
        for _ in 0..2 {
            window.record(now, signal(StreamSignal::AnswerDelta));
        }
        assert_eq!(
            state(window.query(now, Op::CaptureStatus { id: 1 })),
            Some(CaptureState::Exhausted)
        );
        window.record(now, signal(StreamSignal::Refresh));
        window.query(now, limited(2, Stalled, 9));
        window.record(now, signal(StreamSignal::Reattach));
        // A repeated start moves nothing.
        window.query(now, limited(2, Stalled, 9));

        let (_, first) = bundle(&mut window, now, preview(&[1], 30))?;
        let sequences = |bundle: &DiagnosticBundle| -> Vec<u64> {
            bundle.events.iter().map(|event| event.sequence).collect()
        };
        assert_eq!(sequences(&first), [2, 3]);
        assert_eq!(
            first.manifest.captures,
            [BundleCapture {
                purpose: Some(Slow),
                state: CaptureState::Exhausted,
                after: 1,
                until: 3,
                complete: true,
            }]
        );
        assert!(!first.manifest.gap);
        let (_, both) = bundle(&mut window, now, preview(&[2, 1], 30))?;
        assert_eq!(sequences(&both), [2, 3, 5]);
        let ranges: Vec<_> = both
            .manifest
            .captures
            .iter()
            .map(|row| (row.purpose, row.after, row.until))
            .collect();
        assert_eq!(ranges, [(Some(Stalled), 4, 5), (Some(Slow), 1, 3)]);
        // Without a choice also the events between them.
        let (digest, all) = bundle(&mut window, now, preview(&[], 30))?;
        assert_eq!(sequences(&all), [1, 2, 3, 4, 5]);
        assert_eq!(all.manifest.captures.len(), 2);

        assert_eq!(window.query(now, preview(&[1, 7], 30)), Reply::Unavailable);
        assert_eq!(
            window.query(now, Op::BundleExport { digest }),
            Reply::Unavailable
        );
        Ok(())
    }

    #[test]
    fn a_full_window_states_what_is_missing() -> Result<(), Box<dyn std::error::Error>> {
        let mut window = exporting(false)?;
        let now = Duration::from_secs(1);
        for _ in 0..MAX_EVENTS + 1 {
            window.record(now, signal(StreamSignal::Refresh));
        }
        let (_, bundle) = bundle(&mut window, now, preview(&[], 30))?;
        assert!(bundle.manifest.gap);
        assert_eq!(bundle.manifest.dropped, 1);
        let kept = u64::try_from(bundle.events.len())?;
        assert!(kept > 0);
        assert_eq!(bundle.manifest.omitted + kept, MAX_EVENTS as u64);
        assert_eq!(
            bundle.events.last().map(|event| event.sequence),
            Some(MAX_EVENTS as u64 + 1)
        );
        Ok(())
    }

    #[test]
    fn a_file_holds_no_id_alias_or_counter() -> Result<(), Box<dyn std::error::Error>> {
        let chat = SessionId::try_from_str("secret-chat")?;
        let turn = TurnId::try_from_str("secret-turn")?;
        let mut ring = screen(&chat)?;
        if let Some(window) = ring.remote.as_mut() {
            window.terms = exporting(true)?.terms;
        }
        let id = CorrelationId::new(9).ok_or("zero")?;
        ask(&mut ring, 0, compare(id, 100, MAX_CAPTURE_BYTES));
        ring.attribute(
            at(20),
            stream(StreamSignal::TurnStarted),
            &chat,
            Some(&turn),
        );
        let page = read(&mut ring, 30, id, 0)?;
        let window = ring.remote.as_mut().ok_or("no window")?;
        let (_, file) = bundle(window, at(30), preview(&[], 30))?;
        assert_eq!(file.events.len(), 1);
        let text = file.document().ok_or("no document")?;
        assert!(!text.contains("secret") && !text.contains("alias"));
        for alias in [page.session, page.events[0].alias] {
            let alias = serde_json::to_string(&alias.ok_or("no alias")?)?;
            assert!(!text.contains(alias.trim_matches('"')));
        }

        let mut window = exporting(true)?;
        let now = Duration::from_secs(1);
        window.query(now, limited(1, CapturePurpose::Slow, 5));
        window.record(now, finished(ProviderOutcome::Failed));
        let (digest, file) = bundle(&mut window, now, preview(&[1], 30))?;
        assert_eq!(file.events[0].stage, Stage::ProviderStreamFinished);
        let text = file.document().ok_or("no document")?;
        // The random digest could contain these figures by chance.
        assert!(!text.replace(&digest.to_string(), "").contains("98765"));
        assert!(!text.contains("failed") && !text.contains("phone"));
        Ok(())
    }

    #[test]
    fn a_file_keeps_an_unknown_time_and_its_reads_are_noted()
    -> Result<(), Box<dyn std::error::Error>> {
        let log = DiagnosticLog::default();
        let window = exporting(false)?;
        assert!(log.remote_start(
            window.source,
            window.terms,
            true,
            CancellationToken::new(),
            "laptop".into(),
            false,
        ));
        for time in [Some(1_000), None] {
            let Reply::Bundle { digest, bundle } = log.remote_query(2, preview(&[], 30), time)
            else {
                return Err("no bundle".into());
            };
            assert_eq!(bundle.manifest.created_at, time);
            assert!(matches!(
                log.remote_query(2, Op::BundleExport { digest }, time),
                Reply::Bundle { .. }
            ));
        }
        // A refused read is none.
        let foreign = Op::BundleExport {
            digest: ContentDigest::of(b"other"),
        };
        assert_eq!(log.remote_query(2, foreign, None), Reply::Unavailable);
        assert!(log.remote_activity(2).is_some());
        let (rows, ..) = log.accesses();
        let kinds: Vec<_> = rows.iter().map(|row| (row.kind, row.count)).collect();
        assert_eq!(kinds, [(AccessKind::File, 2), (AccessKind::File, 2)]);
        Ok(())
    }
}
