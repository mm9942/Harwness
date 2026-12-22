//! Grant-local, in-memory projection of recorder events. The projector starts
//! empty on each affirmative owner decision. It never reads serialized log
//! lines, turn aliases, text, byte counts, underlying cursors or earlier events.
use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

use harw_protocol::endpoint::{
    CaptureBudget, CapturePurpose, CaptureState, DiagnosticDomain, DiagnosticEvent as Event,
    DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticStage as Stage,
    EndpointDescriptor, EndpointKind, GrantTerms, MAX_LEASE_SECS, MAX_PAGE_EVENTS,
};
use tokio_util::sync::CancellationToken;

use super::{
    DiagnosticEvent, DiagnosticLog, Domain, MAX_EVENTS, OnionEvent, StreamEvent, StreamSignal,
    standing::AccessKind,
};

const MAX_KEYS: usize = 16;
/// A standing window drops old keys, but may see more of them in ten minutes.
const MAX_STANDING_KEYS: usize = 64;
const LEASE: Duration = Duration::from_secs(MAX_LEASE_SECS as u64);
const MAX_CONCURRENT: usize = 4;

impl From<Domain> for DiagnosticDomain {
    fn from(value: Domain) -> Self {
        match value {
            Domain::Chat => Self::Chat,
            Domain::Stream => Self::Stream,
            Domain::Onion => Self::Onion,
        }
    }
}

impl From<DiagnosticDomain> for Domain {
    fn from(value: DiagnosticDomain) -> Self {
        match value {
            DiagnosticDomain::Chat => Self::Chat,
            DiagnosticDomain::Stream => Self::Stream,
            DiagnosticDomain::Onion => Self::Onion,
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
        }
    }

    fn limited(mut self, purpose: Option<CapturePurpose>, limits: CaptureBudget) -> Self {
        self.purpose = purpose;
        self.limits = limits;
        self.left = limits;
        self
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

fn milliseconds(value: Duration) -> u64 {
    u64::try_from(value.as_millis()).unwrap_or(u64::MAX)
}

/// A known id is never restarted or extended, however it ended.
fn begin(rows: &mut Vec<Lease>, now: Duration, keys: usize, lease: Lease) -> Result<(), Reply> {
    if let Some(known) = rows.iter().find(|row| row.id == lease.id) {
        return if known.duration == lease.duration
            && known.after == lease.after
            && known.purpose == lease.purpose
            && known.limits == lease.limits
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

pub(super) struct Window {
    source: EndpointDescriptor,
    terms: GrantTerms,
    /// Whether the relay can parse provider milestones. A v1 relay cannot.
    milestones: bool,
    origin: Duration,
    deadline: Duration,
    stop: CancellationToken,
    events: VecDeque<Event>,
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

    pub(super) fn tracing(&self, domain: Domain, now: Duration) -> bool {
        self.live(now)
            && self.source.domain == domain.into()
            && self.captures.iter().any(|lease| lease.remaining(now) > 0)
    }

    /// An event counts once for the grant and once for each running capture.
    /// False if no capture was running.
    fn charge(&mut self, now: Duration, event: &Event) -> bool {
        if !self.captures.iter().any(|lease| lease.remaining(now) > 0) {
            return false;
        }
        self.budget.charge(event);
        let spent = self.budget.spent();
        for lease in &mut self.captures {
            if lease.remaining(now) > 0 {
                lease.left.charge(event);
                if spent || lease.left.spent() {
                    lease.end(now, CaptureState::Exhausted);
                }
            }
        }
        true
    }

    pub(super) fn record(&mut self, now: Duration, event: DiagnosticEvent) {
        if !self.live(now) || self.source.domain != event.domain().into() {
            return;
        }
        let Some(stage) = stage(event) else { return };
        if stage.requires_v2() && !self.milestones {
            return;
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.stop.cancel();
            return;
        };
        let event = Event {
            sequence,
            elapsed_ms: milliseconds(now.saturating_sub(self.origin)),
            stage,
        };
        // A locally enabled trace also delivers progress, which includes the
        // provider milestones. Without a running capture it is not part of the
        // grant.
        if !self.charge(now, &event)
            && (matches!(stage, Stage::AnswerProgress | Stage::ReasoningProgress)
                || stage.requires_v2())
        {
            return;
        }
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.sequence = sequence;
        self.events.push_back(event);
    }

    pub(super) fn clear(&mut self) {
        self.dropped = self.dropped.saturating_add(self.events.len() as u64);
        self.events.clear();
    }

    fn page(&self, after: u64, remaining_secs: Option<u16>) -> Reply {
        let first = self
            .events
            .front()
            .map_or_else(|| self.sequence.saturating_add(1), |event| event.sequence);
        let gap = after > self.sequence || after.saturating_add(1) < first;
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|event| event.sequence > after)
            .take(MAX_PAGE_EVENTS)
            .copied()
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
        if self.budget.spent() || lease.left.spent() {
            lease.end(now, CaptureState::Exhausted);
        }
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

    fn query(&mut self, now: Duration, operation: Op) -> Reply {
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
                    .map(|event| elapsed.saturating_sub(event.elapsed_ms));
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
            Op::StopCapture { id } => self.capture(now, id, true),
            Op::CaptureStatus { id } => self.capture(now, id, false),
            Op::Inspect { .. } | Op::InspectV2 { .. } | Op::Capabilities => Reply::Unavailable,
        }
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
        state.ring.remote = Some(window);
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

    /// `at_ms` is the wall clock for the access journal, if it is readable.
    pub(crate) fn remote_query(&self, revision: u64, operation: Op, at_ms: Option<u64>) -> Reply {
        let mut state = self.state();
        let Some(window) = state
            .ring
            .remote
            .as_mut()
            .filter(|window| window.source.target.grant_revision == revision)
        else {
            return Reply::Unavailable;
        };
        let access = AccessKind::of(&operation).zip(window.viewer.clone());
        let reply = window.query(self.origin.elapsed(), operation);
        if let Some((kind, viewer)) = access
            && !matches!(reply, Reply::Unavailable | Reply::Busy | Reply::Conflict)
        {
            self.note_access(&mut state.journal, viewer, kind, at_ms);
        }
        reply
    }

    /// Remaining seconds, captures, subscriptions and the capture purposes.
    pub(crate) fn remote_activity(
        &self,
        revision: u64,
    ) -> Option<(u16, u8, u8, Vec<Option<CapturePurpose>>)> {
        let state = self.state();
        let now = self.origin.elapsed();
        let window =
            state.ring.remote.as_ref().filter(|window| {
                window.source.target.grant_revision == revision && window.live(now)
            })?;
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
        AttachmentEpoch, BaseLevel, DiagnosticRing, Level, ProviderOutcome, Severity, TurnAlias,
    };
    use super::*;
    use harw_protocol::endpoint::{EndpointRef, MAX_CAPTURE_BYTES, MAX_CAPTURE_EVENTS};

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
}
