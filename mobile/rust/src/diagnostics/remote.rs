//! Grant-local, in-memory projection of recorder events. The projector starts
//! empty on each affirmative owner decision. It never reads serialized log
//! lines, turn aliases, text, byte counts, underlying cursors or earlier events.
use std::{collections::VecDeque, time::Duration};

use harw_protocol::endpoint::{
    CaptureState, DiagnosticDomain, DiagnosticEvent as Event, DiagnosticOperation as Op,
    DiagnosticResult as Reply, DiagnosticStage as Stage, EndpointDescriptor, EndpointKind,
    MAX_PAGE_EVENTS,
};
use tokio_util::sync::CancellationToken;

use super::{
    DiagnosticEvent, DiagnosticLog, Domain, MAX_EVENTS, OnionEvent, StreamEvent, StreamSignal,
};

const MAX_KEYS: usize = 16;
const MAX_CONCURRENT: usize = 4;
const MAX_TRACE_EVENTS: u64 = 512;
// Every fixed-schema event is shorter than 128 serialized bytes, including
// two decimal u64s. This also caps all added trace bytes at 64 KiB per visit.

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
        // A provider summary carries counters outside the remote vocabulary.
        // Chat progress comes from accepted live normal-session frames only.
        DiagnosticEvent::Chat(_)
        | DiagnosticEvent::Stream(
            StreamEvent::Finished { .. } | StreamEvent::ObservedTurnEnd { .. },
        ) => return None,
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
    stopped: bool,
}

impl Lease {
    fn remaining(&self, now: Duration) -> u16 {
        if self.stopped {
            0
        } else {
            remaining(self.deadline, now)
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

fn begin(
    rows: &mut Vec<Lease>,
    now: Duration,
    id: u64,
    duration: u16,
    after: u64,
) -> Result<(), Reply> {
    if let Some(known) = rows.iter().find(|row| row.id == id) {
        return if known.duration == duration && known.after == after {
            Ok(())
        } else {
            Err(Reply::Conflict)
        };
    }
    if rows.len() >= MAX_KEYS
        || rows.iter().filter(|row| row.remaining(now) > 0).count() >= MAX_CONCURRENT
    {
        return Err(Reply::Busy);
    }
    rows.push(Lease {
        id,
        duration,
        after,
        deadline: now.saturating_add(Duration::from_secs(u64::from(duration))),
        stopped: false,
    });
    Ok(())
}

pub(super) struct Window {
    source: EndpointDescriptor,
    origin: Duration,
    deadline: Duration,
    stop: CancellationToken,
    events: VecDeque<Event>,
    sequence: u64,
    dropped: u64,
    trace_events: u64,
    captures: Vec<Lease>,
    subscribers: Vec<Lease>,
}

impl Window {
    fn new(source: EndpointDescriptor, origin: Duration, stop: CancellationToken) -> Self {
        Self {
            deadline: origin.saturating_add(Duration::from_secs(u64::from(source.remaining_secs))),
            source,
            origin,
            stop,
            events: VecDeque::new(),
            sequence: 0,
            dropped: 0,
            trace_events: 0,
            captures: Vec::new(),
            subscribers: Vec::new(),
        }
    }

    fn live(&self, now: Duration) -> bool {
        now < self.deadline && !self.stop.is_cancelled()
    }

    pub(super) fn tracing(&self, domain: Domain, now: Duration) -> bool {
        self.live(now)
            && self.source.domain == domain.into()
            && self.trace_events < MAX_TRACE_EVENTS
            && self.captures.iter().any(|lease| lease.remaining(now) > 0)
    }

    pub(super) fn record(&mut self, now: Duration, event: DiagnosticEvent) {
        if !self.live(now) || self.source.domain != event.domain().into() {
            return;
        }
        let Some(stage) = stage(event) else { return };
        if self.tracing(event.domain(), now) {
            self.trace_events += 1
        }
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.stop.cancel();
            return;
        };
        self.sequence = sequence;
        self.events.push_back(Event {
            sequence,
            elapsed_ms: milliseconds(now.saturating_sub(self.origin)),
            stage,
        });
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
        let captures = if self.trace_events < MAX_TRACE_EVENTS {
            count(&self.captures)
        } else {
            0
        };
        (captures, count(&self.subscribers))
    }

    fn capture(&mut self, now: Duration, id: u64, stop: bool) -> Reply {
        let Some(row) = self.captures.iter_mut().find(|row| row.id == id) else {
            return Reply::Unavailable;
        };
        let left = row.remaining(now);
        let state = if row.stopped {
            CaptureState::Stopped
        } else if left == 0 {
            CaptureState::Expired
        } else if self.trace_events >= MAX_TRACE_EVENTS {
            CaptureState::Exhausted
        } else if stop {
            row.stopped = true;
            CaptureState::Stopped
        } else {
            CaptureState::Active
        };
        Reply::Capture {
            id,
            state,
            remaining_secs: if state == CaptureState::Active {
                left
            } else {
                0
            },
        }
    }

    fn query(&mut self, now: Duration, operation: Op) -> Reply {
        if !self.live(now) || !self.source.allows(&operation) {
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
                if let Err(failure) = begin(&mut self.subscribers, now, id, duration_secs, after) {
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
                row.stopped = true;
                Reply::Unsubscribed { id }
            }
            Op::StartCapture { id, duration_secs } => {
                if duration_secs > remaining(self.deadline, now)
                    && !self.captures.iter().any(|row| row.id == id)
                {
                    return Reply::Unavailable;
                }
                if let Err(failure) = begin(&mut self.captures, now, id, duration_secs, 0) {
                    return failure;
                }
                self.capture(now, id, false)
            }
            Op::StopCapture { id } => self.capture(now, id, true),
            Op::CaptureStatus { id } => self.capture(now, id, false),
            Op::Inspect { .. } => Reply::Unavailable,
        }
    }
}

impl DiagnosticLog {
    pub(crate) fn remote_start(&self, source: EndpointDescriptor, stop: CancellationToken) -> bool {
        let mut state = self.state();
        let now = self.origin.elapsed();
        if source.kind != EndpointKind::Android
            || !source.valid()
            || stop.is_cancelled()
            || state
                .ring
                .remote
                .as_ref()
                .is_some_and(|window| window.live(now))
        {
            return false;
        }
        state.ring.remote = Some(Window::new(source, now, stop));
        true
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

    pub(crate) fn remote_query(&self, revision: u64, operation: Op) -> Reply {
        let mut state = self.state();
        let Some(window) = state
            .ring
            .remote
            .as_mut()
            .filter(|window| window.source.target.grant_revision == revision)
        else {
            return Reply::Unavailable;
        };
        window.query(self.origin.elapsed(), operation)
    }

    pub(crate) fn remote_activity(&self, revision: u64) -> Option<(u16, u8, u8)> {
        let state = self.state();
        let now = self.origin.elapsed();
        let window =
            state.ring.remote.as_ref().filter(|window| {
                window.source.target.grant_revision == revision && window.live(now)
            })?;
        let (captures, subscriptions) = window.active(now);
        Some((remaining(window.deadline, now), captures, subscriptions))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AttachmentEpoch, BaseLevel, DiagnosticRing, Level, Severity};
    use super::*;
    use harw_protocol::endpoint::EndpointRef;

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
            Duration::ZERO,
            CancellationToken::new(),
        ))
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
        for _ in 0..MAX_TRACE_EVENTS {
            window.record(
                now,
                DiagnosticEvent::Stream(StreamEvent::Signal {
                    attachment: AttachmentEpoch(7),
                    signal: StreamSignal::AnswerDelta,
                }),
            );
        }
        assert!(!window.tracing(Domain::Stream, now));
        assert!(matches!(
            window.query(now, op),
            Reply::Capture {
                state: CaptureState::Exhausted,
                ..
            }
        ));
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
}
