//! Owner-mediated workbench handoff. [`ReviewVisit`] is a single-use read
//! without a subscription or capture. [`InvestigationVisit`] reads for an
//! assistant under the owner's lasting grant. Only there is a capture, only
//! with its own approval, and it is bounded and stopped on every way out.
//! Neither exposes an invitation, a control surface or a reconnect.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::endpoint::{
    CapturePurpose, CaptureState, CorrelationId, DiagnosticDomain, DiagnosticRequester,
    DiagnosticStage, EndpointKind, EndpointPresence, EndpointRef, MAX_PAGE_EVENTS,
};
use harw_types::{ContentDigest, NodeId};
use harwness_sdk::{Finding, SdkError, SourceState, SourceView, merge_sources};
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout, timeout_at};

use super::{
    BUNDLE_SLACK_SECS, CHANGED, Call, CaptureOptions, Client, Compared, DISABLED, Detail,
    DiagnosticViewer, Endpoint, INVALID, LOST, Limits, Listing, Op, Reply, Row, SessionId,
    UNSUPPORTED, Waiting, inspect, message, random_id, start,
};

/// Reserve this much after the last read, so that a capture is stopped.
pub(crate) const CLEANUP: Duration = Duration::from_secs(8);
/// At most two requests end a capture.
const STOP: Duration = Duration::from_secs(4);
/// A shorter capture shows nothing.
const MIN_CAPTURE_SECS: u16 = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum OwnerRead {
    Status,
    Progress,
    Session { session: SessionId },
}

impl OwnerRead {
    fn request(&self) -> Op {
        match self {
            Self::Status => Op::Status,
            Self::Progress => Op::Snapshot { after: 0 },
            Self::Session { session } => Op::Inspect {
                session: session.clone(),
            },
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AuthorizedEndpoint {
    enrollment: ContentDigest,
    pub(crate) viewer: DiagnosticViewer,
    pub(crate) target: EndpointRef,
    pub(crate) kind: EndpointKind,
    pub(crate) domain: DiagnosticDomain,
    capture_capability: bool,
    pub(crate) read: OwnerRead,
}

pub(crate) struct ReviewVisit {
    client: Client,
    handle: String,
    endpoint: Endpoint,
    pub(crate) scope: AuthorizedEndpoint,
    pub(crate) until: Instant,
}

fn deadline(start: Instant, secs: u16) -> Result<Instant, String> {
    // Descriptors expose whole seconds only. Allow for rounding and the
    // duration of the entire directory request, including the return path.
    start
        .checked_add(Duration::from_secs(u64::from(secs.saturating_sub(1))))
        .filter(|value| *value > Instant::now())
        .ok_or_else(|| CHANGED.into())
}

impl ReviewVisit {
    pub(crate) async fn open(
        home: &Path,
        alias: &str,
        handle: &str,
        read: OwnerRead,
    ) -> Result<Self, String> {
        let client = Client::connect(home, alias).await?;
        let start = Instant::now();
        let mut entries = client
            .directory()
            .await?
            .into_iter()
            .filter(|(id, _)| id == handle);
        let (handle, endpoint) = entries.next().ok_or(CHANGED)?;
        let viewer = client
            .visit
            .viewer()
            .filter(|v| v.valid())
            .cloned()
            .ok_or(CHANGED)?;
        if entries.next().is_some() || !endpoint.allows(&read.request()) {
            return Err(CHANGED.into());
        }
        let scope = AuthorizedEndpoint {
            enrollment: ContentDigest::of(client.binding.as_bytes()),
            viewer,
            target: endpoint.target.clone(),
            kind: endpoint.kind,
            domain: endpoint.domain,
            capture_capability: endpoint.allow_capture,
            read,
        };
        let until = deadline(start, endpoint.remaining_secs)?;
        Ok(Self {
            client,
            handle,
            endpoint,
            scope,
            until,
        })
    }

    pub(crate) async fn refresh(&mut self) -> Result<(), String> {
        if Instant::now() >= self.until {
            return Err(CHANGED.into());
        }
        let start = Instant::now();
        let mut entries = self
            .client
            .directory()
            .await?
            .into_iter()
            .filter(|(id, _)| id == &self.handle);
        let (_, live) = entries.next().ok_or(CHANGED)?;
        if entries.next().is_some()
            || self.client.visit.viewer() != Some(&self.scope.viewer)
            || live.target != self.scope.target
            || live.kind != self.scope.kind
            || live.domain != self.scope.domain
            || live.allow_capture != self.scope.capture_capability
            || !live.allows(&self.scope.read.request())
        {
            return Err(CHANGED.into());
        }
        self.until = self.until.min(deadline(start, live.remaining_secs)?);
        if Instant::now() >= self.until {
            return Err(CHANGED.into());
        }
        self.endpoint = live;
        Ok(())
    }

    /// The caller has consumed a single owner approval under the selected
    /// notebook lock. Never allow more than one query for this visit.
    pub(crate) async fn read_once(
        mut self,
    ) -> Result<(AuthorizedEndpoint, Instant, Reply), String> {
        if Instant::now() >= self.until {
            return Err(CHANGED.into());
        }
        let request = self.scope.read.request();
        let reply = self.client.query(&self.endpoint, request.clone()).await?;
        if !reply.valid_for(&request) {
            return Err(CHANGED.into());
        }
        self.refresh().await?;
        Ok((self.scope, self.until, reply))
    }
}

/// Names one source of a lasting grant of the owner. It stays the same over
/// every reconnect and never fits another source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum EndpointPin {
    /// The handle of a standing grant. It covers the gateway, the viewer, the
    /// phone, the domain and the capture right.
    Phone { handle: String },
    /// The handle of a server changes with each share, so this names the
    /// pinned gateway and its node.
    Server {
        enrollment: ContentDigest,
        node: NodeId,
    },
}

impl EndpointPin {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Phone { handle } => {
                handle.len() == 32
                    && handle
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }
            Self::Server { node, .. } => {
                !node.as_str().trim().is_empty() && node.as_str().len() <= 128
            }
        }
    }

    pub(crate) const fn kind(&self) -> EndpointKind {
        match self {
            Self::Phone { .. } => EndpointKind::Android,
            Self::Server { .. } => EndpointKind::Server,
        }
    }
}

/// Why a source gave no answer. A closed name, never the text of an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    Offline,
    /// Connected, but the app does not answer.
    Asleep,
    /// Just connecting, or connected again since the list was read.
    Starting,
    NotConnected,
    NotShared,
    /// The source or the owner does not allow this now.
    Refused,
    Busy,
    Unsupported,
    TimedOut,
    /// The connection failed or an answer got lost.
    Lost,
    Unknown,
}

impl Failure {
    fn of(error: &str) -> Self {
        match error {
            LOST => Self::Lost,
            CHANGED => Self::NotShared,
            UNSUPPORTED => Self::Unsupported,
            INVALID | DISABLED => Self::Refused,
            _ if error == message(SdkError::RemoteCall(Call::Busy)) => Self::Busy,
            _ => Self::Unknown,
        }
    }

    fn answered(reply: &Reply) -> Option<Self> {
        match reply {
            Reply::Busy => Some(Self::Busy),
            Reply::Unavailable | Reply::Conflict => Some(Self::Refused),
            _ => None,
        }
    }

    /// The same rules as in `waiting_text`.
    fn waiting(waiting: &Waiting) -> Self {
        let seen = waiting.seen.as_ref().map(|detail| detail.presence);
        match (seen, waiting.grant.target.is_some()) {
            (Some(EndpointPresence::Offline), _) => Self::Offline,
            (Some(EndpointPresence::Suspended | EndpointPresence::Unknown), _) => Self::Asleep,
            (Some(EndpointPresence::Starting | EndpointPresence::Reachable), _) | (None, true) => {
                Self::Starting
            }
            (None, false) => Self::NotConnected,
        }
    }
}

fn pin_of(binding: &str, listing: &Listing, handle: &str) -> Result<EndpointPin, String> {
    let phone = || EndpointPin::Phone {
        handle: handle.to_owned(),
    };
    if listing.waiting.iter().any(|row| row.handle == handle) {
        return Ok(phone());
    }
    let mut rows = listing
        .rows
        .iter()
        .filter(|row| row.handle.as_deref() == Some(handle));
    let (Some(row), None) = (rows.next(), rows.next()) else {
        return Err(CHANGED.into());
    };
    match row.endpoint.kind {
        EndpointKind::Server => Ok(EndpointPin::Server {
            enrollment: ContentDigest::of(binding.as_bytes()),
            node: row.endpoint.target.node.clone(),
        }),
        EndpointKind::Android if row.standing.is_some() => Ok(phone()),
        EndpointKind::Android => Err(
            "Diese Handyfreigabe ist befristet. Auf dem Handy eine dauerhafte Freigabe für dieses Gerät erteilen und erneut auflisten."
                .into(),
        ),
    }
}

/// The one reachable row behind a pin.
fn find<'a>(binding: &str, listing: &'a Listing, pin: &EndpointPin) -> Result<&'a Row, Failure> {
    let mut rows = listing.rows.iter().filter(|row| match pin {
        EndpointPin::Phone { handle } => {
            row.standing.is_some() && row.handle.as_ref() == Some(handle)
        }
        EndpointPin::Server { enrollment, node } => {
            row.handle.is_some()
                && row.endpoint.kind == EndpointKind::Server
                && row.endpoint.target.node == *node
                && *enrollment == ContentDigest::of(binding.as_bytes())
        }
    });
    match (rows.next(), rows.next()) {
        (Some(row), None) => Ok(row),
        (Some(_), Some(_)) => Err(Failure::Refused),
        (None, _) => Err(absent(listing, pin)),
    }
}

/// Only a complete list proves that a grant is missing.
fn absent(listing: &Listing, pin: &EndpointPin) -> Failure {
    let complete = match pin {
        EndpointPin::Phone { handle } => {
            if let Some(waiting) = listing.waiting.iter().find(|row| row.handle == *handle) {
                return Failure::waiting(waiting);
            }
            listing.standing_known
        }
        EndpointPin::Server { .. } => !listing.truncated,
    };
    if complete {
        Failure::NotShared
    } else {
        Failure::Unknown
    }
}

/// What a newer list says about a read without an answer.
fn explained(
    binding: &str,
    listing: &Listing,
    pin: &EndpointPin,
    prior: &Row,
    read: &OwnerRead,
    failure: Failure,
) -> Failure {
    let live = match find(binding, listing, pin) {
        Ok(live) => live,
        Err(Failure::Unknown) => return failure,
        Err(other) => return other,
    };
    let same = live.endpoint.target == prior.endpoint.target;
    match pin.kind() {
        // A silent phone stays listed until its heartbeat lapses.
        EndpointKind::Android if same => Failure::Asleep,
        EndpointKind::Android => Failure::Starting,
        // The share still exists, but it covers another session.
        EndpointKind::Server if same && matches!(read, OwnerRead::Session { .. }) => failure,
        EndpointKind::Server if same => Failure::Lost,
        EndpointKind::Server => Failure::Unknown,
    }
}

fn allows(row: &Row, operation: &Op) -> bool {
    match &row.detail {
        Some(detail) => detail.allows(operation),
        None => row.endpoint.allows(operation),
    }
}

/// Both sources of a comparison with their places in the grant.
type Pair<'a> = [(usize, &'a Row, &'a Detail); 2];

/// A server and a phone that shows what it displays, both recordable.
fn comparable<'a>(rows: &[(usize, &'a Row)]) -> Option<Pair<'a>> {
    let pick = |kind: EndpointKind| {
        rows.iter().find_map(|(place, row)| {
            let detail = row.detail.as_ref()?;
            (row.endpoint.kind == kind
                && (kind == EndpointKind::Server || row.endpoint.domain == DiagnosticDomain::Ui)
                && detail.protocol >= 2
                && detail.rights.capture)
                .then_some((*place, *row, detail))
        })
    };
    Some([pick(EndpointKind::Server)?, pick(EndpointKind::Android)?])
}

/// The one source of a capture without a comparison. The server knows more.
fn recordable<'a>(rows: &[(usize, &'a Row)]) -> Option<(usize, &'a Row)> {
    let subscribe = Op::Subscribe {
        id: 1,
        after: 0,
        duration_secs: 1,
    };
    [EndpointKind::Server, EndpointKind::Android]
        .into_iter()
        .find_map(|kind| {
            rows.iter().copied().find(|(_, row)| {
                row.endpoint.kind == kind && row.endpoint.allow_capture && allows(row, &subscribe)
            })
        })
}

/// The approved time, cut to the share and to what is left of the
/// investigation.
fn capture_secs(row: &Row, approved: u16, left: Duration) -> u16 {
    let left = u16::try_from(left.as_secs()).unwrap_or(u16::MAX);
    row.fitting(approved)
        .min(
            row.endpoint
                .remaining_secs
                .saturating_sub(BUNDLE_SLACK_SECS),
        )
        .min(left)
}

/// What a capture on one visit can show, the most useful last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CaptureFit {
    Nothing,
    Phone,
    Server,
    Both,
}

/// What a capture of one source recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CapturedSteps {
    pub(crate) source: usize,
    pub(crate) latest: Option<DiagnosticStage>,
    /// Steps are missing, or the limit of the share was reached.
    pub(crate) incomplete: bool,
}

/// The result of one capture. Sources are named by their place among the
/// given pins.
#[derive(Default)]
pub(crate) struct CaptureOutcome {
    pub(crate) failures: Vec<(usize, Failure)>,
    /// The finding, and whether both show the same chat. `None` is unknown.
    pub(crate) comparison: Option<(Finding, Option<bool>)>,
    pub(crate) steps: Option<CapturedSteps>,
}

impl CaptureOutcome {
    fn failed(place: usize, failure: Failure) -> Self {
        Self {
            failures: vec![(place, failure)],
            ..Self::default()
        }
    }
}

async fn within<T>(
    until: Instant,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, Failure> {
    match timeout_at(until.into(), work).await {
        Ok(done) => done.map_err(|error| Failure::of(&error)),
        Err(_) => Err(Failure::TimedOut),
    }
}

/// One visit that reads for an assistant. The host was told so before it
/// named any source. Dropping it ends what is still open.
pub(crate) struct InvestigationVisit {
    client: Client,
    listing: Listing,
}

impl InvestigationVisit {
    /// Nothing is read from a host that does not know the role.
    pub(crate) async fn open(
        home: &Path,
        alias: &str,
        requester: &DiagnosticRequester,
    ) -> Result<Self, Failure> {
        let client = Client::connect(home, alias)
            .await
            .map_err(|error| Failure::of(&error))?;
        client
            .visit
            .act_for(requester)
            .await
            .map_err(|error| match error {
                SdkError::RemoteCall(Call::NotFound) => Failure::Unsupported,
                error => Failure::of(&message(error)),
            })?;
        let listing = client.rows().await.map_err(|error| Failure::of(&error))?;
        Ok(Self { client, listing })
    }

    pub(crate) fn viewer(&self) -> Option<&DiagnosticViewer> {
        self.client.visit.viewer()
    }

    /// Name the source behind a listed handle for a lasting grant.
    pub(crate) fn pin(&self, handle: &str) -> Result<EndpointPin, String> {
        pin_of(&self.client.binding, &self.listing, handle)
    }

    /// The domain and whether its owner allows captures, also of a phone that
    /// does not answer now.
    pub(crate) fn describe(&self, pin: &EndpointPin) -> Option<(DiagnosticDomain, bool)> {
        if let Ok(row) = find(&self.client.binding, &self.listing, pin) {
            return Some((row.endpoint.domain, row.endpoint.allow_capture));
        }
        let EndpointPin::Phone { handle } = pin else {
            return None;
        };
        self.listing
            .waiting
            .iter()
            .find(|row| row.handle == *handle)
            .map(|row| (row.grant.domain, row.grant.terms.rights.capture))
    }

    async fn send(&self, row: &Row, operation: Op, until: Instant) -> Result<Reply, Failure> {
        let detail = row.detail.as_ref();
        let ask = self.client.ask(&row.endpoint, detail, operation.clone());
        let reply = within(until, ask).await?;
        if !reply.valid_for(&operation) {
            return Err(Failure::Unsupported);
        }
        match Failure::answered(&reply) {
            Some(failure) => Err(failure),
            None => Ok(reply),
        }
    }

    /// One read of one source. Only a busy source is asked once more, because
    /// it has not answered the first request.
    pub(crate) async fn read(
        &self,
        pin: &EndpointPin,
        read: &OwnerRead,
        until: Instant,
    ) -> Result<Reply, Failure> {
        let row = find(&self.client.binding, &self.listing, pin)?;
        let operation = match read {
            OwnerRead::Session { session } => inspect(row.detail.as_ref(), session.clone()),
            _ => read.request(),
        };
        if !allows(row, &operation) {
            return Err(Failure::Refused);
        }
        let mut answer = self.send(row, operation.clone(), until).await;
        if answer == Err(Failure::Busy) {
            sleep(Duration::from_secs(1)).await;
            answer = self.send(row, operation, until).await;
        }
        match answer {
            Err(failure @ (Failure::NotShared | Failure::Lost)) => {
                let Ok(listing) = within(until, self.client.rows()).await else {
                    return Err(failure);
                };
                let binding = &self.client.binding;
                Err(explained(binding, &listing, pin, row, read, failure))
            }
            answer => answer,
        }
    }

    fn found<'a>(&self, listing: &'a Listing, pins: &[EndpointPin]) -> Vec<(usize, &'a Row)> {
        pins.iter()
            .enumerate()
            .filter_map(|(place, pin)| {
                let row = find(&self.client.binding, listing, pin).ok()?;
                Some((place, row))
            })
            .collect()
    }

    /// Which capture these sources allow on this visit.
    pub(crate) fn capture_fit(&self, pins: &[EndpointPin]) -> CaptureFit {
        let rows = self.found(&self.listing, pins);
        if self.client.visit.correlates() && comparable(&rows).is_some() {
            return CaptureFit::Both;
        }
        match recordable(&rows).map(|(_, row)| row.endpoint.kind) {
            Some(EndpointKind::Server) => CaptureFit::Server,
            Some(EndpointKind::Android) => CaptureFit::Phone,
            None => CaptureFit::Nothing,
        }
    }

    /// Record once under one approval of the owner. Every capture that may
    /// have started is stopped before this returns, up to [`CLEANUP`] after
    /// `until`. `still_allowed` is asked before each step.
    pub(crate) async fn capture(
        &self,
        pins: &[EndpointPin],
        session: Option<&SessionId>,
        (approved, purpose): (u16, CapturePurpose),
        until: Instant,
        still_allowed: &dyn Fn() -> bool,
    ) -> CaptureOutcome {
        // The first list can be old by now.
        let listing = match within(until, self.client.rows()).await {
            Ok(listing) => listing,
            Err(failure) => return CaptureOutcome::failed(0, failure),
        };
        let mut rows = self.found(&listing, pins);
        let mut failures = Vec::new();
        if let Some(session) = session
            && let Some(index) = rows
                .iter()
                .position(|(_, row)| row.endpoint.kind == EndpointKind::Server)
        {
            // A share covers one session. Record no other one.
            let (place, row) = rows[index];
            let operation = inspect(row.detail.as_ref(), session.clone());
            if !still_allowed() {
                return CaptureOutcome::failed(place, Failure::Refused);
            }
            if let Err(failure) = self.send(row, operation, until).await {
                failures.push((place, failure));
                rows.remove(index);
            }
        }
        let limits = Recording {
            approved,
            purpose,
            until,
            still_allowed,
        };
        let pair = comparable(&rows).filter(|_| self.client.visit.correlates());
        let mut outcome = match (pair, recordable(&rows)) {
            (Some(pair), _) => self.compare_sources(pair, &limits).await,
            (None, Some((place, row))) => match self.record(row, &limits).await {
                Ok((latest, incomplete)) => CaptureOutcome {
                    steps: Some(CapturedSteps {
                        source: place,
                        latest,
                        incomplete,
                    }),
                    ..CaptureOutcome::default()
                },
                Err(failure) => CaptureOutcome::failed(place, failure),
            },
            (None, None) => {
                let binding = &self.client.binding;
                let missing = pins.iter().enumerate().map(|(place, pin)| {
                    let failure = find(binding, &listing, pin).err();
                    (place, failure.unwrap_or(Failure::Refused))
                });
                CaptureOutcome {
                    failures: missing
                        .filter(|(place, _)| failures.iter().all(|(known, _)| known != place))
                        .collect(),
                    ..CaptureOutcome::default()
                }
            }
        };
        outcome.failures.append(&mut failures);
        outcome
    }

    /// The loop of `Client::compare` without a terminal.
    async fn compare_sources(&self, pair: Pair<'_>, limits: &Recording<'_>) -> CaptureOutcome {
        let Recording {
            approved,
            purpose,
            until,
            still_allowed,
        } = *limits;
        let left = until.saturating_duration_since(Instant::now());
        let seconds = pair
            .iter()
            .map(|(_, row, _)| capture_secs(row, approved, left))
            .min()
            .unwrap_or_default();
        let places = pair.map(|(place, ..)| place);
        if seconds < MIN_CAPTURE_SECS {
            return CaptureOutcome::failed(places[0], Failure::TimedOut);
        }
        let Some(id) = random_id().ok().and_then(CorrelationId::new) else {
            return CaptureOutcome::failed(places[0], Failure::Unknown);
        };
        let origin = Instant::now();
        let deadline = until.min(origin + Duration::from_secs(u64::from(seconds)));
        let mut sources = pair.map(|(_, row, detail)| Compared {
            key: row.handle.as_deref().unwrap_or_default(),
            row,
            detail,
            view: SourceView::new(row.endpoint.kind, id),
        });
        let mut outcome = CaptureOutcome::default();
        for (place, source) in places.into_iter().zip(&mut sources) {
            if !still_allowed() {
                outcome.failures.push((place, Failure::Refused));
                break;
            }
            let begin = self.client.start_compared(source, purpose, seconds);
            let begun = timeout_at(until.into(), begin).await;
            match begun {
                Ok(Ok(())) => {}
                Ok(Err(error)) => outcome.failures.push((place, Failure::of(&error))),
                Err(_) => {
                    // The start may have arrived.
                    source.view.lose();
                    outcome.failures.push((place, Failure::TimedOut));
                }
            }
        }
        let running = |source: &Compared<'_>| source.view.state() == SourceState::Reading;
        let ended = |source: &Compared<'_>| matches!(source.view.state(), SourceState::Ended(_));
        let started = sources
            .iter()
            .any(|source| running(source) || ended(source));
        while sources.iter().any(running) && !sources.iter().any(ended) && still_allowed() {
            for (place, source) in places.into_iter().zip(&mut sources) {
                if !running(source) {
                    continue;
                }
                let read = self.client.read_compared(source, origin);
                let read = timeout_at(until.into(), read).await;
                match read {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => outcome.failures.push((place, Failure::of(&error))),
                    Err(_) => {
                        source.view.lose();
                        outcome.failures.push((place, Failure::TimedOut));
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            sleep(Duration::from_secs(2).min(deadline - now)).await;
        }
        if started {
            let merged = merge_sources(&sources[0].view, &sources[1].view);
            outcome.comparison = Some((merged.finding, merged.same_chat));
        }
        // Also after a start whose answer was lost.
        for source in &sources {
            if source.view.state() != SourceState::Waiting {
                self.stop(source.row, Op::StopCapture { id: id.get() })
                    .await;
            }
        }
        outcome
    }

    /// Record one source. The latest step and whether something is missing.
    async fn record(
        &self,
        row: &Row,
        limits: &Recording<'_>,
    ) -> Result<(Option<DiagnosticStage>, bool), Failure> {
        let Recording {
            approved,
            purpose,
            until,
            still_allowed,
        } = *limits;
        if !still_allowed() {
            return Err(Failure::Refused);
        }
        let options = CaptureOptions {
            purpose: None,
            max_events: None,
            max_bytes: None,
        };
        let granted = within(until, self.client.limits(row, options)).await?;
        let granted = granted.map(|granted| Limits { purpose, ..granted });
        let seconds = capture_secs(
            row,
            approved,
            until.saturating_duration_since(Instant::now()),
        );
        if seconds < MIN_CAPTURE_SECS {
            return Err(Failure::TimedOut);
        }
        let id = random_id().map_err(|_| Failure::Unknown)?;
        let capture = start(id, seconds, granted);
        let subscribe = Op::Subscribe {
            id,
            after: 0,
            duration_secs: seconds,
        };
        if !still_allowed() || !allows(row, &capture) || !allows(row, &subscribe) {
            return Err(Failure::Refused);
        }
        let mut sent = false;
        let steps = self
            .collect(row, (id, seconds), (subscribe, capture), limits, &mut sent)
            .await;
        let state = if sent {
            self.stop(row, Op::StopCapture { id }).await
        } else {
            None
        };
        self.stop(row, Op::Unsubscribe { id }).await;
        let (latest, incomplete) = steps?;
        let full = matches!(
            state,
            Some(Reply::Capture {
                state: CaptureState::Exhausted,
                ..
            })
        );
        Ok((latest, incomplete || full))
    }

    /// `sent` tells that the capture may run, whatever this returns.
    async fn collect(
        &self,
        row: &Row,
        (id, seconds): (u64, u16),
        (subscribe, capture): (Op, Op),
        limits: &Recording<'_>,
        sent: &mut bool,
    ) -> Result<(Option<DiagnosticStage>, bool), Failure> {
        let Recording {
            until,
            still_allowed,
            ..
        } = *limits;
        let mut page = self.send(row, subscribe, until).await?;
        if !still_allowed() {
            return Err(Failure::Refused);
        }
        *sent = true;
        let status = match self.send(row, capture, until).await {
            Ok(status) => status,
            // The source has refused it.
            Err(failure @ (Failure::Refused | Failure::Busy)) => return Err(failure),
            // A lost answer is no refusal. The start is never sent again.
            Err(_) => self
                .send(row, Op::CaptureStatus { id }, until)
                .await
                .map_err(|_| Failure::Unknown)?,
        };
        if !matches!(
            status,
            Reply::Capture {
                state: CaptureState::Active,
                ..
            }
        ) {
            return Err(Failure::Refused);
        }
        let deadline = until.min(Instant::now() + Duration::from_secs(u64::from(seconds)));
        let (mut latest, mut incomplete, mut cursor) = (None, false, 0);
        loop {
            let mut full = false;
            if let Reply::Events {
                cursor: next,
                gap,
                dropped,
                events,
                ..
            } = page
            {
                full = events.len() == MAX_PAGE_EVENTS;
                latest = events.last().map(|event| event.stage).or(latest);
                incomplete |= gap || dropped > 0;
                cursor = next;
            }
            let now = Instant::now();
            if now >= deadline || !still_allowed() {
                // Newer steps than the last page exist.
                return Ok((latest, incomplete || full));
            }
            // A full page is followed at once, below the limit of the source.
            let pause = if full { 300 } else { 1000 };
            sleep(Duration::from_millis(pause).min(deadline - now)).await;
            page = match self.send(row, Op::Next { id, after: cursor }, until).await {
                // The source has not answered, so the next round asks again.
                Err(Failure::Busy) => Reply::Busy,
                // The subscription ends with the approved time.
                Err(_) if latest.is_some() => return Ok((latest, true)),
                page => page?,
            };
        }
    }

    /// Sent once. If the answer is lost, the end of the visit is the backstop.
    async fn stop(&self, row: &Row, operation: Op) -> Option<Reply> {
        let reply = self.client.query(&row.endpoint, operation.clone());
        timeout(STOP, reply)
            .await
            .ok()?
            .ok()
            .filter(|reply| reply.valid_for(&operation))
    }
}

/// The bounds of one capture.
#[derive(Clone, Copy)]
struct Recording<'a> {
    approved: u16,
    purpose: CapturePurpose,
    until: Instant,
    still_allowed: &'a dyn Fn() -> bool,
}
