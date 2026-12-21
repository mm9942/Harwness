//! A bounded, grant-local projection. Session production never waits for a
//! subscriber. Capture controls sample additional stage metadata only and
//! never change application logging, transcript production or model settings.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_protocol::{
    HostedState,
    endpoint::{
        CaptureState, DiagnosticEvent, DiagnosticOperation as Op, DiagnosticResult as Reply,
        DiagnosticStage as Stage, MAX_PAGE_EVENTS,
    },
};
use harw_session_host::host::EndpointSessionSample;

pub(super) type Current = Arc<dyn Fn() -> bool + Send + Sync>;
const RETAINED: usize = 128;
const MAX_HANDLES: usize = 32;

struct Lease {
    duration: u16,
    initial: u64,
    deadline: Instant,
    current: Option<Current>,
    state: CaptureState,
}

impl Lease {
    fn new(now: Instant, duration: u16, initial: u64, current: Current) -> Self {
        Self {
            duration,
            initial,
            deadline: now + Duration::from_secs(u64::from(duration)),
            current: Some(current),
            state: CaptureState::Active,
        }
    }

    fn expire(&mut self, now: Instant) {
        if self.state == CaptureState::Active
            && (now >= self.deadline || self.current.as_ref().is_none_or(|current| !current()))
        {
            self.end(CaptureState::Expired);
        }
    }

    fn end(&mut self, state: CaptureState) {
        if self.state == CaptureState::Active {
            self.state = state;
        }
        self.current = None;
    }

    fn remaining(&self, now: Instant) -> u16 {
        if self.state == CaptureState::Active {
            seconds(self.deadline.saturating_duration_since(now))
        } else {
            0
        }
    }
}

pub(super) fn seconds(duration: Duration) -> u16 {
    u16::try_from(duration.as_millis().div_ceil(1000)).unwrap_or(u16::MAX)
}

pub(super) struct Projection {
    start: Instant,
    recent: VecDeque<Instant>,
    events: VecDeque<DiagnosticEvent>,
    total: u64,
    dropped: u64,
    previous: Option<EndpointSessionSample>,
    last_event: Option<Instant>,
    subscriptions: BTreeMap<u64, Lease>,
    captures: BTreeMap<u64, Lease>,
}

impl Projection {
    pub(super) fn new(start: Instant) -> Self {
        Self {
            start,
            recent: VecDeque::new(),
            events: VecDeque::new(),
            total: 0,
            dropped: 0,
            previous: None,
            last_event: None,
            subscriptions: BTreeMap::new(),
            captures: BTreeMap::new(),
        }
    }

    pub(super) fn active(&mut self, now: Instant) -> bool {
        for entry in self
            .subscriptions
            .values_mut()
            .chain(self.captures.values_mut())
        {
            entry.expire(now);
        }
        self.tracing()
            || self
                .subscriptions
                .values()
                .any(|entry| entry.state == CaptureState::Active)
    }

    pub(super) fn tracing(&self) -> bool {
        self.captures
            .values()
            .any(|entry| entry.state == CaptureState::Active)
    }

    fn event(&mut self, now: Instant, stage: Stage) {
        if self.events.len() == RETAINED {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.total = self.total.saturating_add(1);
        self.events.push_back(DiagnosticEvent {
            sequence: self.total,
            stage,
            elapsed_ms: millis(now.saturating_duration_since(self.start)),
        });
        self.last_event = Some(now);
    }

    pub(super) fn observe(&mut self, now: Instant, sample: EndpointSessionSample) {
        let previous = self.previous.take();
        if previous.as_ref().is_none_or(|p| p.state != sample.state) {
            let stage = match &sample.state {
                HostedState::Running => Stage::TurnStarted,
                HostedState::WaitingForApproval => Stage::WaitingForApproval,
                HostedState::WaitingForChild => Stage::WaitingForChild,
                HostedState::Queued { .. } => Stage::Queued,
                HostedState::Interrupted => Stage::TurnAborted,
                HostedState::Failed => Stage::TurnFailed,
                HostedState::Closed => Stage::EndOfStream,
                HostedState::Idle => Stage::Idle,
            };
            self.event(now, stage);
        }
        if previous
            .as_ref()
            .is_none_or(|p| p.attached != sample.attached)
        {
            self.event(
                now,
                if sample.attached {
                    Stage::Attached
                } else {
                    Stage::Detached
                },
            );
        }
        // Never replay payloads or even stage history from before consent.
        if self.tracing()
            && previous
                .as_ref()
                .is_some_and(|p| p.live_position > 0 && p.live_position < sample.live_position)
            && let Some(stage) = sample.progress
        {
            self.event(now, stage);
        }
        self.previous = Some(sample);
    }

    fn page(&self, after: u64, remaining_secs: Option<u16>) -> Reply {
        if after > self.total {
            return Reply::Events {
                cursor: self.total,
                dropped: self.dropped,
                gap: true,
                remaining_secs,
                events: Vec::new(),
            };
        }
        let gap = self
            .events
            .front()
            .is_some_and(|first| first.sequence > after.saturating_add(1));
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|e| e.sequence > after)
            .take(MAX_PAGE_EVENTS)
            .copied()
            .collect();
        let cursor = events.last().map_or(after, |event| event.sequence);
        Reply::Events {
            cursor,
            dropped: self.dropped,
            gap,
            remaining_secs,
            events,
        }
    }

    pub(super) fn admit(&mut self, now: Instant) -> bool {
        self.recent
            .retain(|instant| now.saturating_duration_since(*instant) < Duration::from_secs(1));
        if self.recent.len() >= 4 {
            return false;
        }
        self.recent.push_back(now);
        true
    }

    pub(super) fn query(&mut self, now: Instant, op: Op, current: Current) -> Reply {
        self.active(now);
        if !current() {
            return Reply::Unavailable;
        }
        let last_event_age_ms = self
            .last_event
            .map(|at| millis(now.saturating_duration_since(at)));
        match op {
            Op::Status => Reply::Status {
                last_event_age_ms,
                active_captures: count(&self.captures),
                subscriptions: count(&self.subscriptions),
            },
            Op::Inspect { session } => {
                self.previous
                    .as_ref()
                    .map_or(Reply::Unavailable, |p| Reply::Inspection {
                        session,
                        state: p.state.clone(),
                        last_event_age_ms,
                    })
            }
            Op::Snapshot { after } => self.page(after, None),
            Op::Subscribe {
                id,
                duration_secs,
                after,
            } => {
                if let Some(prior) = self.subscriptions.get(&id) {
                    if prior.duration != duration_secs || prior.initial != after {
                        return Reply::Conflict;
                    }
                    if prior.remaining(now) == 0 {
                        return Reply::Unavailable;
                    }
                    return self.page(after, Some(prior.remaining(now)));
                }
                if self.subscriptions.len() >= MAX_HANDLES || count(&self.subscriptions) >= 8 {
                    return Reply::Busy;
                }
                self.subscriptions
                    .insert(id, Lease::new(now, duration_secs, after, current));
                self.page(after, Some(duration_secs))
            }
            Op::Next { id, after } => {
                let Some(sub) = self.subscriptions.get(&id).filter(|s| s.remaining(now) > 0) else {
                    return Reply::Unavailable;
                };
                self.page(after, Some(sub.remaining(now)))
            }
            Op::Unsubscribe { id } => {
                let Some(sub) = self.subscriptions.get_mut(&id) else {
                    return Reply::Unavailable;
                };
                sub.end(CaptureState::Stopped);
                Reply::Unsubscribed { id }
            }
            Op::StartCapture { id, duration_secs } => {
                if let Some(prior) = self.captures.get(&id) {
                    if prior.duration != duration_secs {
                        return Reply::Conflict;
                    }
                    return capture(id, prior, now);
                }
                if self.captures.len() >= MAX_HANDLES || count(&self.captures) >= 4 {
                    return Reply::Busy;
                }
                let lease = Lease::new(now, duration_secs, 0, current);
                let result = capture(id, &lease, now);
                self.captures.insert(id, lease);
                result
            }
            Op::StopCapture { id } | Op::CaptureStatus { id } => {
                let Some(lease) = self.captures.get_mut(&id) else {
                    return Reply::Unavailable;
                };
                if matches!(op, Op::StopCapture { .. }) {
                    lease.end(CaptureState::Stopped);
                }
                capture(id, lease, now)
            }
        }
    }
}

fn capture(id: u64, lease: &Lease, now: Instant) -> Reply {
    Reply::Capture {
        id,
        state: lease.state,
        remaining_secs: lease.remaining(now),
    }
}

fn count(leases: &BTreeMap<u64, Lease>) -> u8 {
    u8::try_from(
        leases
            .values()
            .filter(|entry| entry.state == CaptureState::Active)
            .count(),
    )
    .unwrap_or(u8::MAX)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn viewer_loss_during_setup_never_arms_a_lease() {
        let start = Instant::now();
        let mut projection = Projection::new(start);
        let gone: Current = Arc::new(|| false);
        for op in [
            Op::StartCapture {
                id: 1,
                duration_secs: 30,
            },
            Op::Subscribe {
                id: 2,
                duration_secs: 30,
                after: 0,
            },
        ] {
            assert_eq!(
                projection.query(start, op, gone.clone()),
                Reply::Unavailable
            );
        }
        assert!(projection.captures.is_empty() && projection.subscriptions.is_empty());
        assert!(!projection.active(start));
    }

    #[test]
    fn lost_receipt_reuses_capture_and_subscription_cannot_stop_it() {
        let start = Instant::now();
        let mut projection = Projection::new(start);
        let alive = Arc::new(AtomicBool::new(true));
        let current: Current = {
            let alive = Arc::clone(&alive);
            Arc::new(move || alive.load(Ordering::Acquire))
        };
        let request = Op::StartCapture {
            id: 7,
            duration_secs: 20,
        };
        let first = projection.query(start, request.clone(), current.clone());
        assert_eq!(projection.query(start, request, current.clone()), first);
        assert!(projection.tracing());
        assert_eq!(
            projection.query(
                start,
                Op::StartCapture {
                    id: 7,
                    duration_secs: 21
                },
                current.clone()
            ),
            Reply::Conflict
        );
        assert!(matches!(
            projection.query(
                start,
                Op::Subscribe {
                    id: 7,
                    duration_secs: 5,
                    after: 0
                },
                current.clone()
            ),
            Reply::Events { .. }
        ));
        assert_eq!(
            projection.query(start, Op::Unsubscribe { id: 7 }, current.clone()),
            Reply::Unsubscribed { id: 7 }
        );
        assert!(projection.tracing());
        assert_eq!(
            projection.query(
                start + Duration::from_secs(2),
                Op::CaptureStatus { id: 7 },
                current.clone()
            ),
            Reply::Capture {
                id: 7,
                remaining_secs: 18,
                state: CaptureState::Active
            }
        );
        alive.store(false, Ordering::Release);
        assert!(!projection.active(start + Duration::from_secs(3)));
        alive.store(true, Ordering::Release);
        assert_eq!(
            projection.query(
                start + Duration::from_secs(3),
                Op::CaptureStatus { id: 7 },
                current
            ),
            Reply::Capture {
                id: 7,
                remaining_secs: 0,
                state: CaptureState::Expired
            }
        );
    }

    #[test]
    fn bounded_buffer_has_a_gap_and_never_resurrects_pre_consent_progress() {
        let now = Instant::now();
        let mut projection = Projection::new(now);
        let current: Current = Arc::new(|| true);
        let sample = |live_position| EndpointSessionSample {
            state: HostedState::Running,
            attached: true,
            live_position,
            progress: Some(Stage::AnswerProgress),
        };
        projection.observe(now, sample(0));
        projection.query(
            now,
            Op::StartCapture {
                id: 3,
                duration_secs: 5,
            },
            current.clone(),
        );
        projection.observe(now, sample(10));
        assert!(
            !projection
                .events
                .iter()
                .any(|e| e.stage == Stage::AnswerProgress)
        );
        projection.observe(now, sample(11));
        assert!(
            projection
                .events
                .iter()
                .any(|e| e.stage == Stage::AnswerProgress)
        );
        assert!(!projection.active(now + Duration::from_secs(5)));
        for _ in 0..RETAINED {
            projection.event(now, Stage::Idle);
        }
        let page = projection.page(0, None);
        assert!(page.valid_for(&Op::Snapshot { after: 0 }));
        assert!(
            matches!(page, Reply::Events { gap:true, dropped:3, events, .. } if events.len() == MAX_PAGE_EVENTS)
        );
        assert!(projection.admit(now));
        assert!(projection.admit(now));
        assert!(projection.admit(now));
        assert!(projection.admit(now));
        assert!(!projection.admit(now));
        assert!(projection.admit(now + Duration::from_secs(1)));
    }
}
