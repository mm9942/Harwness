//! Independent, manually operated diagnostics using the same authenticated
//! Client plane. This visit has no assistant/session mutation capabilities.

use std::{
    collections::VecDeque,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use harw_protocol::{
    HostedState,
    endpoint::{
        CaptureAlias, CapturePurpose, CaptureState, CorrelationId, DiagnosticBundle,
        DiagnosticDestination, DiagnosticEventV2, DiagnosticRequester, DiagnosticStage,
        EndpointDescriptorV2, EndpointFeature, EndpointKind, EndpointRequest, EndpointResponse, LastProgress,
        Observed, SessionInspect, StandingRow,
    },
};
use harw_session_remote::{ConnectCancellation, EndpointConnection};
use harw_types::{ContentDigest, SessionId};
use serde::{Deserialize, Serialize};

use super::AssistantPresentationClient;
use crate::{
    DiagnosticOperation, DiagnosticResult, DiagnosticViewer, EndpointDescriptor, EndpointRef,
    RemoteCallErrorKind, RemoteConnectError, SdkError,
};

/// An authenticated, non-reconnecting observation visit to one pinned gateway.
/// Invites and subscriptions are tied to the visit. Close it on logout.
pub struct EndpointVisit {
    channel: EndpointConnection,
    cancellation: ConnectCancellation,
    viewer: OnceLock<DiagnosticViewer>,
    /// Whether the host knows correlated captures. Asked once per visit.
    extended: OnceLock<bool>,
}

/// One directory read with everything the host reports about its rows.
#[derive(Clone, Debug)]
pub struct EndpointListing {
    /// The endpoint and its verified details. `None` means that an older host
    /// does not report them. It does not mean that the endpoint is offline.
    pub rows: Vec<(EndpointDescriptor, Option<EndpointDescriptorV2>)>,
    /// The host has more rows than it could send.
    pub truncated: bool,
}

impl AssistantPresentationClient {
    /// Open an independent diagnostic visit. No UIA selection, attachment or
    /// model is required. Only the target's explicit grants permit observation.
    ///
    /// # Errors
    /// Reports an unsupported endpoint, expired pin or connection failure.
    pub async fn open_endpoint_diagnostics(&self) -> crate::Result<EndpointVisit> {
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(Arc::clone(owner).connect_endpoint(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_endpoint(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        Ok(EndpointVisit {
            channel,
            cancellation: stop.disarm(),
            viewer: Default::default(),
            extended: Default::default(),
        })
    }
}

impl EndpointVisit {
    async fn exchange(&self, request: EndpointRequest) -> crate::Result<EndpointResponse> {
        self.channel
            .exchange(request, &self.cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Tell the host that this visit can read the rows of comparable phones.
    /// An older host does not know the request, which is not an error. Each
    /// list asks first, so all of them name the same rows.
    async fn extend(&self) -> crate::Result<bool> {
        if !self.channel.supports_v2() {
            return Ok(false);
        }
        if let Some(extended) = self.extended.get() {
            return Ok(*extended);
        }
        let extended = match self.exchange(EndpointRequest::Extend).await {
            Ok(EndpointResponse::Extended) => true,
            Err(SdkError::RemoteCall(RemoteCallErrorKind::NotFound)) => false,
            Err(error) => return Err(error),
            Ok(_) => return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        };
        Ok(*self.extended.get_or_init(|| extended))
    }

    /// Tell the host that this visit reads for an assistant. This only narrows
    /// the visit and holds until it ends.
    ///
    /// # Errors
    /// An older host answers `NotFound`. Then nothing may be read.
    pub async fn act_for(&self, requester: &DiagnosticRequester) -> crate::Result<()> {
        if !self.channel.supports_v2() {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::NotFound));
        }
        match self
            .exchange(EndpointRequest::ActFor {
                requester: requester.clone(),
            })
            .await?
        {
            EndpointResponse::ActingFor => Ok(()),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// Whether this host can compare two sources. Known once a list was read.
    #[must_use]
    pub fn correlates(&self) -> bool {
        self.extended.get().is_some_and(|extended| *extended)
    }

    /// The authenticated viewer, once a directory has been received.
    #[must_use]
    pub fn viewer(&self) -> Option<&DiagnosticViewer> {
        self.viewer.get()
    }

    /// Discover only live, explicitly granted endpoints.
    ///
    /// # Errors
    /// Refuses a changed viewer or a malformed directory.
    pub async fn directory(&self) -> crate::Result<Vec<EndpointDescriptor>> {
        self.extend().await?;
        let EndpointResponse::Directory { viewer, endpoints } =
            self.exchange(EndpointRequest::Discover).await?
        else {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        };
        self.recognize(&viewer)?;
        Ok(endpoints)
    }

    /// The standing grants this viewer holds.
    ///
    /// # Errors
    /// An older host answers `NotFound`. A changed viewer is refused.
    pub async fn standing_grants(&self) -> crate::Result<Vec<StandingRow>> {
        self.extend().await?;
        let EndpointResponse::StandingGrants { viewer, grants, .. } =
            self.exchange(EndpointRequest::StandingGrants).await?
        else {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        };
        self.recognize(&viewer)?;
        Ok(grants)
    }

    /// Give up a standing grant. `false` means access has ended, but the phone
    /// has not stored it yet. Never repeated here.
    ///
    /// # Errors
    /// Refuses an unknown grant or a malformed answer.
    pub async fn withdraw_standing(&self, id: u64) -> crate::Result<bool> {
        match self
            .exchange(EndpointRequest::WithdrawStanding { id })
            .await?
        {
            EndpointResponse::StandingWithdrawn {
                id: ended,
                confirmed,
            } if ended == id => Ok(confirmed),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// The one chat which the owner of a phone shares. `None` without one, or
    /// while the phone does not serve. The host answers from the grant.
    ///
    /// # Errors
    /// Refuses a malformed answer and a changed authority.
    pub async fn shared_session(
        &self,
        endpoint: &EndpointDescriptorV2,
    ) -> crate::Result<Option<SessionId>> {
        // An older host refuses the request as unknown.
        if endpoint.kind != EndpointKind::Android
            || !endpoint.features.contains(&EndpointFeature::Inspect)
        {
            return Ok(None);
        }
        match self
            .exchange(EndpointRequest::SharedSession {
                target: endpoint.target.clone(),
            })
            .await?
        {
            EndpointResponse::SharedSession { target, session } if target == endpoint.target => {
                Ok(session)
            }
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// One visit belongs to one exact viewer.
    fn recognize(&self, viewer: &DiagnosticViewer) -> crate::Result<()> {
        if self.viewer.get_or_init(|| viewer.clone()) == viewer {
            return Ok(());
        }
        self.close();
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked))
    }

    /// Discover granted endpoints with verified identities and their last
    /// observed presence. Rows which are not reachable are a status only and
    /// accept no operation. An older host reports no details.
    ///
    /// # Errors
    /// Refuses a changed viewer or a malformed directory.
    pub async fn listing(&self) -> crate::Result<EndpointListing> {
        self.extend().await?;
        if !self.channel.supports_v2() {
            let endpoints = self.directory().await?;
            return Ok(EndpointListing {
                rows: endpoints.into_iter().map(|row| (row, None)).collect(),
                truncated: false,
            });
        }
        let EndpointResponse::DirectoryV2 {
            viewer,
            endpoints,
            truncated,
        } = self.exchange(EndpointRequest::DiscoverV2).await?
        else {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        };
        self.recognize(&viewer)?;
        Ok(EndpointListing {
            rows: endpoints
                .into_iter()
                .map(|row| (row.to_v1(), Some(row)))
                .collect(),
            truncated,
        })
    }

    /// Read the exact rights which this viewer holds on a reachable endpoint.
    /// The host answers from its verified evidence.
    ///
    /// # Errors
    /// Refuses rows without rights and a changed authority.
    pub async fn capabilities(
        &self,
        endpoint: &EndpointDescriptorV2,
    ) -> crate::Result<DiagnosticResult> {
        self.query_v2(endpoint, DiagnosticOperation::Capabilities)
            .await
    }

    /// Perform one reviewed operation on a row with verified details. A
    /// capture with a purpose and limits needs such a row.
    /// Never retries effects. Resolve a lost capture acknowledgement using
    /// CaptureStatus with the same id, on the same authorized target.
    ///
    /// # Errors
    /// Refuses ungranted operations, invalid limits and changed authority.
    pub async fn query_v2(
        &self,
        endpoint: &EndpointDescriptorV2,
        operation: DiagnosticOperation,
    ) -> crate::Result<DiagnosticResult> {
        self.permit(endpoint, &operation)?;
        self.ask(&endpoint.target, operation).await
    }

    /// Nothing is sent for a refused operation.
    fn permit(
        &self,
        endpoint: &EndpointDescriptorV2,
        operation: &DiagnosticOperation,
    ) -> crate::Result<()> {
        let correlated = matches!(
            operation,
            DiagnosticOperation::StartCorrelated { .. }
                | DiagnosticOperation::ReadCorrelated { .. }
        );
        if self.viewer.get().is_none()
            || !endpoint.allows(operation)
            || (correlated && !self.correlates())
        {
            return Err(SdkError::invalid(
                "endpoint",
                "invalid diagnostic operation",
            ));
        }
        Ok(())
    }

    /// Start the capture of one compared source with the full limits of its
    /// grant. It is sent once. After a lost answer only its state is read.
    /// The view stays [`SourceState::Waiting`] if nothing was sent. In any
    /// other case the capture may run, so stop it at the end.
    ///
    /// # Errors
    /// Refuses a source without the right or the ability. Reports a start
    /// which was refused or whose outcome is unknown.
    pub async fn start_correlated(
        &self,
        endpoint: &EndpointDescriptorV2,
        view: &mut SourceView,
        purpose: CapturePurpose,
        duration_secs: u16,
    ) -> crate::Result<()> {
        let terms = match self.capabilities(endpoint).await? {
            DiagnosticResult::Capabilities { terms, .. } => terms,
            other => return Err(refused(&other)),
        };
        let operation = DiagnosticOperation::StartCorrelated {
            id: view.id,
            purpose,
            duration_secs,
            max_events: terms.max_events,
            max_bytes: terms.max_bytes,
        };
        self.permit(endpoint, &operation)?;
        let status = DiagnosticOperation::CaptureStatus { id: view.id.get() };
        let reply = match self.ask(&endpoint.target, operation).await {
            Ok(reply) => reply,
            // The start may have arrived.
            Err(error) => match self.query_v2(endpoint, status).await {
                Ok(reply @ DiagnosticResult::Capture { .. }) => reply,
                _ => {
                    view.lose();
                    return Err(error);
                }
            },
        };
        if let DiagnosticResult::Capture { state, .. } = reply {
            view.settle(state);
            return Ok(());
        }
        view.lose();
        Err(refused(&reply))
    }

    /// Read one compared source once. `origin` must be the same for both. A
    /// busy source keeps its last answer.
    ///
    /// # Errors
    /// The source counts as lost after any other failure.
    pub async fn read_correlated(
        &self,
        endpoint: &EndpointDescriptorV2,
        view: &mut SourceView,
        origin: Instant,
    ) -> crate::Result<()> {
        let elapsed = || u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        let operation = DiagnosticOperation::ReadCorrelated {
            id: view.id,
            after: view.cursor,
        };
        let sent = elapsed();
        match self.query_v2(endpoint, operation).await {
            Ok(reply) => view.apply(sent, elapsed(), reply),
            Err(SdkError::RemoteCall(RemoteCallErrorKind::Busy)) => {}
            Err(error) => {
                view.lose();
                return Err(error);
            }
        }
        Ok(())
    }

    /// Freeze one bundle at the source and read all of it. Show it completely
    /// before anything is saved. The source keeps it for `retention_secs`, and
    /// another preview replaces it. Without captures it covers every event
    /// which can be read now. Never repeated here.
    ///
    /// # Errors
    /// Refuses a row without the export right, an unknown capture and a
    /// retention beyond the grant.
    pub async fn preview_bundle(
        &self,
        endpoint: &EndpointDescriptorV2,
        captures: Vec<u64>,
        retention_secs: u16,
    ) -> crate::Result<(ContentDigest, DiagnosticBundle)> {
        let operation = DiagnosticOperation::BundlePreview {
            captures,
            destination: DiagnosticDestination::File,
            retention_secs,
        };
        match self.query_v2(endpoint, operation).await? {
            DiagnosticResult::Bundle { digest, bundle } => Ok((digest, *bundle)),
            other => Err(refused(&other)),
        }
    }

    /// Read exactly the reviewed bundle with this digest. Save it only if it
    /// equals what was shown. Never repeated here.
    ///
    /// # Errors
    /// `NotFound` means that the source does not keep this bundle any more, or
    /// that the grant has ended. It never answers with a newer one.
    pub async fn export_bundle(
        &self,
        endpoint: &EndpointDescriptorV2,
        digest: ContentDigest,
    ) -> crate::Result<DiagnosticBundle> {
        let operation = DiagnosticOperation::BundleExport { digest };
        match self.query_v2(endpoint, operation).await? {
            DiagnosticResult::Bundle { bundle, .. } => Ok(*bundle),
            other => Err(refused(&other)),
        }
    }

    /// Ask an enrolled endpoint on the same account to review this viewer.
    /// This does not grant observation. Keep the visit open during review.
    ///
    /// # Errors
    /// Refuses invalid, duplicate, unavailable or unauthorized invitations.
    pub async fn invite(&self, code: u64) -> crate::Result<()> {
        if !harw_protocol::endpoint::valid_code(code) {
            return Err(SdkError::invalid("code", "invalid diagnostic invitation"));
        }
        match self.exchange(EndpointRequest::Invite { code }).await? {
            EndpointResponse::Invited => Ok(()),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// Perform one reviewed operation with the exact discovered reference.
    /// Never retries effects. Resolve a lost capture acknowledgement using
    /// CaptureStatus with the same id, on the same authorized target.
    ///
    /// # Errors
    /// Refuses ungranted capture, invalid durations and changed authority.
    pub async fn query(
        &self,
        endpoint: &EndpointDescriptor,
        operation: DiagnosticOperation,
    ) -> crate::Result<DiagnosticResult> {
        if self.viewer.get().is_none() || !endpoint.allows(&operation) {
            return Err(SdkError::invalid(
                "endpoint",
                "invalid diagnostic operation",
            ));
        }
        self.ask(&endpoint.target, operation).await
    }

    async fn ask(
        &self,
        exact: &EndpointRef,
        operation: DiagnosticOperation,
    ) -> crate::Result<DiagnosticResult> {
        let request = EndpointRequest::Query {
            target: exact.clone(),
            operation,
        };
        match self.exchange(request).await? {
            EndpointResponse::Result { target, result } if &target == exact => Ok(result),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// Cancel all outstanding operations on this diagnostic visit only.
    pub fn close(&self) {
        self.cancellation.cancel();
        self.channel.close();
    }
}

impl Drop for EndpointVisit {
    fn drop(&mut self) {
        self.close();
    }
}

fn refused(reply: &DiagnosticResult) -> SdkError {
    SdkError::RemoteCall(if matches!(reply, DiagnosticResult::Busy) {
        RemoteCallErrorKind::Busy
    } else {
        RemoteCallErrorKind::NotFound
    })
}

/// No new step for this long counts as standing still.
pub const STILL_MS: u64 = harw_protocol::endpoint::QUIET_MS;
/// Events kept per source.
const MAX_COMPARED: usize = 256;

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// How far the capture of one compared source got.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceState {
    /// Nothing was sent yet.
    Waiting,
    /// The capture runs.
    Reading,
    /// The source ended the capture for this reason.
    Ended(CaptureState),
    /// The source cannot be read any more. Its capture may still run.
    Lost,
}

impl SourceState {
    /// The closed name for scripts and the browser.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Reading | Self::Ended(CaptureState::Active) => "reading",
            Self::Ended(CaptureState::Stopped) => "stopped",
            Self::Ended(CaptureState::Expired) => "expired",
            Self::Ended(CaptureState::Exhausted) => "exhausted",
            Self::Lost => "lost",
        }
    }
}

/// The distance from the source's clock to the viewer's clock in
/// milliseconds, as a range. Each answer was given between its request and
/// its receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Clock {
    /// What all answers together permit. Empty if the source's clock stood
    /// still in between, for example while the phone slept.
    tight: (i64, i64),
    wide: (i64, i64),
}

impl Clock {
    fn merge(self, (lo, hi): (i64, i64)) -> Self {
        Self {
            tight: (self.tight.0.max(lo), self.tight.1.min(hi)),
            wide: (self.wide.0.min(lo), self.wide.1.max(hi)),
        }
    }

    fn range(self) -> (i64, i64) {
        if self.tight.0 <= self.tight.1 {
            self.tight
        } else {
            self.wide
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Answer {
    received_ms: u64,
    elapsed_ms: u64,
    session: Option<CaptureAlias>,
    last: LastProgress,
}

/// What one of two compared sources has told so far.
#[derive(Clone, Debug)]
pub struct SourceView {
    kind: EndpointKind,
    id: CorrelationId,
    state: SourceState,
    epoch: Option<u64>,
    clock: Option<Clock>,
    answer: Option<Answer>,
    events: VecDeque<DiagnosticEventV2>,
    cursor: u64,
    gap: bool,
}

impl SourceView {
    /// Both views of a comparison need the same id.
    #[must_use]
    pub fn new(kind: EndpointKind, id: CorrelationId) -> Self {
        Self {
            kind,
            id,
            state: SourceState::Waiting,
            epoch: None,
            clock: None,
            answer: None,
            events: VecDeque::new(),
            cursor: 0,
            gap: false,
        }
    }

    /// Whether this is the phone or the server.
    #[must_use]
    pub fn kind(&self) -> EndpointKind {
        self.kind
    }

    /// The capture on this source.
    #[must_use]
    pub fn id(&self) -> CorrelationId {
        self.id
    }

    /// Read a source only while it is [`SourceState::Reading`].
    #[must_use]
    pub fn state(&self) -> SourceState {
        self.state
    }

    /// Where the next read continues.
    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Events are missing.
    #[must_use]
    pub fn gap(&self) -> bool {
        self.gap
    }

    /// Take one answer. Both times are milliseconds on the same monotonic
    /// clock of the viewer, right before the request and after the receipt.
    pub fn apply(&mut self, sent_ms: u64, received_ms: u64, reply: DiagnosticResult) {
        let page = match reply {
            DiagnosticResult::Correlated { page } => *page,
            DiagnosticResult::Capture { state, .. } => return self.settle(state),
            DiagnosticResult::Busy => return,
            _ => return self.lose(),
        };
        if self.epoch != Some(page.source_epoch) {
            // Neither the numbers nor the times of the old recording compare
            // with those of the new one.
            self.gap |= self.epoch.is_some();
            self.epoch = Some(page.source_epoch);
            self.events.clear();
            self.clock = None;
        }
        let elapsed = signed(page.elapsed_ms);
        let offset = (
            signed(sent_ms).saturating_sub(elapsed),
            signed(received_ms)
                .saturating_add(1)
                .saturating_sub(elapsed),
        );
        self.clock = Some(match self.clock {
            Some(clock) => clock.merge(offset),
            None => Clock {
                tight: offset,
                wide: offset,
            },
        });
        self.state = SourceState::Reading;
        self.answer = Some(Answer {
            received_ms,
            elapsed_ms: page.elapsed_ms,
            session: page.session,
            last: page.last,
        });
        self.cursor = page.cursor;
        self.gap |= page.gap;
        self.events.extend(page.events);
        while self.events.len() > MAX_COMPARED {
            self.events.pop_front();
            self.gap = true;
        }
    }

    fn settle(&mut self, state: CaptureState) {
        self.state = if state == CaptureState::Active {
            SourceState::Reading
        } else {
            SourceState::Ended(state)
        };
    }

    /// The source does not answer any more. What it last said is no longer
    /// the present.
    pub fn lose(&mut self) {
        self.state = SourceState::Lost;
        self.answer = None;
    }

    /// The last answer, unless the other source has answered much later.
    fn current(&self, other: &Self) -> Option<&Answer> {
        let answer = self.answer.as_ref()?;
        let latest = other.answer.as_ref().map_or(0, |other| other.received_ms);
        (latest.saturating_sub(answer.received_ms) < STILL_MS).then_some(answer)
    }

    /// The viewer's time of the last answer less an age, as a range.
    fn before_answer(&self, age_ms: u64) -> Option<(i64, i64)> {
        let (lo, hi) = self.clock?.range();
        let at = signed(self.answer.as_ref()?.elapsed_ms).saturating_sub(signed(age_ms));
        Some((lo.saturating_add(at), hi.saturating_add(at)))
    }

    /// The events on the viewer's clock, still without their relation to the
    /// other source.
    fn placed(&self) -> Vec<Placed> {
        let Some((lo, hi)) = self.clock.map(Clock::range) else {
            return Vec::new();
        };
        self.events
            .iter()
            .map(|event| {
                let at = signed(event.elapsed_ms);
                let placed = ComparedEvent {
                    source: self.kind,
                    stage: event.stage,
                    earliest_ms: event
                        .uncertainty_ms
                        .map(|late| lo.saturating_add(at).saturating_sub(signed(late))),
                    latest_ms: hi.saturating_add(at),
                    wall_time: event.wall_time,
                    certain: false,
                    round: None,
                };
                (placed, event.alias)
            })
            .collect()
    }
}

/// What the measured facts of both sources show. It names a place and never a
/// cause.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Finding {
    /// The phone received data and did not show it.
    Phone,
    /// The stream on the phone ended, or steps of the server did not arrive.
    Connection,
    /// The server has reported no new step for at least [`STILL_MS`].
    Server,
    /// The server waits for a person, another agent or new input.
    Waiting,
    /// Steps arrive and are shown.
    Moving,
    /// The phone shows another chat than the one the server shares.
    OtherChat,
    /// The facts do not suffice.
    Unknown,
}

impl Finding {
    /// The closed name for scripts and the browser.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Connection => "connection",
            Self::Server => "server",
            Self::Waiting => "waiting",
            Self::Moving => "moving",
            Self::OtherChat => "other_chat",
            Self::Unknown => "unknown",
        }
    }
}

/// An event with the range of its time on the viewer's clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ComparedEvent {
    /// Which source recorded it.
    pub source: EndpointKind,
    /// What happened.
    pub stage: DiagnosticStage,
    /// Milliseconds since the comparison began. `None` means unknown.
    pub earliest_ms: Option<i64>,
    /// It did not happen later than this.
    pub latest_ms: i64,
    /// Unix milliseconds on the source's own clock, for display only.
    pub wall_time: Option<u64>,
    /// Its place among the other source's events is proven.
    pub certain: bool,
    /// The same number stands for the same chat or turn.
    pub round: Option<u16>,
}

impl ComparedEvent {
    fn before(&self, other: &Self) -> bool {
        other
            .earliest_ms
            .is_some_and(|earliest| self.latest_ms < earliest)
    }
}

type Placed = (ComparedEvent, Option<CaptureAlias>);

/// Both sources side by side.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Comparison {
    /// The conclusion from the facts below.
    pub finding: Finding,
    /// `None` means that this is not proven either way.
    pub same_chat: Option<bool>,
    /// The latest display step of the phone. The ages of all three lanes
    /// count back from the last answer of their source.
    pub ui: Observed<DiagnosticStage>,
    /// The latest step which the phone received.
    pub stream: Observed<DiagnosticStage>,
    /// The latest step of the server.
    pub server: Observed<DiagnosticStage>,
    /// Each source in its own order.
    pub events: Vec<ComparedEvent>,
}

/// Compare two sources of one capture id. Nothing here measures or sends.
#[must_use]
pub fn merge_sources(a: &SourceView, b: &SourceView) -> Comparison {
    let find = |kind: EndpointKind| {
        [(a, b), (b, a)]
            .into_iter()
            .find(|(view, _)| view.kind == kind)
    };
    let (phone, server) = (find(EndpointKind::Android), find(EndpointKind::Server));
    let lane = |source: Option<(&SourceView, &SourceView)>,
                pick: fn(&LastProgress) -> Observed<DiagnosticStage>| {
        source
            .and_then(|(view, other)| view.current(other))
            .map_or(Observed::Unknown, |answer| pick(&answer.last))
    };
    let ui = lane(phone, |last| last.ui);
    let stream = lane(phone, |last| last.stream);
    let work = lane(server, |last| last.server);
    let session = |view: &SourceView, other: &SourceView| {
        view.current(other).and_then(|answer| answer.session)
    };
    let same_chat = session(a, b)
        .zip(session(b, a))
        .filter(|_| a.id == b.id)
        .map(|(first, second)| first == second);
    let missed = same_chat == Some(true)
        && phone
            .zip(server)
            .is_some_and(|((phone, _), (server, _))| undelivered(phone, &stream, server, &work));
    Comparison {
        finding: conclude(same_chat, missed, &ui, &stream, &work),
        same_chat,
        ui,
        stream,
        server: work,
        events: merge_events(a, b),
    }
}

/// Steps of the server which a phone in the same chat would receive.
fn delivers(stage: DiagnosticStage) -> bool {
    matches!(
        stage,
        DiagnosticStage::AnswerProgress
            | DiagnosticStage::ReasoningProgress
            | DiagnosticStage::TurnCompleted
            | DiagnosticStage::TurnAborted
            | DiagnosticStage::TurnFailed
    )
}

/// Whether the server took a step which is proven to be newer than everything
/// the phone received, and old enough that it should have arrived.
fn undelivered(
    phone: &SourceView,
    stream: &Observed<DiagnosticStage>,
    server: &SourceView,
    work: &Observed<DiagnosticStage>,
) -> bool {
    let Some((_, received)) = stream.age_ms().and_then(|age| phone.before_answer(age)) else {
        return false;
    };
    let Some((answered, _)) = phone.before_answer(0) else {
        return false;
    };
    let latest = work
        .value()
        .filter(|stage| delivers(**stage))
        .and_then(|_| server.before_answer(work.age_ms()?))
        .map(|(earliest, latest)| (Some(earliest), latest));
    server
        .placed()
        .into_iter()
        .filter(|(event, _)| delivers(event.stage))
        .map(|(event, _)| (event.earliest_ms, event.latest_ms))
        .chain(latest)
        .any(|(earliest, latest)| {
            earliest.is_some_and(|earliest| received < earliest)
                && latest.saturating_add(signed(STILL_MS)) < answered
        })
}

fn conclude(
    same_chat: Option<bool>,
    missed: bool,
    ui: &Observed<DiagnosticStage>,
    stream: &Observed<DiagnosticStage>,
    work: &Observed<DiagnosticStage>,
) -> Finding {
    use DiagnosticStage as Stage;
    let known = |lane: &Observed<Stage>| match lane {
        Observed::Known { value, .. } => Some(*value),
        _ => None,
    };
    let recent = |lane: &Observed<Stage>| lane.age_ms().is_some_and(|age| age < STILL_MS);
    if same_chat == Some(false) {
        return Finding::OtherChat;
    }
    if known(ui) == Some(Stage::UiStalled) {
        return Finding::Phone;
    }
    let broken = matches!(
        known(stream),
        Some(
            Stage::Detached
                | Stage::EndOfStream
                | Stage::ConnectionError
                | Stage::ProtocolError
                | Stage::Revoked
                | Stage::Disconnected
                | Stage::Reattach
                | Stage::Connecting
                | Stage::Cancelled
        )
    );
    if broken || missed {
        return Finding::Connection;
    }
    match work.value() {
        Some(
            Stage::WaitingForApproval
            | Stage::WaitingForChild
            | Stage::Queued
            | Stage::Idle
            | Stage::TurnCompleted
            | Stage::TurnAborted
            | Stage::TurnFailed
            | Stage::EndOfStream,
        ) => Finding::Waiting,
        Some(
            Stage::TurnStarted
            | Stage::AnswerProgress
            | Stage::ReasoningProgress
            | Stage::ProviderRequestStarted
            | Stage::ProviderFirstByte
            | Stage::ProviderStreamFinished,
        ) => {
            if !recent(work) {
                // Also true for an outdated step. Only "no new step" is said.
                Finding::Server
            } else if same_chat == Some(true)
                && recent(stream)
                && recent(ui)
                && matches!(
                    ui.value(),
                    Some(Stage::ReducerApplied | Stage::FrameRendered)
                )
            {
                Finding::Moving
            } else {
                Finding::Unknown
            }
        }
        _ => Finding::Unknown,
    }
}

fn relate(events: &mut [Placed], others: &[Placed]) {
    for (event, _) in events {
        event.certain = others
            .iter()
            .all(|(other, _)| event.before(other) || other.before(event));
    }
}

fn merge_events(a: &SourceView, b: &SourceView) -> Vec<ComparedEvent> {
    let (mut first, mut second) = (a.placed(), b.placed());
    relate(&mut first, &second);
    relate(&mut second, &first);
    let mut merged = Vec::with_capacity(first.len() + second.len());
    let (mut left, mut right) = (first.into_iter().peekable(), second.into_iter().peekable());
    // Compare only the heads, so each source keeps its own order.
    loop {
        let later = match (left.peek(), right.peek()) {
            (Some((x, _)), Some((y, _))) => y.latest_ms < x.latest_ms,
            (left, _) => left.is_none(),
        };
        let next = if later { right.next() } else { left.next() };
        let Some(next) = next else { break };
        merged.push(next);
    }
    let mut rounds: Vec<CaptureAlias> = Vec::new();
    merged
        .into_iter()
        .map(|(mut event, alias)| {
            // Aliases of different captures say nothing about each other.
            if let Some(alias) = alias.filter(|_| a.id == b.id) {
                let index = rounds
                    .iter()
                    .position(|known| *known == alias)
                    .unwrap_or_else(|| {
                        rounds.push(alias);
                        rounds.len() - 1
                    });
                event.round = u16::try_from(index + 1).ok();
            }
            event
        })
        .collect()
}

/// One closed way to help a session that stands still. Nothing here runs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Open the session once more.
    ReconnectViewer,
    /// Stop the running turn.
    InterruptTurn,
    /// End the job that the session waits for.
    CancelJob,
}

/// What a recovery touches.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryTarget {
    /// The view of one device.
    Viewer,
    /// The running turn of the session.
    Turn,
    /// A job of the session.
    Job,
}

/// What a recovery ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryImpact {
    /// The work goes on.
    NothingStops,
    /// The turn does not continue afterwards.
    TurnEnds,
    /// The job does not continue afterwards.
    JobEnds,
}

/// Which existing operation of the owner carries a recovery out.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryApproval {
    /// The owner opens the session.
    OwnerOpensSession,
    /// The owner stops the turn in the session.
    OwnerStopsTurn,
    /// The preview and confirmation of the work control.
    WorkControlReview,
}

/// A way to help with its effect and the approval it needs. It names no
/// expected revision, because an inspection has none. The operation itself
/// binds the exact turn or the exact state of the job.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryProposal {
    /// What the owner can do.
    pub action: RecoveryAction,
    /// What it touches.
    pub target: RecoveryTarget,
    /// What it ends.
    pub impact: RecoveryImpact,
    /// Whether the effect can be undone.
    pub reversible: bool,
    /// Who decides, and where.
    pub approval: RecoveryApproval,
}

impl RecoveryAction {
    /// The one proposal of this action.
    #[must_use]
    pub const fn proposal(self) -> RecoveryProposal {
        let (target, impact, reversible, approval) = match self {
            Self::ReconnectViewer => (
                RecoveryTarget::Viewer,
                RecoveryImpact::NothingStops,
                true,
                RecoveryApproval::OwnerOpensSession,
            ),
            Self::InterruptTurn => (
                RecoveryTarget::Turn,
                RecoveryImpact::TurnEnds,
                false,
                RecoveryApproval::OwnerStopsTurn,
            ),
            Self::CancelJob => (
                RecoveryTarget::Job,
                RecoveryImpact::JobEnds,
                false,
                RecoveryApproval::WorkControlReview,
            ),
        };
        RecoveryProposal {
            action: self,
            target,
            impact,
            reversible,
            approval,
        }
    }
}

/// What a later, independent read shows. It does not prove that the proposed
/// step was carried out.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryVerification {
    /// The session moves again.
    Recovered,
    /// Nothing has moved since the proposal.
    NotRecovered,
    /// The read does not show it either way.
    Unverified,
}

/// Without a new event for this long, a stop may be proposed.
pub const RECOVERY_STILL_MS: u64 = 60_000;

/// The value of this very moment.
fn certain<T>(observed: &Observed<T>) -> Option<&T> {
    match observed {
        Observed::Known { value, .. } => Some(value),
        Observed::Partial { .. } | Observed::Stale { .. } | Observed::Unknown => None,
    }
}

/// The way to help that one inspection supports. Unknown and outdated values
/// propose nothing. Neither does a pending approval, because the answer to it
/// is the way on.
#[must_use]
pub fn propose_recovery(
    inspect: &SessionInspect,
    last_event_age_ms: Option<u64>,
) -> Option<RecoveryProposal> {
    let still = last_event_age_ms? >= RECOVERY_STILL_MS;
    if !inspect.valid() || matches!(inspect.approval.value(), Some(Some(_))) {
        return None;
    }
    // A host only ever knows a part of the jobs. One that runs is enough.
    let working = match &inspect.jobs {
        Observed::Known { value, .. } | Observed::Partial { value, .. } => value.running > 0,
        Observed::Stale { .. } | Observed::Unknown => false,
    };
    let action = match certain(&inspect.state)? {
        HostedState::Running if still => RecoveryAction::InterruptTurn,
        HostedState::WaitingForChild if still && working => RecoveryAction::CancelJob,
        HostedState::Running if certain(&inspect.attached) == Some(&false) => {
            RecoveryAction::ReconnectViewer
        }
        _ => return None,
    };
    Some(action.proposal())
}

/// Compare a later inspection with the time of the proposal. `before_ms` is
/// the `observed_at` of the inspection that led to it.
#[must_use]
pub fn verify_recovery(
    action: RecoveryAction,
    before_ms: u64,
    later: &SessionInspect,
    last_event_age_ms: Option<u64>,
) -> RecoveryVerification {
    use RecoveryVerification::{NotRecovered, Recovered, Unverified};
    if !later.valid() || later.observed_at <= before_ms {
        return Unverified;
    }
    if action == RecoveryAction::ReconnectViewer {
        return match certain(&later.attached) {
            Some(true) => Recovered,
            Some(false) => NotRecovered,
            None => Unverified,
        };
    }
    let Some(state) = certain(&later.state) else {
        return Unverified;
    };
    let queued = matches!(state, HostedState::Queued { .. });
    let over = if action == RecoveryAction::CancelJob {
        !queued && *state != HostedState::WaitingForChild
    } else {
        matches!(
            state,
            HostedState::Idle
                | HostedState::Interrupted
                | HostedState::Failed
                | HostedState::Closed
        )
    };
    match last_event_age_ms {
        _ if over => Recovered,
        // An event after the proposal is a new step.
        Some(age) if age < later.observed_at - before_ms => Recovered,
        Some(_) if action == RecoveryAction::InterruptTurn || !queued => NotRecovered,
        _ => Unverified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::endpoint::{
        ApprovalClass, CorrelatedPage, PendingApproval, SessionOwner, WorkCounts,
    };
    use harw_types::{ApprovalId, SessionId, TurnId};

    use DiagnosticStage as Stage;
    use EndpointKind::{Android, Server};

    fn id(value: u64) -> Result<CorrelationId, &'static str> {
        CorrelationId::new(value).ok_or("zero")
    }

    fn known(value: Stage, age_ms: u64) -> Observed<Stage> {
        Observed::Known { value, age_ms }
    }

    fn event(sequence: u64, elapsed_ms: u64, stage: Stage) -> DiagnosticEventV2 {
        DiagnosticEventV2 {
            source_epoch: 1,
            sequence,
            elapsed_ms,
            wall_time: None,
            uncertainty_ms: Some(0),
            alias: None,
            stage,
        }
    }

    /// An answer at `elapsed_ms` of the source's clock, about the same chat.
    fn page(elapsed_ms: u64, last: LastProgress, events: Vec<DiagnosticEventV2>) -> CorrelatedPage {
        let id = CorrelationId::new(7).unwrap_or_else(|| unreachable!());
        CorrelatedPage {
            id,
            source_epoch: 1,
            elapsed_ms,
            session: Some(id.alias(&SessionId::from_str("chat"), None)),
            last,
            cursor: events.last().map_or(0, |event| event.sequence),
            gap: false,
            remaining_secs: 20,
            events,
        }
    }

    fn reply(page: CorrelatedPage) -> DiagnosticResult {
        DiagnosticResult::Correlated {
            page: Box::new(page),
        }
    }

    fn shown(ui: Observed<Stage>, stream: Observed<Stage>) -> LastProgress {
        LastProgress {
            ui,
            stream,
            server: Observed::Unknown,
        }
    }

    fn worked(server: Observed<Stage>) -> LastProgress {
        LastProgress {
            ui: Observed::Unknown,
            stream: Observed::Unknown,
            server,
        }
    }

    /// Both clocks run like the viewer's, and each answer took 100 ms.
    fn views(
        at_ms: u64,
        phone: LastProgress,
        server: LastProgress,
        events: Vec<DiagnosticEventV2>,
    ) -> Result<(SourceView, SourceView), &'static str> {
        let mut first = SourceView::new(Android, id(7)?);
        first.apply(at_ms, at_ms + 100, reply(page(at_ms, phone, Vec::new())));
        let mut second = SourceView::new(Server, id(7)?);
        second.apply(at_ms, at_ms + 100, reply(page(at_ms, server, events)));
        Ok((first, second))
    }

    #[test]
    fn each_source_keeps_its_order_and_an_overlap_is_not_certain() -> Result<(), &'static str> {
        let mut phone = SourceView::new(Android, id(7)?);
        let quiet = shown(Observed::Unknown, Observed::Unknown);
        let mut late = event(3, 5_000, Stage::FrameRendered);
        late.uncertainty_ms = None;
        phone.apply(
            10_000,
            10_100,
            reply(page(
                5_000,
                quiet,
                vec![
                    event(1, 1_000, Stage::AnswerProgress),
                    event(2, 1_000, Stage::ReducerApplied),
                    late,
                ],
            )),
        );
        let mut server = SourceView::new(Server, id(7)?);
        server.apply(
            10_000,
            10_100,
            reply(page(
                50_000,
                worked(Observed::Unknown),
                vec![
                    event(1, 40_000, Stage::TurnStarted),
                    event(2, 46_050, Stage::AnswerProgress),
                    event(3, 49_000, Stage::AnswerProgress),
                ],
            )),
        );
        for merged in [
            merge_sources(&phone, &server),
            merge_sources(&server, &phone),
        ] {
            let of = |kind| {
                merged
                    .events
                    .iter()
                    .filter(|event| event.source == kind)
                    .map(|event| (event.stage, event.earliest_ms, event.certain))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                of(Android),
                [
                    (Stage::AnswerProgress, Some(6_000), false),
                    (Stage::ReducerApplied, Some(6_000), false),
                    // Nothing is known about its start, so only a later event
                    // of the server could be placed.
                    (Stage::FrameRendered, None, false),
                ]
            );
            assert_eq!(
                of(Server),
                [
                    (Stage::TurnStarted, Some(0), false),
                    (Stage::AnswerProgress, Some(6_050), false),
                    (Stage::AnswerProgress, Some(9_000), false),
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn events_apart_by_more_than_both_ranges_are_certain() -> Result<(), &'static str> {
        let (mut phone, server) = views(
            20_000,
            shown(Observed::Unknown, Observed::Unknown),
            worked(Observed::Unknown),
            vec![event(1, 1_000, Stage::TurnStarted)],
        )?;
        phone.apply(
            21_000,
            21_100,
            reply(page(
                21_000,
                shown(Observed::Unknown, Observed::Unknown),
                vec![event(1, 1_050, Stage::Attached), event(2, 9_000, Stage::Detached)],
            )),
        );
        let merged = merge_sources(&phone, &server).events;
        assert_eq!(
            merged
                .iter()
                .map(|event| (event.source, event.certain))
                .collect::<Vec<_>>(),
            [(Server, false), (Android, false), (Android, true)]
        );
        Ok(())
    }

    #[test]
    fn a_clock_which_stood_still_widens_the_range() -> Result<(), &'static str> {
        let quiet = shown(Observed::Unknown, Observed::Unknown);
        let mut phone = SourceView::new(Android, id(7)?);
        phone.apply(1_000, 1_400, reply(page(500, quiet, Vec::new())));
        phone.apply(3_000, 3_100, reply(page(2_500, quiet, Vec::new())));
        assert_eq!(phone.clock.map(Clock::range), Some((500, 601)));
        // Ten seconds passed here and only one there.
        phone.apply(13_000, 13_100, reply(page(3_500, quiet, Vec::new())));
        assert_eq!(phone.clock.map(Clock::range), Some((500, 9_601)));
        Ok(())
    }

    #[test]
    fn a_new_recording_is_a_gap_and_busy_changes_nothing() -> Result<(), &'static str> {
        let quiet = worked(known(Stage::Idle, 0));
        let mut view = SourceView::new(Server, id(7)?);
        assert_eq!(view.state(), SourceState::Waiting);
        let first = page(1_000, quiet, vec![event(4, 900, Stage::Idle)]);
        view.apply(1_000, 1_100, reply(first.clone()));
        view.apply(1_200, 1_300, DiagnosticResult::Busy);
        assert_eq!(
            (view.state(), view.cursor(), view.gap()),
            (SourceState::Reading, 4, false)
        );
        assert!(view.answer.is_some());

        let mut restarted = page(50, quiet, Vec::new());
        restarted.source_epoch = 2;
        view.apply(2_000, 2_100, reply(restarted));
        assert!(view.gap() && view.events.is_empty());
        assert_eq!(view.clock.map(Clock::range), Some((1_950, 2_051)));

        view.apply(
            3_000,
            3_100,
            DiagnosticResult::Capture {
                id: 7,
                remaining_secs: 0,
                state: CaptureState::Expired,
            },
        );
        assert_eq!(view.state(), SourceState::Ended(CaptureState::Expired));
        assert!(view.answer.is_some());
        view.apply(4_000, 4_100, DiagnosticResult::Unavailable);
        assert_eq!(view.state(), SourceState::Lost);

        let mut full = SourceView::new(Server, id(7)?);
        let many = (1..=MAX_COMPARED as u64 + 1)
            .map(|sequence| event(sequence, 1, Stage::Idle))
            .collect();
        full.apply(1_000, 1_100, reply(page(1_000, quiet, many)));
        assert!(full.gap() && full.events.len() == MAX_COMPARED);
        Ok(())
    }

    #[test]
    fn every_finding_follows_from_measured_facts() -> Result<(), &'static str> {
        const LONG: u64 = 60_000;
        let progress = |age| known(Stage::AnswerProgress, age);
        let applied = |age| known(Stage::FrameRendered, age);
        let find = |ui, stream, work, events| {
            let (phone, server) = views(100_000, shown(ui, stream), worked(work), events)?;
            let merged = merge_sources(&phone, &server);
            assert_eq!(merged.same_chat, Some(true));
            assert_eq!(merged.finding, merge_sources(&server, &phone).finding);
            Ok::<_, &'static str>(merged.finding)
        };
        let none = Vec::new;
        for (finding, expected) in [
            (
                find(
                    known(Stage::UiStalled, 10),
                    progress(10),
                    progress(10),
                    none(),
                )?,
                Finding::Phone,
            ),
            (
                find(
                    applied(LONG),
                    known(Stage::Disconnected, 900),
                    progress(LONG),
                    none(),
                )?,
                Finding::Connection,
            ),
            // The server went on for a while and the phone got none of it.
            (
                find(
                    applied(LONG),
                    progress(LONG),
                    progress(20),
                    vec![event(1, 80_000, Stage::AnswerProgress)],
                )?,
                Finding::Connection,
            ),
            // The same, known only from the latest step.
            (
                find(
                    applied(LONG),
                    progress(LONG),
                    known(Stage::TurnCompleted, 30_000),
                    none(),
                )?,
                Finding::Connection,
            ),
            // A quiet server has just gone on. Its step may still be on the way.
            (
                find(
                    applied(LONG),
                    progress(LONG),
                    progress(20),
                    vec![event(1, 99_900, Stage::AnswerProgress)],
                )?,
                Finding::Unknown,
            ),
            // The phone may have received it before losing sight of the stream.
            (
                find(
                    applied(LONG),
                    Observed::Unknown,
                    progress(20),
                    vec![event(1, 80_000, Stage::AnswerProgress)],
                )?,
                Finding::Unknown,
            ),
            (
                find(
                    applied(LONG),
                    progress(LONG),
                    known(Stage::WaitingForApproval, 0),
                    none(),
                )?,
                Finding::Waiting,
            ),
            (
                find(applied(LONG), progress(LONG), progress(LONG), none())?,
                Finding::Server,
            ),
            (
                find(
                    applied(LONG),
                    progress(LONG),
                    Observed::Stale {
                        value: Stage::AnswerProgress,
                        age_ms: LONG,
                    },
                    none(),
                )?,
                Finding::Server,
            ),
            (
                find(applied(200), progress(300), progress(300), none())?,
                Finding::Moving,
            ),
            (
                find(
                    Observed::Unknown,
                    progress(300),
                    progress(300),
                    none(),
                )?,
                Finding::Unknown,
            ),
        ] {
            assert_eq!(finding, expected);
        }
        Ok(())
    }

    #[test]
    fn an_unproven_time_never_blames_the_connection() -> Result<(), &'static str> {
        let mut unclear = event(1, 80_000, Stage::AnswerProgress);
        unclear.uncertainty_ms = None;
        let (phone, server) = views(
            100_000,
            shown(Observed::Unknown, known(Stage::AnswerProgress, 60_000)),
            worked(known(Stage::AnswerProgress, 20)),
            vec![unclear],
        )?;
        assert_eq!(merge_sources(&phone, &server).finding, Finding::Unknown);
        Ok(())
    }

    #[test]
    fn another_chat_and_a_lost_source_are_told_apart() -> Result<(), &'static str> {
        let stalled = known(Stage::UiStalled, 10);
        let work = known(Stage::AnswerProgress, 20);
        let (phone, mut server) = views(
            1_000,
            shown(stalled, Observed::Unknown),
            worked(work),
            Vec::new(),
        )?;
        let mut other = page(2_000, shown(stalled, Observed::Unknown), Vec::new());
        other.session = Some(id(7)?.alias(&SessionId::from_str("other"), None));
        let mut elsewhere = phone.clone();
        elsewhere.apply(2_000, 2_100, reply(other));
        let merged = merge_sources(&elsewhere, &server);
        assert_eq!(merged.same_chat, Some(false));
        assert_eq!(merged.finding, Finding::OtherChat);

        // A source which fell silent does not describe the present.
        let mut silent = phone.clone();
        server.apply(
            20_000,
            20_100,
            reply(page(20_000, worked(work), Vec::new())),
        );
        let merged = merge_sources(&silent, &server);
        assert_eq!((merged.ui, merged.server), (Observed::Unknown, work));
        assert_eq!(merged.finding, Finding::Unknown);

        silent.lose();
        let merged = merge_sources(&silent, &server);
        assert_eq!(merged.same_chat, None);
        assert_eq!((merged.ui, merged.server), (Observed::Unknown, work));
        server.lose();
        assert_eq!(merge_sources(&phone, &server).server, Observed::Unknown);

        // Aliases of two captures cannot be compared.
        let mut foreign = SourceView::new(Server, id(8)?);
        foreign.apply(1_000, 1_100, reply(page(1_000, worked(work), Vec::new())));
        assert_eq!(merge_sources(&phone, &foreign).same_chat, None);
        Ok(())
    }

    #[test]
    fn the_same_number_stands_for_the_same_turn() -> Result<(), &'static str> {
        let chat = SessionId::from_str("chat");
        let turn = |name: &str| Some(id(7).ok()?.alias(&chat, Some(&TurnId::from_str(name))));
        let named = |sequence, elapsed_ms, alias| DiagnosticEventV2 {
            alias,
            ..event(sequence, elapsed_ms, Stage::AnswerProgress)
        };
        let quiet = shown(Observed::Unknown, Observed::Unknown);
        let mut phone = SourceView::new(Android, id(7)?);
        phone.apply(
            9_000,
            9_100,
            reply(page(
                9_000,
                quiet,
                vec![named(1, 2_000, turn("two")), named(2, 3_000, None)],
            )),
        );
        let mut server = SourceView::new(Server, id(7)?);
        server.apply(
            9_000,
            9_100,
            reply(page(
                9_000,
                worked(Observed::Unknown),
                vec![named(1, 1_000, turn("one")), named(2, 4_000, turn("two"))],
            )),
        );
        let rounds: Vec<_> = merge_sources(&phone, &server)
            .events
            .iter()
            .map(|event| event.round)
            .collect();
        assert_eq!(rounds, [Some(1), Some(2), None, Some(2)]);
        Ok(())
    }

    fn now<T>(value: T) -> Observed<T> {
        Observed::Known { value, age_ms: 0 }
    }

    fn inspection(state: HostedState) -> SessionInspect {
        SessionInspect {
            session: SessionId::from_str("chat"),
            owner: SessionOwner::Server,
            observed_at: 1_000_000,
            attached: now(true),
            state: now(state),
            stage: Observed::Unknown,
            approval: now(None),
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        }
    }

    fn jobs(running: u16) -> WorkCounts {
        WorkCounts {
            running,
            ..WorkCounts::default()
        }
    }

    #[test]
    fn a_proposal_follows_only_from_current_facts() {
        const STILL: Option<u64> = Some(RECOVERY_STILL_MS);
        let action = |inspect: &SessionInspect, age| {
            propose_recovery(inspect, age).map(|proposal| proposal.action)
        };
        let running = inspection(HostedState::Running);
        assert_eq!(action(&running, STILL), Some(RecoveryAction::InterruptTurn));
        assert_eq!(action(&running, Some(RECOVERY_STILL_MS - 1)), None);
        assert_eq!(action(&running, None), None);

        let mut detached = running.clone();
        detached.attached = now(false);
        assert_eq!(
            action(&detached, Some(5)),
            Some(RecoveryAction::ReconnectViewer)
        );
        assert_eq!(action(&detached, STILL), Some(RecoveryAction::InterruptTurn));
        detached.attached = Observed::Unknown;
        assert_eq!(action(&detached, Some(5)), None);

        let mut child = inspection(HostedState::WaitingForChild);
        assert_eq!(action(&child, STILL), None);
        for (seen, expected) in [
            (now(jobs(1)), Some(RecoveryAction::CancelJob)),
            (
                Observed::Partial {
                    value: jobs(1),
                    age_ms: 0,
                },
                Some(RecoveryAction::CancelJob),
            ),
            (
                Observed::Stale {
                    value: jobs(1),
                    age_ms: 0,
                },
                None,
            ),
            (now(jobs(0)), None),
        ] {
            child.jobs = seen;
            assert_eq!(action(&child, STILL), expected);
            assert_eq!(action(&child, Some(5)), None);
        }

        for state in [
            Observed::Unknown,
            Observed::Stale {
                value: HostedState::Running,
                age_ms: 0,
            },
            Observed::Partial {
                value: HostedState::Running,
                age_ms: 0,
            },
            now(HostedState::Idle),
            now(HostedState::WaitingForApproval),
            now(HostedState::Queued { depth: 1 }),
        ] {
            let mut other = running.clone();
            other.state = state;
            assert_eq!(action(&other, STILL), None);
        }

        let mut pending = running.clone();
        pending.approval = Observed::Stale {
            value: Some(PendingApproval {
                id: ApprovalId::from_str("approval"),
                kind: ApprovalClass::Command,
            }),
            age_ms: 0,
        };
        assert_eq!(action(&pending, STILL), None);
        let mut invalid = running;
        invalid.observed_at = 0;
        assert_eq!(action(&invalid, STILL), None);
    }

    #[test]
    fn a_later_read_tells_recovered_not_recovered_and_unverified_apart() {
        use RecoveryAction::{CancelJob, InterruptTurn, ReconnectViewer};
        use RecoveryVerification::{NotRecovered, Recovered, Unverified};
        // The later read came 100 seconds after the proposal.
        const BEFORE: u64 = 900_000;
        let check = |action, state, age| verify_recovery(action, BEFORE, &inspection(state), age);
        for (action, state, age, expected) in [
            (InterruptTurn, HostedState::Idle, None, Recovered),
            (InterruptTurn, HostedState::Interrupted, None, Recovered),
            (InterruptTurn, HostedState::Running, Some(5), Recovered),
            (InterruptTurn, HostedState::Running, Some(100_000), NotRecovered),
            (InterruptTurn, HostedState::Running, None, Unverified),
            (CancelJob, HostedState::Running, None, Recovered),
            (CancelJob, HostedState::WaitingForChild, Some(5), Recovered),
            (CancelJob, HostedState::WaitingForChild, Some(100_000), NotRecovered),
            (CancelJob, HostedState::Queued { depth: 1 }, Some(5), Recovered),
            (CancelJob, HostedState::Queued { depth: 1 }, Some(100_000), Unverified),
            (ReconnectViewer, HostedState::Running, None, Recovered),
        ] {
            assert_eq!(check(action, state, age), expected);
        }
        let mut later = inspection(HostedState::Running);
        later.attached = now(false);
        assert_eq!(
            verify_recovery(ReconnectViewer, BEFORE, &later, Some(5)),
            NotRecovered
        );
        later.attached = Observed::Unknown;
        assert_eq!(
            verify_recovery(ReconnectViewer, BEFORE, &later, Some(5)),
            Unverified
        );
        later.state = Observed::Unknown;
        assert_eq!(
            verify_recovery(InterruptTurn, BEFORE, &later, Some(5)),
            Unverified
        );
        // The same read proves nothing about itself.
        assert_eq!(
            verify_recovery(InterruptTurn, 1_000_000, &inspection(HostedState::Idle), None),
            Unverified
        );
    }

    #[test]
    fn only_a_reconnection_ends_nothing() {
        for action in [
            RecoveryAction::ReconnectViewer,
            RecoveryAction::InterruptTurn,
            RecoveryAction::CancelJob,
        ] {
            let proposal = action.proposal();
            let harmless = action == RecoveryAction::ReconnectViewer;
            assert_eq!(proposal.action, action);
            assert_eq!(proposal.reversible, harmless);
            assert_eq!(proposal.impact == RecoveryImpact::NothingStops, harmless);
        }
    }
}
