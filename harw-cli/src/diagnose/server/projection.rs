//! A bounded, grant-local projection. Session production never waits for a
//! subscriber. Capture controls sample additional stage metadata only and
//! never change application logging, transcript production or model settings.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_protocol::{
    HostedState,
    endpoint::{
        CaptureBudget, CapturePurpose, CaptureState, DiagnosticEvent, DiagnosticOperation as Op,
        DiagnosticResult as Reply, DiagnosticStage as Stage, MAX_PAGE_EVENTS,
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
    /// `None` if the viewer did not state it, and for subscriptions.
    purpose: Option<CapturePurpose>,
    /// As requested and what is left of it. Only captures have a budget.
    limits: CaptureBudget,
    left: CaptureBudget,
}

impl Lease {
    fn new(now: Instant, duration: u16, initial: u64, current: Current) -> Self {
        Self {
            duration,
            initial,
            deadline: now + Duration::from_secs(u64::from(duration)),
            current: Some(current),
            state: CaptureState::Active,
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
    /// The budget of the whole grant, as granted and what is left of it.
    limits: CaptureBudget,
    budget: CaptureBudget,
}

impl Projection {
    pub(super) fn new(start: Instant, budget: CaptureBudget) -> Self {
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
            limits: budget,
            budget,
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

    /// Local withdrawal of running captures. Subscriptions stay open.
    pub(super) fn stop_captures(&mut self, now: Instant) {
        self.active(now);
        for lease in self.captures.values_mut() {
            lease.end(CaptureState::Stopped);
        }
    }

    pub(super) fn running_captures(&self, now: Instant) -> Vec<u16> {
        running(&self.captures, now)
    }

    pub(super) fn running_subscriptions(&self, now: Instant) -> Vec<u16> {
        running(&self.subscriptions, now)
    }

    /// Distinct and sorted. `None` stands for an unstated purpose.
    pub(super) fn running_purposes(&self, now: Instant) -> Vec<Option<CapturePurpose>> {
        self.captures
            .values()
            .filter(|entry| entry.remaining(now) > 0)
            .map(|entry| entry.purpose)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// An event counts once for the grant and once for each running capture.
    fn charge(&mut self, event: &DiagnosticEvent) {
        if !self.tracing() {
            return;
        }
        self.budget.charge(event);
        let spent = self.budget.spent();
        for lease in self.captures.values_mut() {
            if lease.state == CaptureState::Active {
                lease.left.charge(event);
                if spent || lease.left.spent() {
                    lease.end(CaptureState::Exhausted);
                }
            }
        }
    }

    fn event(&mut self, now: Instant, stage: Stage) {
        let event = DiagnosticEvent {
            sequence: self.total.saturating_add(1),
            stage,
            elapsed_ms: millis(now.saturating_duration_since(self.start)),
        };
        self.charge(&event);
        if self.events.len() == RETAINED {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.total = event.sequence;
        self.events.push_back(event);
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
        // Every provider milestone since the last traced sample. An untraced
        // one has no position, so nothing from before consent is repeated.
        if let Some(seen) = previous.as_ref().and_then(|p| p.milestone_position) {
            for (number, stage) in &sample.milestones {
                if *number > seen && self.tracing() {
                    self.event(now, *stage);
                }
            }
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

    /// The same id never restarts or extends a capture, however it ended.
    fn start_capture(&mut self, now: Instant, id: u64, mut lease: Lease) -> Reply {
        if let Some(prior) = self.captures.get(&id) {
            if prior.duration != lease.duration
                || prior.purpose != lease.purpose
                || prior.limits != lease.limits
            {
                return Reply::Conflict;
            }
            return capture(id, prior, now);
        }
        if self.captures.len() >= MAX_HANDLES || count(&self.captures) >= 4 {
            return Reply::Busy;
        }
        if self.budget.spent() || lease.left.spent() {
            lease.end(CaptureState::Exhausted);
        }
        let result = capture(id, &lease, now);
        self.captures.insert(id, lease);
        result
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
            Op::InspectV2 { session } => self
                .previous
                .as_ref()
                .filter(|p| p.detail.session == session)
                .map_or(Reply::Unavailable, |p| Reply::InspectionV2 {
                    last_event_age_ms,
                    inspect: Box::new(p.detail.clone()),
                }),
            // Answered by the relay from the authorized descriptor.
            Op::Capabilities => Reply::Unavailable,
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
                let lease = Lease::new(now, duration_secs, 0, current).limited(None, self.limits);
                self.start_capture(now, id, lease)
            }
            Op::StartCaptureV2 {
                id,
                purpose,
                duration_secs,
                max_events,
                max_bytes,
            } => {
                let limits = CaptureBudget::new(max_events, max_bytes);
                let lease =
                    Lease::new(now, duration_secs, 0, current).limited(Some(purpose), limits);
                self.start_capture(now, id, lease)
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

fn running(leases: &BTreeMap<u64, Lease>, now: Instant) -> Vec<u16> {
    leases
        .values()
        .map(|entry| entry.remaining(now))
        .filter(|remaining| *remaining > 0)
        .collect()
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
    use harw_protocol::endpoint::{
        MAX_CAPTURE_BYTES, MAX_CAPTURE_EVENTS, Observed, SessionInspect, SessionOwner,
    };
    use harw_types::SessionId;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn detail() -> SessionInspect {
        SessionInspect {
            session: SessionId::from_str("session"),
            owner: SessionOwner::Server,
            observed_at: 1,
            attached: Observed::Known {
                value: true,
                age_ms: 0,
            },
            state: Observed::Unknown,
            stage: Observed::Unknown,
            approval: Observed::Unknown,
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        }
    }

    fn projection(start: Instant) -> Projection {
        Projection::new(
            start,
            CaptureBudget::new(MAX_CAPTURE_EVENTS, MAX_CAPTURE_BYTES),
        )
    }

    fn limited(id: u64, purpose: CapturePurpose, max_events: u16) -> Op {
        Op::StartCaptureV2 {
            id,
            purpose,
            duration_secs: 20,
            max_events,
            max_bytes: MAX_CAPTURE_BYTES,
        }
    }

    fn ended(id: u64, state: CaptureState) -> Reply {
        Reply::Capture {
            id,
            remaining_secs: 0,
            state,
        }
    }

    #[test]
    fn a_capture_ends_at_its_own_limit_and_all_end_at_the_grant_limit() {
        use CapturePurpose::{Slow, Stalled};
        let now = Instant::now();
        let mut projection = Projection::new(now, CaptureBudget::new(4, MAX_CAPTURE_BYTES));
        let current: Current = Arc::new(|| true);
        projection.query(now, limited(1, Slow, 2), current.clone());
        projection.query(now, limited(2, Stalled, 4), current.clone());
        projection.query(
            now,
            Op::StartCapture {
                id: 3,
                duration_secs: 20,
            },
            current.clone(),
        );
        assert_eq!(
            projection.running_purposes(now),
            [None, Some(Stalled), Some(Slow)]
        );
        for other in [limited(1, Stalled, 2), limited(1, Slow, 3)] {
            assert_eq!(
                projection.query(now, other, current.clone()),
                Reply::Conflict
            );
        }
        projection.event(now, Stage::Idle);
        projection.event(now, Stage::Idle);
        assert_eq!(
            projection.query(now, limited(1, Slow, 2), current.clone()),
            ended(1, CaptureState::Exhausted)
        );
        assert_eq!(projection.running_purposes(now), [None, Some(Stalled)]);
        projection.event(now, Stage::Idle);
        assert!(projection.tracing());
        projection.event(now, Stage::Idle);
        assert!(!projection.tracing());
        for id in [2, 3] {
            assert_eq!(
                projection.query(now, Op::CaptureStatus { id }, current.clone()),
                ended(id, CaptureState::Exhausted)
            );
        }
        assert_eq!(
            projection.query(now, limited(4, Slow, 1), current.clone()),
            ended(4, CaptureState::Exhausted)
        );
        // Neither a stop nor the deadline changes how it ended.
        assert_eq!(
            projection.query(
                now + Duration::from_secs(30),
                Op::StopCapture { id: 2 },
                current
            ),
            ended(2, CaptureState::Exhausted)
        );
    }

    #[test]
    fn an_exhausted_capture_gets_no_further_progress() {
        let now = Instant::now();
        let mut projection = projection(now);
        let current: Current = Arc::new(|| true);
        let sample = |state, live_position| EndpointSessionSample {
            state,
            attached: true,
            live_position,
            progress: Some(Stage::AnswerProgress),
            milestones: Vec::new(),
            milestone_position: None,
            detail: detail(),
        };
        projection.observe(now, sample(HostedState::Running, 1));
        projection.query(now, limited(1, CapturePurpose::Other, 1), current);
        // The state change takes the last event of this capture.
        projection.observe(now, sample(HostedState::Idle, 2));
        projection.observe(now, sample(HostedState::Idle, 3));
        assert!(!projection.tracing());
        assert!(
            projection
                .events
                .iter()
                .all(|event| event.stage != Stage::AnswerProgress)
        );
    }

    fn milestones(kept: &[(u64, Stage)], position: Option<u64>) -> EndpointSessionSample {
        EndpointSessionSample {
            state: HostedState::Running,
            attached: true,
            live_position: 0,
            progress: None,
            milestones: kept.to_vec(),
            milestone_position: position,
            detail: detail(),
        }
    }

    fn milestones_seen(projection: &Projection) -> Vec<Stage> {
        projection
            .events
            .iter()
            .map(|event| event.stage)
            .filter(|stage| stage.requires_v2())
            .collect()
    }

    #[test]
    fn milestones_come_once_in_order_and_only_from_a_running_capture() {
        let first = (1, Stage::ProviderRequestStarted);
        let second = (2, Stage::ProviderFirstByte);
        let third = (3, Stage::ProviderStreamFinished);
        let now = Instant::now();
        let mut projection = projection(now);
        projection.observe(now, milestones(&[], None));
        projection.query(
            now,
            limited(1, CapturePurpose::Slow, 100),
            Arc::new(|| true),
        );
        projection.observe(now, milestones(&[first], Some(1)));
        assert!(milestones_seen(&projection).is_empty());
        for _ in 0..2 {
            projection.observe(now, milestones(&[first, second, third], Some(3)));
        }
        assert_eq!(milestones_seen(&projection), [second.1, third.1]);
        projection.stop_captures(now);
        projection.observe(now, milestones(&[(4, first.1)], Some(4)));
        assert_eq!(milestones_seen(&projection), [second.1, third.1]);
    }

    #[test]
    fn an_exhausted_capture_gets_no_further_milestone() {
        let now = Instant::now();
        let mut projection = projection(now);
        projection.observe(now, milestones(&[], Some(0)));
        projection.query(now, limited(1, CapturePurpose::Slow, 1), Arc::new(|| true));
        projection.observe(
            now,
            milestones(
                &[
                    (1, Stage::ProviderRequestStarted),
                    (2, Stage::ProviderFirstByte),
                ],
                Some(2),
            ),
        );
        assert!(!projection.tracing());
        assert_eq!(
            milestones_seen(&projection),
            [Stage::ProviderRequestStarted]
        );
    }

    #[test]
    fn a_full_inspection_answers_for_its_own_session_only() {
        let now = Instant::now();
        let mut projection = projection(now);
        let current: Current = Arc::new(|| true);
        let inspect = |session: &str| Op::InspectV2 {
            session: SessionId::from_str(session),
        };
        assert_eq!(
            projection.query(now, inspect("session"), current.clone()),
            Reply::Unavailable
        );
        projection.observe(now, milestones(&[], None));
        assert_eq!(
            projection.query(now, inspect("other"), current.clone()),
            Reply::Unavailable
        );
        let reply = projection.query(now, inspect("session"), current);
        assert!(matches!(reply, Reply::InspectionV2 { .. }));
        assert!(reply.valid_for(&inspect("session")));
    }

    #[test]
    fn a_missing_budget_never_permits_a_capture() {
        let now = Instant::now();
        let mut projection = Projection::new(now, CaptureBudget::default());
        assert_eq!(
            projection.query(
                now,
                Op::StartCapture {
                    id: 1,
                    duration_secs: 20
                },
                Arc::new(|| true)
            ),
            ended(1, CaptureState::Exhausted)
        );
        assert!(!projection.active(now));
    }

    #[test]
    fn viewer_loss_during_setup_never_arms_a_lease() {
        let start = Instant::now();
        let mut projection = projection(start);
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
        let mut projection = projection(start);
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
    fn local_stop_ends_captures_and_keeps_subscriptions() {
        let start = Instant::now();
        let mut projection = projection(start);
        let current: Current = Arc::new(|| true);
        for id in [1, 2] {
            projection.query(
                start,
                Op::StartCapture {
                    id,
                    duration_secs: 20,
                },
                current.clone(),
            );
        }
        projection.query(
            start,
            Op::Subscribe {
                id: 3,
                duration_secs: 30,
                after: 0,
            },
            current.clone(),
        );
        let later = start + Duration::from_secs(5);
        assert_eq!(projection.running_captures(later), [15, 15]);
        assert_eq!(projection.running_subscriptions(later), [25]);
        projection.stop_captures(later);
        assert!(projection.running_captures(later).is_empty());
        assert_eq!(projection.running_subscriptions(later), [25]);
        assert!(!projection.tracing() && projection.active(later));
        // The same request id never restarts a locally stopped capture.
        assert_eq!(
            projection.query(
                later,
                Op::StartCapture {
                    id: 1,
                    duration_secs: 20
                },
                current
            ),
            Reply::Capture {
                id: 1,
                remaining_secs: 0,
                state: CaptureState::Stopped
            }
        );
    }

    #[test]
    fn bounded_buffer_has_a_gap_and_never_resurrects_pre_consent_progress() {
        let now = Instant::now();
        let mut projection = projection(now);
        let current: Current = Arc::new(|| true);
        let sample = |live_position| EndpointSessionSample {
            state: HostedState::Running,
            attached: true,
            live_position,
            progress: Some(Stage::AnswerProgress),
            milestones: Vec::new(),
            milestone_position: None,
            detail: detail(),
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
