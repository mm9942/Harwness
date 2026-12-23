//! A bounded, grant-local projection. Session production never waits for a
//! subscriber. Capture controls sample additional stage metadata only and
//! never change application logging, transcript production or model settings.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use harw_protocol::{
    HostedState,
    endpoint::{
        BUNDLE_FORMAT, BundleCapture, BundleInspection, BundleManifest, CaptureBudget,
        CapturePurpose, CaptureState, CorrelatedPage, CorrelationId, DiagnosticBundle,
        DiagnosticDestination, DiagnosticDomain, DiagnosticEvent, DiagnosticEventV2,
        DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticStage as Stage,
        EndpointKind, LastProgress, MAX_BUNDLE_CAPTURES, MAX_PAGE_EVENTS, Observed, SessionInspect,
    },
};
use harw_session_host::host::EndpointSessionSample;
use harw_types::{ContentDigest, SessionId, TurnId};

use super::super::random_id;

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
    /// The last event before a correlated capture. `None` for any other lease.
    correlated: Option<u64>,
    /// How many captures were started before this one. Their ids are random.
    order: usize,
    /// The last event before this capture and the last one during it.
    after: u64,
    until: u64,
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
            correlated: None,
            order: 0,
            after: 0,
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

/// An event with what only a correlated capture may tell about it.
struct Recorded {
    event: DiagnosticEvent,
    wall_ms: Option<u64>,
    late_ms: Option<u64>,
    turn: Option<TurnId>,
}

impl Recorded {
    fn correlated(
        &self,
        epoch: u64,
        session: Option<&SessionId>,
        id: CorrelationId,
    ) -> DiagnosticEventV2 {
        DiagnosticEventV2 {
            source_epoch: epoch,
            sequence: self.event.sequence,
            elapsed_ms: self.event.elapsed_ms,
            wall_time: self.wall_ms,
            uncertainty_ms: self.late_ms,
            alias: session.map(|session| id.alias(session, self.turn.as_ref())),
            stage: self.event.stage,
        }
    }
}

/// The one bundle under review. It is no capture and records nothing.
struct Frozen {
    digest: ContentDigest,
    bundle: DiagnosticBundle,
    deadline: Instant,
    current: Current,
}

pub(super) struct Projection {
    start: Instant,
    /// Of the grant behind this recording. Nothing is exported while one is 0.
    runtime_epoch: u64,
    revision: u64,
    /// Random name of this recording. 0 if there is none, and then no
    /// correlated capture can be read.
    epoch: u64,
    recent: VecDeque<Instant>,
    events: VecDeque<Recorded>,
    total: u64,
    dropped: u64,
    previous: Option<EndpointSessionSample>,
    last_event: Option<Instant>,
    /// Both as of the latest sample. They leave as a keyed alias only.
    session: Option<SessionId>,
    turn: Option<TurnId>,
    /// The latest sample and its distance to the one before. A change may have
    /// happened at any time in between.
    observed: Option<Instant>,
    late_ms: Option<u64>,
    subscriptions: BTreeMap<u64, Lease>,
    captures: BTreeMap<u64, Lease>,
    /// The budget of the whole grant, as granted and what is left of it.
    limits: CaptureBudget,
    budget: CaptureBudget,
    frozen: Option<Frozen>,
}

impl Projection {
    pub(super) fn new(start: Instant, budget: CaptureBudget) -> Self {
        Self {
            start,
            runtime_epoch: 0,
            revision: 0,
            epoch: random_id().unwrap_or_default(),
            recent: VecDeque::new(),
            events: VecDeque::new(),
            total: 0,
            dropped: 0,
            previous: None,
            last_event: None,
            session: None,
            turn: None,
            observed: None,
            late_ms: None,
            subscriptions: BTreeMap::new(),
            captures: BTreeMap::new(),
            limits: budget,
            budget,
            frozen: None,
        }
    }

    pub(super) fn named(mut self, runtime_epoch: u64, revision: u64) -> Self {
        self.runtime_epoch = runtime_epoch;
        self.revision = revision;
        self
    }

    /// Also true while a bundle is frozen, so that sampling goes on until it
    /// is removed.
    pub(super) fn active(&mut self, now: Instant) -> bool {
        if self
            .frozen
            .as_ref()
            .is_some_and(|frozen| now >= frozen.deadline || !(frozen.current)())
        {
            self.frozen = None;
        }
        for entry in self
            .subscriptions
            .values_mut()
            .chain(self.captures.values_mut())
        {
            entry.expire(now);
        }
        self.tracing()
            || self.frozen.is_some()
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
    fn charge(&mut self, recorded: &Recorded) {
        if !self.tracing() {
            return;
        }
        let (epoch, session) = (self.epoch, self.session.as_ref());
        let longer = |id| recorded.correlated(epoch, session, id);
        // The longer form counts for the grant as soon as one capture gets it.
        let id = self
            .captures
            .iter()
            .filter(|(_, lease)| {
                lease.state == CaptureState::Active && lease.correlated.is_some()
            })
            .find_map(|(id, _)| CorrelationId::new(*id));
        match id {
            Some(id) => self.budget.charge(&longer(id)),
            None => self.budget.charge(&recorded.event),
        }
        for (id, lease) in &mut self.captures {
            if lease.state == CaptureState::Active {
                lease.until = recorded.event.sequence;
                match lease.correlated.and(CorrelationId::new(*id)) {
                    Some(id) => lease.left.charge(&longer(id)),
                    None => lease.left.charge(&recorded.event),
                }
                if lease.exceeds(&self.budget) || lease.exceeds(&lease.left) {
                    lease.end(CaptureState::Exhausted);
                }
            }
        }
    }

    fn event(&mut self, now: Instant, stage: Stage) {
        let recorded = Recorded {
            event: DiagnosticEvent {
                sequence: self.total.saturating_add(1),
                stage,
                elapsed_ms: millis(now.saturating_duration_since(self.start)),
            },
            wall_ms: wall_ms(),
            late_ms: self.late_ms,
            turn: self.turn.clone(),
        };
        self.charge(&recorded);
        if self.events.len() == RETAINED {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.total = recorded.event.sequence;
        self.events.push_back(recorded);
        self.last_event = Some(now);
    }

    pub(super) fn observe(&mut self, now: Instant, sample: EndpointSessionSample) {
        self.late_ms = self
            .observed
            .replace(now)
            .map(|before| millis(now.saturating_duration_since(before)));
        self.turn.clone_from(&sample.turn);
        self.session = Some(sample.detail.session.clone());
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
            .is_some_and(|first| first.event.sequence > after.saturating_add(1));
        let events: Vec<_> = self
            .events
            .iter()
            .map(|recorded| recorded.event)
            .filter(|e| e.sequence > after)
            .take(MAX_PAGE_EVENTS)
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

    /// Only events after `first`, the last one before the capture. The time
    /// before is described by one latest stage and its age, nothing else.
    fn correlated(
        &self,
        now: Instant,
        id: CorrelationId,
        first: u64,
        after: u64,
        remaining_secs: u16,
    ) -> Reply {
        let Some(sample) = self.previous.as_ref().filter(|_| self.epoch != 0) else {
            return Reply::Unavailable;
        };
        let session = self.session.as_ref();
        let (cursor, gap, events) = if after > self.total {
            (self.total, true, Vec::new())
        } else {
            let from = after.max(first);
            let gap = self
                .events
                .front()
                .is_some_and(|first| first.event.sequence > from.saturating_add(1));
            let events: Vec<_> = self
                .events
                .iter()
                .filter(|recorded| recorded.event.sequence > from)
                .take(MAX_PAGE_EVENTS)
                .map(|recorded| recorded.correlated(self.epoch, session, id))
                .collect();
            let cursor = events.last().map_or(from, |event| event.sequence);
            (cursor, gap, events)
        };
        Reply::Correlated {
            page: Box::new(CorrelatedPage {
                id,
                source_epoch: self.epoch,
                elapsed_ms: millis(now.saturating_duration_since(self.start)),
                session: session.map(|session| id.alias(session, None)),
                last: LastProgress {
                    ui: Observed::Unknown,
                    stream: Observed::Unknown,
                    server: latest(&sample.detail),
                },
                cursor,
                gap,
                remaining_secs,
                events,
            }),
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
                || prior.correlated.is_some() != lease.correlated.is_some()
            {
                return Reply::Conflict;
            }
            return capture(id, prior, now);
        }
        if self.captures.len() >= MAX_HANDLES || count(&self.captures) >= 4 {
            return Reply::Busy;
        }
        if lease.exceeds(&self.budget) || lease.exceeds(&lease.left) {
            lease.end(CaptureState::Exhausted);
        }
        lease.order = self.captures.len();
        lease.after = self.total;
        lease.until = self.total;
        let result = capture(id, &lease, now);
        self.captures.insert(id, lease);
        result
    }

    /// Without ids, everything readable now and the latest captures. An
    /// unknown id freezes nothing.
    fn freeze(
        &self,
        now: Instant,
        ids: &[u64],
        destination: DiagnosticDestination,
        retention_secs: u16,
        current: Current,
    ) -> Option<Frozen> {
        if self.runtime_epoch == 0 || self.revision == 0 {
            return None;
        }
        let leases: Vec<&Lease> = if ids.is_empty() {
            let mut known: Vec<_> = self.captures.values().collect();
            known.sort_by_key(|lease| lease.order);
            known.split_off(known.len().saturating_sub(MAX_BUNDLE_CAPTURES))
        } else {
            ids.iter()
                .map(|id| self.captures.get(id))
                .collect::<Option<_>>()?
        };
        let events = self
            .events
            .iter()
            .map(|recorded| recorded.event)
            .filter(|event| {
                ids.is_empty()
                    || leases.iter().any(|lease| {
                        event.sequence > lease.after && event.sequence <= lease.until
                    })
            })
            .collect();
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            runtime_epoch: self.runtime_epoch,
            grant_revision: self.revision,
            created_at: wall_ms().filter(|ms| *ms != 0),
            elapsed_ms: millis(now.saturating_duration_since(self.start)),
            destination,
            retention_secs,
            captures: leases
                .iter()
                .map(|lease| BundleCapture {
                    purpose: lease.purpose,
                    state: lease.state,
                    after: lease.after,
                    until: lease.until,
                    complete: false,
                })
                .collect(),
            dropped: self.dropped,
            omitted: 0,
            gap: false,
        };
        let inspection = self
            .previous
            .as_ref()
            .map(|sample| BundleInspection::from(&sample.detail));
        let bundle = DiagnosticBundle::fit(manifest, inspection, events)?;
        Some(Frozen {
            digest: bundle.digest()?,
            bundle,
            deadline: now + Duration::from_secs(u64::from(retention_secs)),
            current,
        })
    }

    /// Exactly the bundle which was reviewed, as often as it is asked for.
    fn exported(&self, digest: ContentDigest) -> Reply {
        self.frozen
            .as_ref()
            .filter(|frozen| frozen.digest == digest)
            .map_or(Reply::Unavailable, |frozen| Reply::Bundle {
                digest,
                bundle: Box::new(frozen.bundle.clone()),
            })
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
            Op::StartCorrelated {
                id,
                purpose,
                duration_secs,
                max_events,
                max_bytes,
            } => {
                let limits = CaptureBudget::new(max_events, max_bytes);
                let mut lease =
                    Lease::new(now, duration_secs, 0, current).limited(Some(purpose), limits);
                lease.correlated = Some(self.total);
                self.start_capture(now, id.get(), lease)
            }
            Op::ReadCorrelated { id, after } => {
                let Some((lease, first)) = self
                    .captures
                    .get(&id.get())
                    .and_then(|lease| lease.correlated.map(|first| (lease, first)))
                else {
                    return Reply::Unavailable;
                };
                if lease.state != CaptureState::Active {
                    return capture(id.get(), lease, now);
                }
                self.correlated(now, id, first, after, lease.remaining(now))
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
            Op::BundlePreview {
                captures,
                destination,
                retention_secs,
            } => {
                self.frozen = self.freeze(now, &captures, destination, retention_secs, current);
                self.frozen
                    .as_ref()
                    .map(|frozen| frozen.digest)
                    .map_or(Reply::Unavailable, |digest| self.exported(digest))
            }
            Op::BundleExport { digest } => self.exported(digest),
        }
    }
}

/// The latest known step of the session. While a turn runs, a younger model
/// request says more than the step before it.
fn latest(detail: &SessionInspect) -> Observed<Stage> {
    let running = detail.stage.value().is_none_or(|stage| {
        matches!(
            stage,
            Stage::TurnStarted | Stage::AnswerProgress | Stage::ReasoningProgress
        )
    });
    match detail.provider_stage {
        Observed::Known { age_ms, .. }
            if running && detail.stage.age_ms().is_none_or(|age| age_ms < age) =>
        {
            detail.provider_stage
        }
        _ => detail.stage,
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

fn wall_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(millis)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::endpoint::{
        MAX_CAPTURE_BYTES, MAX_CAPTURE_EVENTS, MAX_EVENT_BYTES, MAX_EVENT_V2_BYTES, SessionOwner,
    };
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
            turn: None,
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
                .all(|recorded| recorded.event.stage != Stage::AnswerProgress)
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
            turn: None,
        }
    }

    fn milestones_seen(projection: &Projection) -> Vec<Stage> {
        projection
            .events
            .iter()
            .map(|recorded| recorded.event.stage)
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
            turn: None,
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
                .any(|e| e.event.stage == Stage::AnswerProgress)
        );
        projection.observe(now, sample(11));
        assert!(
            projection
                .events
                .iter()
                .any(|e| e.event.stage == Stage::AnswerProgress)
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

    fn correlation(value: u64) -> Result<CorrelationId, &'static str> {
        CorrelationId::new(value).ok_or("zero")
    }

    fn compare(id: CorrelationId, max_events: u16, max_bytes: u32) -> Op {
        Op::StartCorrelated {
            id,
            purpose: CapturePurpose::Stalled,
            duration_secs: 20,
            max_events,
            max_bytes,
        }
    }

    fn progress(live_position: u32, turn: &TurnId) -> EndpointSessionSample {
        EndpointSessionSample {
            live_position,
            progress: Some(Stage::AnswerProgress),
            turn: Some(turn.clone()),
            ..milestones(&[], None)
        }
    }

    fn read(projection: &mut Projection, now: Instant, id: CorrelationId, after: u64) -> Reply {
        let operation = Op::ReadCorrelated { id, after };
        let reply = projection.query(now, operation.clone(), Arc::new(|| true));
        assert!(reply.valid_for(&operation));
        reply
    }

    fn page(reply: Reply) -> Result<CorrelatedPage, &'static str> {
        match reply {
            Reply::Correlated { page } => Ok(*page),
            _ => Err("no page"),
        }
    }

    #[test]
    fn a_correlated_page_starts_with_its_capture() -> Result<(), &'static str> {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut projection = projection(start);
        let current: Current = Arc::new(|| true);
        let id = correlation(7)?;
        let turn = TurnId::from_str("turn");
        assert_eq!(
            projection.query(
                start,
                Op::ReadCorrelated { id, after: 0 },
                current.clone()
            ),
            Reply::Unavailable
        );
        projection.observe(start, progress(1, &turn));
        assert_eq!(projection.events[0].late_ms, None);
        let before = projection.total;
        projection.query(at(100), compare(id, 100, MAX_CAPTURE_BYTES), current);

        let empty = page(read(&mut projection, at(100), id, 0))?;
        assert_eq!((empty.cursor, empty.events.len()), (before, 0));
        assert!(!empty.gap);

        projection.observe(at(400), progress(2, &turn));
        let first = page(read(&mut projection, at(450), id, before))?;
        assert_eq!(first.elapsed_ms, 450);
        assert_eq!(first.source_epoch, projection.epoch);
        assert_eq!(first.events.len(), 1);
        let event = first.events[0];
        assert_eq!(
            (event.stage, event.elapsed_ms, event.uncertainty_ms),
            (Stage::AnswerProgress, 400, Some(400))
        );
        let session = SessionId::from_str("session");
        assert_eq!(event.alias, Some(id.alias(&session, Some(&turn))));
        assert_eq!(first.session, Some(id.alias(&session, None)));

        // A cursor from another recording is a gap, not an error.
        let foreign = page(read(&mut projection, at(450), id, 99))?;
        assert!(foreign.gap && foreign.events.is_empty());
        assert_eq!(foreign.cursor, projection.total);
        Ok(())
    }

    #[test]
    fn a_frozen_turn_shows_its_last_step_without_any_event() -> Result<(), &'static str> {
        let now = Instant::now();
        let mut projection = projection(now);
        let id = correlation(7)?;
        let known = |value, age_ms| Observed::Known { value, age_ms };
        let mut sample = progress(1, &TurnId::from_str("turn"));
        sample.detail.stage = known(Stage::AnswerProgress, 90_000);
        projection.observe(now, sample.clone());
        projection.query(
            now,
            compare(id, 100, MAX_CAPTURE_BYTES),
            Arc::new(|| true),
        );
        projection.observe(now, sample.clone());
        let frozen = page(read(&mut projection, now, id, 0))?;
        assert!(frozen.events.is_empty());
        assert_eq!(frozen.last.server, sample.detail.stage);
        assert_eq!(frozen.last.ui, Observed::Unknown);
        assert_eq!(frozen.last.stream, Observed::Unknown);

        let request = known(Stage::ProviderRequestStarted, 60_000);
        for (stage, provider, expected) in [
            (sample.detail.stage, request, request),
            (known(Stage::AnswerProgress, 5), request, known(Stage::AnswerProgress, 5)),
            (Observed::Unknown, request, request),
            (known(Stage::Idle, 90_000), request, known(Stage::Idle, 90_000)),
            (Observed::Unknown, Observed::Unknown, Observed::Unknown),
        ] {
            sample.detail.stage = stage;
            sample.detail.provider_stage = provider;
            assert_eq!(latest(&sample.detail), expected);
        }
        Ok(())
    }

    #[test]
    fn an_ended_correlated_capture_answers_with_its_state() -> Result<(), &'static str> {
        let now = Instant::now();
        let mut projection = projection(now);
        let current: Current = Arc::new(|| true);
        let (id, plain) = (correlation(7)?, correlation(8)?);
        projection.observe(now, progress(1, &TurnId::from_str("turn")));
        projection.query(now, compare(id, 100, MAX_CAPTURE_BYTES), current.clone());
        projection.query(now, limited(8, CapturePurpose::Stalled, 100), current.clone());
        // The number of one kind never names a capture of the other.
        for other in [
            limited(7, CapturePurpose::Stalled, 100),
            compare(plain, 100, MAX_CAPTURE_BYTES),
        ] {
            assert_eq!(
                projection.query(now, other, current.clone()),
                Reply::Conflict
            );
        }
        assert_eq!(read(&mut projection, now, plain, 0), Reply::Unavailable);
        assert_eq!(
            projection.query(now, Op::StopCapture { id: 7 }, current),
            ended(7, CaptureState::Stopped)
        );
        assert_eq!(
            read(&mut projection, now, id, 0),
            ended(7, CaptureState::Stopped)
        );
        Ok(())
    }

    #[test]
    fn a_correlated_capture_never_exceeds_a_budget() -> Result<(), &'static str> {
        let now = Instant::now();
        let id = correlation(7)?;
        let limit = 3 * MAX_EVENT_V2_BYTES;
        for (granted, wanted) in [(limit, MAX_CAPTURE_BYTES), (MAX_CAPTURE_BYTES, limit)] {
            let mut projection =
                Projection::new(now, CaptureBudget::new(MAX_CAPTURE_EVENTS, granted));
            projection.observe(now, progress(1, &TurnId::from_str("turn")));
            let before = projection.events.len();
            projection.query(now, compare(id, 100, wanted), Arc::new(|| true));
            let mut position = 1;
            while projection.tracing() {
                position += 1;
                projection.observe(now, progress(position, &TurnId::from_str("turn")));
            }
            let session = SessionId::from_str("session");
            let recorded: usize = projection
                .events
                .iter()
                .skip(before)
                .map(|event| {
                    serde_json::to_vec(&event.correlated(projection.epoch, Some(&session), id))
                        .map(|encoded| encoded.len())
                })
                .sum::<Result<_, _>>()
                .map_err(|_| "event")?;
            assert!(recorded > 0 && recorded <= limit as usize);
        }
        // Enough for a plain event only.
        let mut projection = Projection::new(now, CaptureBudget::new(9, MAX_EVENT_BYTES));
        assert_eq!(
            projection.query(
                now,
                compare(id, 9, MAX_CAPTURE_BYTES),
                Arc::new(|| true)
            ),
            ended(7, CaptureState::Exhausted)
        );
        Ok(())
    }

    fn preview(captures: Vec<u64>) -> Op {
        Op::BundlePreview {
            captures,
            destination: DiagnosticDestination::File,
            retention_secs: 30,
        }
    }

    /// Ask for a bundle or its export and check it like the relay does.
    fn bundle(
        projection: &mut Projection,
        now: Instant,
        op: Op,
        current: &Current,
    ) -> Option<(ContentDigest, DiagnosticBundle)> {
        let reply = projection.query(now, op.clone(), Arc::clone(current));
        assert!(reply.valid_for(&op));
        match reply {
            Reply::Bundle { digest, bundle } => Some((digest, *bundle)),
            _ => None,
        }
    }

    #[test]
    fn only_the_reviewed_bundle_is_exported_until_its_deadline() -> Result<(), &'static str> {
        let start = Instant::now();
        let mut projection = projection(start).named(3, 9);
        let alive = Arc::new(AtomicBool::new(true));
        let current: Current = {
            let alive = Arc::clone(&alive);
            Arc::new(move || alive.load(Ordering::Acquire))
        };
        let empty =
            bundle(&mut projection, start, preview(Vec::new()), &current).ok_or("empty")?;
        assert_eq!(empty.1.inspection, None);
        assert!(!empty.1.manifest.gap && empty.1.events.is_empty());

        projection.observe(start, progress(1, &TurnId::from_str("private-turn")));
        let reviewed =
            bundle(&mut projection, start, preview(Vec::new()), &current).ok_or("bundle")?;
        let export = |digest| Op::BundleExport { digest };
        // A new preview replaces the one before.
        assert_eq!(
            bundle(&mut projection, start, export(empty.0), &current),
            None
        );
        let manifest = &reviewed.1.manifest;
        assert_eq!((manifest.runtime_epoch, manifest.grant_revision), (3, 9));
        let text = reviewed.1.document().ok_or("document")?;
        assert!(!text.contains("private") && !text.contains("\"session\""));

        // It neither records nor changes with later events.
        assert!(projection.active(start) && !projection.tracing());
        projection.stop_captures(start);
        projection.event(start, Stage::Idle);
        for _ in 0..2 {
            assert_eq!(
                bundle(&mut projection, start, export(reviewed.0), &current),
                Some(reviewed.clone())
            );
        }
        let late = start + Duration::from_secs(30);
        assert_eq!(
            bundle(&mut projection, late, export(reviewed.0), &current),
            None
        );
        assert!(!projection.active(late));

        let again = bundle(&mut projection, start, preview(Vec::new()), &current).ok_or("again")?;
        assert_ne!(again.0, reviewed.0);
        alive.store(false, Ordering::Release);
        let other: Current = Arc::new(|| true);
        assert_eq!(
            bundle(&mut projection, start, export(again.0), &other),
            None
        );
        assert!(!projection.active(start));
        Ok(())
    }

    #[test]
    fn a_bundle_covers_exactly_the_chosen_captures() -> Result<(), &'static str> {
        let now = Instant::now();
        let mut projection = projection(now).named(3, 9);
        let current: Current = Arc::new(|| true);
        projection.event(now, Stage::Idle);
        projection.query(now, limited(8, CapturePurpose::Slow, 2), current.clone());
        for _ in 0..3 {
            projection.event(now, Stage::Idle);
        }
        projection.query(now, limited(5, CapturePurpose::Other, 9), current.clone());
        projection.event(now, Stage::Idle);

        let (_, chosen) =
            bundle(&mut projection, now, preview(vec![8]), &current).ok_or("chosen")?;
        let sequences = |bundle: &DiagnosticBundle| {
            let events = bundle.events.iter();
            events.map(|event| event.sequence).collect::<Vec<_>>()
        };
        assert_eq!(sequences(&chosen), [2, 3]);
        assert_eq!(
            chosen.manifest.captures,
            [BundleCapture {
                purpose: Some(CapturePurpose::Slow),
                state: CaptureState::Exhausted,
                after: 1,
                until: 3,
                complete: true,
            }]
        );
        assert!(!chosen.manifest.gap);

        // Without a choice everything, with the captures as they started.
        let (_, all) = bundle(&mut projection, now, preview(Vec::new()), &current).ok_or("all")?;
        assert_eq!(sequences(&all), [1, 2, 3, 4, 5]);
        let ranges: Vec<_> = all
            .manifest
            .captures
            .iter()
            .map(|row| (row.after, row.until))
            .collect();
        assert_eq!(ranges, [(1, 3), (4, 5)]);

        // An unknown capture leaves nothing frozen, also not the last one.
        assert_eq!(
            bundle(&mut projection, now, preview(vec![8, 6]), &current),
            None
        );
        assert!(projection.frozen.is_none());

        for _ in 0..RETAINED {
            projection.event(now, Stage::Idle);
        }
        let (_, lost) = bundle(&mut projection, now, preview(vec![8]), &current).ok_or("lost")?;
        assert!(lost.events.is_empty() && lost.manifest.gap);
        assert!(!lost.manifest.captures[0].complete && lost.manifest.dropped > 0);
        Ok(())
    }

    #[test]
    fn a_recording_without_its_grant_exports_nothing() {
        let now = Instant::now();
        let current: Current = Arc::new(|| true);
        for (runtime_epoch, revision) in [(0, 0), (0, 9), (3, 0)] {
            let mut projection = projection(now).named(runtime_epoch, revision);
            assert_eq!(
                bundle(&mut projection, now, preview(Vec::new()), &current),
                None
            );
            assert!(!projection.active(now));
        }
    }
}
