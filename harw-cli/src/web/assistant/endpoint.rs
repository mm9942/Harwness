//! Browser diagnostics owns a separate, authenticated Client visit. The
//! browser gets ephemeral handles, bounded typed events and decimal strings.
//! Routes, membership pins and operation ids stay in Rust. A grant revision
//! reaches the browser only as a number within a reviewed diagnosis file.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_protocol::endpoint::{
    CapturePurpose, CaptureState, CorrelationId, DiagnosticBundle, DiagnosticDestination,
    DiagnosticEvent, DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticStage,
    EndpointDescriptor as Endpoint, EndpointDescriptorV2 as Detail, EndpointKind, EndpointPresence,
    INVITATION_SECS, MAX_EVENT_V2_BYTES, Observed, SessionInspect,
};
use harw_types::{ContentDigest, SessionId};
use harw_web::assistant::EndpointCommand as Action;
use harwness_sdk::{
    Comparison, EndpointVisit, RecoveryProposal, RecoveryVerification, SourceState, SourceView,
    merge_sources, propose_recovery, verify_recovery,
};
use tokio::sync::watch;

use super::{
    BrowserAccess, Command, Failure, Path, Result, Session, Value, json,
    pairing::{Binding, Review},
    token,
};
use crate::diagnose::{invitation, random_id};

const IDLE: Duration = Duration::from_secs(30);
/// The listed time has run on when a request arrives over the onion route.
const BUNDLE_SLACK_SECS: u16 = 5;

pub(super) struct Monitor {
    visit: Arc<EndpointVisit>,
    heartbeat: watch::Sender<()>,
    rows: Vec<Row>,
    truncated: bool,
    invitation: Option<(String, Instant)>,
    selected: Option<Inspection>,
    compare: Option<Comparing>,
}

struct Row {
    key: String,
    endpoint: Endpoint,
    /// Missing if the host does not report it.
    detail: Option<Detail>,
}

impl Row {
    /// Any other row is a status only and accepts no operation.
    fn reachable(&self) -> bool {
        self.detail
            .as_ref()
            .is_none_or(|detail| detail.presence == EndpointPresence::Reachable)
    }

    fn exports(&self) -> bool {
        self.reachable()
            && self
                .detail
                .as_ref()
                .is_some_and(|detail| detail.protocol >= 2 && detail.rights.export)
    }
}

struct Proposal {
    endpoint: Endpoint,
    review: String,
    seconds: u16,
}

/// A phone and a server for the same chat, from the preview until the result
/// is closed.
struct Comparing {
    /// Keys of both rows.
    phone: String,
    server: String,
    seconds: u16,
    proposal: Option<Pair>,
    run: Option<Run>,
}

/// Both endpoints exactly as reviewed.
struct Pair {
    review: String,
    phone: Endpoint,
    server: Endpoint,
}

struct Run {
    id: CorrelationId,
    phone: SourceView,
    server: SourceView,
    /// Both sources are related by this clock only.
    origin: Instant,
    deadline: Instant,
    done: bool,
}

impl Run {
    fn new(id: CorrelationId, seconds: u16) -> Self {
        let origin = Instant::now();
        Self {
            id,
            phone: SourceView::new(EndpointKind::Android, id),
            server: SourceView::new(EndpointKind::Server, id),
            origin,
            deadline: origin + Duration::from_secs(u64::from(seconds)),
            done: false,
        }
    }

    fn over(&self) -> bool {
        let states = [self.phone.state(), self.server.state()];
        Instant::now() >= self.deadline
            || !states.contains(&SourceState::Reading)
            || states
                .iter()
                .any(|state| matches!(state, SourceState::Ended(_)))
    }
}

/// Whether this row can be one side of a comparison for so many seconds.
fn comparable(row: &Row, kind: EndpointKind, duration_secs: u16) -> bool {
    row.detail.as_ref().is_some_and(|detail| {
        detail.kind == kind
            && CorrelationId::new(1).is_some_and(|id| {
                detail.allows(&Op::StartCorrelated {
                    id,
                    purpose: CapturePurpose::Stalled,
                    duration_secs,
                    max_events: 1,
                    max_bytes: MAX_EVENT_V2_BYTES,
                })
            })
    })
}

/// The file exactly as the browser shows it. Only this text can be saved.
struct Reviewed {
    digest: ContentDigest,
    document: String,
    deadline: Instant,
    dropped: u64,
    omitted: u64,
    gap: bool,
    /// The source has confirmed this content once more.
    exported: bool,
}

impl Reviewed {
    /// The deadline counts from before the request, so it is never later than
    /// that of the source.
    fn new(digest: ContentDigest, bundle: &DiagnosticBundle, asked: Instant) -> Option<Self> {
        let manifest = &bundle.manifest;
        Some(Self {
            digest,
            document: bundle.document()?,
            deadline: asked + Duration::from_secs(u64::from(manifest.retention_secs)),
            dropped: manifest.dropped,
            omitted: manifest.omitted,
            gap: manifest.gap,
            exported: false,
        })
    }

    /// Never says 0 seconds before the deadline, however little is left.
    fn data(&self, now: Instant) -> Value {
        let left = self.deadline.saturating_duration_since(now).as_nanos();
        json!({
            "digest":self.digest, "document":self.document, "size":self.document.len(),
            "seconds":u16::try_from(left.div_ceil(1_000_000_000)).unwrap_or(u16::MAX),
            "dropped":self.dropped.to_string(), "omitted":self.omitted.to_string(),
            "gap":self.gap, "exported":self.exported,
        })
    }
}

#[derive(Default)]
struct Inspection {
    key: String,
    cursor: u64,
    gap: bool,
    dropped: u64,
    events: VecDeque<DiagnosticEvent>,
    subscription: Option<u64>,
    capture: Option<u64>,
    proposal: Option<Proposal>,
    state: Option<&'static str>,
    status: Option<Value>,
    session: Option<Value>,
    /// The shown way to help, its session and when that was read.
    proposed: Option<(SessionId, u64, RecoveryProposal)>,
    receipt: Option<Value>,
    bundle: Option<Reviewed>,
}

impl Inspection {
    /// Check the last proposal against this later read, then replace it. A
    /// proposal stays until the same session moves again, because the browser
    /// does not know when the owner acts.
    fn recover(
        &mut self,
        inspect: &SessionInspect,
        last_event_age_ms: Option<u64>,
    ) -> (Option<RecoveryProposal>, Option<RecoveryVerification>) {
        self.proposed
            .take_if(|(session, ..)| *session != inspect.session);
        let verification = self.proposed.as_ref().map(|(_, before, proposal)| {
            verify_recovery(proposal.action, *before, inspect, last_event_age_ms)
        });
        let recovery = propose_recovery(inspect, last_event_age_ms);
        if let Some(proposal) = recovery {
            self.proposed = Some((inspect.session.clone(), inspect.observed_at, proposal));
        } else if verification == Some(RecoveryVerification::Recovered) {
            self.proposed = None;
        }
        (recovery, verification)
    }
}

/// The same grant, also after its endpoint became unreachable.
fn same_grant(a: &Endpoint, b: &Endpoint) -> bool {
    a.target == b.target && a.domain == b.domain && a.kind == b.kind
}

fn same(a: &Endpoint, b: &Endpoint) -> bool {
    same_grant(a, b) && a.allow_capture == b.allow_capture
}

/// Unknown carries neither a value nor an age, so it never reads as zero.
fn observed<T: serde::Serialize>(observed: &Observed<T>) -> Value {
    let certainty = match observed {
        Observed::Known { .. } => "known",
        Observed::Unknown => "unknown",
        Observed::Partial { .. } => "partial",
        Observed::Stale { .. } => "stale",
    };
    json!({
        "certainty":certainty, "value":observed.value(),
        "age":observed.age_ms().map(|age| age.to_string()),
    })
}

fn detailed(inspect: &SessionInspect, last_event_age_ms: Option<u64>) -> Value {
    json!({
        "reason":inspect.wait_reason(last_event_age_ms),
        "owner":inspect.owner, "observed":inspect.observed_at.to_string(),
        "attached":observed(&inspect.attached), "state":observed(&inspect.state),
        "stage":observed(&inspect.stage), "approval":observed(&inspect.approval),
        "workers":observed(&inspect.workers), "jobs":observed(&inspect.jobs),
        "provider":observed(&inspect.provider_class),
        "request":observed(&inspect.provider_stage),
    })
}

fn new_id() -> Result<u64> {
    random_id().map_err(|_| Failure::Offline)
}

impl Session {
    pub(super) async fn diagnostics(
        &mut self,
        home: &Path,
        access: &BrowserAccess,
        command: Command,
    ) -> Result<Value> {
        if self.selected.is_some() {
            if !matches!(command, Command::Endpoints {}) {
                return Err(Failure::Changed);
            }
            self.clear();
        }
        let mut monitor = match self.monitor.take() {
            Some(monitor) if !monitor.heartbeat.is_closed() => monitor,
            _ if matches!(command, Command::Endpoints {}) => {
                self.clear();
                let visit = self.client.open_endpoint_diagnostics().await?;
                Monitor::new(visit)
            }
            _ => return Err(Failure::Changed),
        };
        monitor.heartbeat.send_replace(());
        monitor.refresh().await?;
        let viewer = monitor.visit.viewer().ok_or(Failure::Denied)?;
        if self
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != &viewer.tenant)
        {
            return Err(Failure::Denied);
        }
        // Never forward a browser action after an enrollment, cookie, host
        // or login change during discovery.
        self.verify(home).await?;
        let result = monitor.perform(home, &self.binding, access, command).await;
        if matches!(
            result,
            Err(Failure::Denied | Failure::Changed | Failure::Expired)
        ) {
            return result;
        }
        self.monitor = Some(monitor);
        result
    }
}

impl Monitor {
    fn new(visit: EndpointVisit) -> Self {
        let visit = Arc::new(visit);
        let source = Arc::downgrade(&visit);
        let (heartbeat, mut pulses) = watch::channel(());
        // Browser loss must also end the original diagnostic visit if a
        // pagehide request never arrives. No automatic reconnect or replay.
        tokio::spawn(async move {
            while matches!(
                tokio::time::timeout(IDLE, pulses.changed()).await,
                Ok(Ok(()))
            ) {}
            if let Some(visit) = source.upgrade() {
                visit.close();
            }
        });
        Self {
            visit,
            heartbeat,
            rows: Vec::new(),
            truncated: false,
            invitation: None,
            selected: None,
            compare: None,
        }
    }

    async fn refresh(&mut self) -> Result<()> {
        let listing = self.visit.listing().await?;
        if self
            .invitation
            .as_ref()
            .is_some_and(|(_, until)| *until <= Instant::now())
            || listing.rows.iter().any(|(e, _)| {
                e.kind == EndpointKind::Android
                    && !self.rows.iter().any(|row| same_grant(e, &row.endpoint))
            })
        {
            self.invitation = None;
        }
        let mut rows = Vec::new();
        for (endpoint, detail) in listing.rows {
            let known = self
                .rows
                .iter()
                .find(|old| same_grant(&old.endpoint, &endpoint));
            let key = match known {
                Some(old) => old.key.clone(),
                None => token()?,
            };
            rows.push(Row {
                key,
                endpoint,
                detail,
            });
        }
        // The subscription and capture of a lost endpoint end with it.
        if self.selected.as_ref().is_some_and(|selected| {
            !rows
                .iter()
                .any(|row| row.key == selected.key && row.reachable())
        }) {
            self.selected = None;
        }
        if let Some(selected) = &mut self.selected
            && (selected.reviewed(Instant::now()).is_none()
                || !rows
                    .iter()
                    .any(|row| row.key == selected.key && row.exports()))
        {
            selected.bundle = None;
        }
        // An open review is about exactly these two rows.
        if self.compare.as_ref().is_some_and(|compare| {
            compare.proposal.is_some()
                && [&compare.phone, &compare.server]
                    .iter()
                    .any(|key| !rows.iter().any(|row| row.key == **key && row.reachable()))
        }) {
            self.compare = None;
        }
        self.rows = rows;
        self.truncated = listing.truncated;
        Ok(())
    }

    async fn perform(
        &mut self,
        home: &Path,
        binding: &Binding,
        access: &BrowserAccess,
        command: Command,
    ) -> Result<Value> {
        match command {
            Command::Endpoints {} => self.advance().await,
            Command::InviteEndpoint {} if self.selected.is_none() && self.invitation.is_none() => {
                let code = invitation().map_err(|_| Failure::Offline)?;
                let until = Instant::now() + Duration::from_secs(INVITATION_SECS);
                self.visit.invite(code).await?;
                self.invitation = Some((code.to_string(), until));
            }
            Command::Endpoint {
                target,
                operation: Action::PreviewCompare { server, seconds },
            } => self.preview_compare(home, binding, target, server, seconds)?,
            Command::Endpoint {
                target,
                operation: Action::StartCompare { review },
            } => {
                self.start_compare(home, binding, access, &target, &review)
                    .await?;
            }
            Command::Endpoint {
                target,
                operation: Action::StopCompare {},
            } => {
                if self.compare.as_ref().is_none_or(|c| c.phone != target) {
                    return Err(Failure::Invalid);
                }
                if self.comparing() {
                    self.finish().await;
                } else {
                    self.compare = None;
                }
            }
            Command::Endpoint { .. } if self.comparing() => return Err(Failure::Invalid),
            Command::Endpoint { target, operation } => {
                let row = self
                    .rows
                    .iter()
                    .find(|row| row.key == target)
                    .ok_or(Failure::Changed)?;
                if row.reachable() {
                    if matches!(operation, Action::Select {}) && self.selected.is_none() {
                        self.compare = None;
                        self.selected = Some(Inspection {
                            key: target.clone(),
                            ..Default::default()
                        });
                    }
                    let selected = self
                        .selected
                        .as_mut()
                        .filter(|s| s.key == target)
                        .ok_or(Failure::Changed)?;
                    selected
                        .perform(&self.visit, row, operation, home, binding, access)
                        .await?;
                } else {
                    // Show the status. Nothing is sent and the visit stays.
                    self.selected = None;
                }
            }
            _ => return Err(Failure::Invalid),
        }
        // Reconfirm the exact grant on delivery, including local preview
        // responses and opaque handles derived from previous observations.
        self.refresh().await?;
        Ok(self.data())
    }

    fn comparing(&self) -> bool {
        self.compare
            .as_ref()
            .and_then(|compare| compare.run.as_ref())
            .is_some_and(|run| !run.done)
    }

    fn row(&self, key: &str) -> Result<&Row> {
        self.rows
            .iter()
            .find(|row| row.key == key)
            .ok_or(Failure::Changed)
    }

    fn preview_compare(
        &mut self,
        home: &Path,
        binding: &Binding,
        phone_key: String,
        server_key: String,
        seconds: u16,
    ) -> Result<()> {
        if self.selected.is_some() || self.comparing() {
            return Err(Failure::Invalid);
        }
        if !self.visit.correlates() {
            return Err(Failure::Unsupported);
        }
        let (phone, server) = (self.row(&phone_key)?, self.row(&server_key)?);
        if !comparable(phone, EndpointKind::Android, seconds)
            || !comparable(server, EndpointKind::Server, seconds)
        {
            return Err(Failure::Invalid);
        }
        let (phone, server) = (phone.endpoint.clone(), server.endpoint.clone());
        let review = Review {
            id: token()?,
            summary: format!(
                "Diagnose · Vergleich · Handy {} · Freigabe {} · Server {} · Freigabe {} · Schritte und Zeiten für höchstens {seconds} s",
                phone.target.node.as_str(),
                phone.target.grant_revision,
                server.target.node.as_str(),
                server.target.grant_revision,
            ),
        };
        binding
            .reviews(home, vec![review.clone()])
            .map_err(|_| Failure::Review)?;
        self.compare = Some(Comparing {
            phone: phone_key,
            server: server_key,
            seconds,
            proposal: Some(Pair {
                review: review.id,
                phone,
                server,
            }),
            run: None,
        });
        Ok(())
    }

    async fn start_compare(
        &mut self,
        home: &Path,
        binding: &Binding,
        access: &BrowserAccess,
        target: &str,
        review: &str,
    ) -> Result<()> {
        let compare = self
            .compare
            .as_ref()
            .filter(|compare| compare.phone == target)
            .ok_or(Failure::Review)?;
        let pair = compare
            .proposal
            .as_ref()
            .filter(|pair| pair.review == review)
            .ok_or(Failure::Review)?;
        let (phone, server) = (self.row(&compare.phone)?, self.row(&compare.server)?);
        let seconds = compare.seconds;
        if !same(&phone.endpoint, &pair.phone)
            || !same(&server.endpoint, &pair.server)
            || !comparable(phone, EndpointKind::Android, seconds)
            || !comparable(server, EndpointKind::Server, seconds)
        {
            return Err(Failure::Review);
        }
        let (Some(phone), Some(server)) = (phone.detail.clone(), server.detail.clone()) else {
            return Err(Failure::Review);
        };
        let id = CorrelationId::new(new_id()?).ok_or(Failure::Offline)?;
        binding
            .authorize(home, review, access.code.as_deref().ok_or(Failure::Review)?)
            .map_err(|_| Failure::Review)?;
        let Some(compare) = &mut self.compare else {
            return Err(Failure::Review);
        };
        compare.proposal = None;
        let run = compare.run.insert(Run::new(id, seconds));
        // A failed start leaves its values unknown and the other one goes on.
        for (detail, view) in [(&server, &mut run.server), (&phone, &mut run.phone)] {
            let _ = self
                .visit
                .start_correlated(detail, view, CapturePurpose::Stalled, seconds)
                .await;
        }
        if run.over() {
            self.finish().await;
        }
        Ok(())
    }

    /// Read both sources once, one after the other.
    async fn advance(&mut self) {
        let Some(Comparing {
            phone,
            server,
            run: Some(run),
            ..
        }) = &mut self.compare
        else {
            return;
        };
        if run.done {
            return;
        }
        for (key, view) in [(server, &mut run.server), (phone, &mut run.phone)] {
            if view.state() != SourceState::Reading || Instant::now() >= run.deadline {
                continue;
            }
            let detail = self
                .rows
                .iter()
                .find(|row| row.key == *key && row.reachable())
                .and_then(|row| row.detail.as_ref());
            match detail {
                // A failed read is noted in the view.
                Some(detail) => {
                    let _ = self.visit.read_correlated(detail, view, run.origin).await;
                }
                None => view.lose(),
            }
        }
        if run.over() {
            self.finish().await;
        }
    }

    /// End both captures, also after a start whose answer was lost. The
    /// result stays until it is closed.
    async fn finish(&mut self) {
        let Some(Comparing {
            phone,
            server,
            run: Some(run),
            ..
        }) = &mut self.compare
        else {
            return;
        };
        run.done = true;
        let id = run.id.get();
        for (key, view) in [(server, &run.server), (phone, &run.phone)] {
            if view.state() != SourceState::Waiting
                && let Some(row) = self.rows.iter().find(|row| row.key == *key)
            {
                let _ = self
                    .visit
                    .query(&row.endpoint, Op::StopCapture { id })
                    .await;
            }
        }
    }

    fn data(&self) -> Value {
        let rows: Vec<_> = self.rows.iter().map(|Row { key, endpoint, detail }| {
            let detail = detail.as_ref();
            json!({
                "key":key, "node": endpoint.target.node, "kind": endpoint.kind, "domain":endpoint.domain,
                "seconds": endpoint.remaining_secs, "capture": endpoint.allow_capture,
                "presence":detail.map(|d| d.presence),
                "observed":detail.map(|d| d.observed_at.to_string()),
                "identity":detail.map(|d| json!({
                    "tenant":d.tenant, "issuer":d.issuer, "owner":d.owner, "device":d.device,
                    "protocol":d.protocol, "features":d.features,
                })),
                "rights":detail.map(|d| d.rights),
            })
        }).collect();
        let invitation = self.invitation.as_ref().map(|(code, until)| {
            json!({
                "code":code, "seconds":until.saturating_duration_since(Instant::now()).as_secs(),
            })
        });
        json!({"endpoints":rows, "truncated":self.truncated, "invitation":invitation, "inspection":self.selected.as_ref().map(Inspection::data), "compare":self.compare.as_ref().map(Comparing::data)})
    }
}

impl Comparing {
    /// The browser gets neither the capture id nor an alias or epoch.
    fn data(&self) -> Value {
        let merged = self
            .run
            .as_ref()
            .map(|run| merge_sources(&run.phone, &run.server));
        let lane = |pick: fn(&Comparison) -> &Observed<DiagnosticStage>| {
            observed(merged.as_ref().map_or(&Observed::Unknown, pick))
        };
        let sources: Vec<_> = self
            .run
            .iter()
            .flat_map(|run| [&run.phone, &run.server])
            .map(|view| json!({"kind":view.kind(), "state":view.state().name(), "gap":view.gap()}))
            .collect();
        let events: Vec<_> = merged
            .iter()
            .flat_map(|merged| &merged.events)
            .map(|event| {
                json!({
                    "source":event.source, "stage":event.stage,
                    "from":event.earliest_ms.map(|ms| ms.to_string()),
                    "to":event.latest_ms.to_string(),
                    "certain":event.certain, "round":event.round,
                })
            })
            .collect();
        json!({
            "phone":self.phone, "server":self.server, "seconds":self.seconds,
            "running":self.run.as_ref().is_some_and(|run| !run.done),
            "proposal":self.proposal.as_ref().map(|pair| &pair.review),
            "finding":merged.as_ref().map(|merged| merged.finding.name()),
            "same":merged.as_ref().and_then(|merged| merged.same_chat),
            "ui":lane(|merged| &merged.ui), "stream":lane(|merged| &merged.stream),
            "work":lane(|merged| &merged.server),
            "sources":sources, "events":events,
        })
    }
}

impl Inspection {
    fn reviewed(&self, now: Instant) -> Option<&Reviewed> {
        self.bundle.as_ref().filter(|bundle| now < bundle.deadline)
    }

    fn data(&self) -> Value {
        let now = Instant::now();
        let events: Vec<_> = self.events.iter().map(|event| json!({
            "sequence":event.sequence.to_string(), "stage":event.stage, "elapsed":event.elapsed_ms.to_string(),
        })).collect();
        json!({
            "key":self.key, "cursor":self.cursor.to_string(), "gap":self.gap,
            "dropped":self.dropped.to_string(), "events":events,
            "subscribed":self.subscription.is_some(), "capturing":self.capture.is_some(),
            "proposal":self.proposal.as_ref().map(|p|json!({"review":p.review,"seconds":p.seconds})),
            "state":self.state, "status":self.status, "session":self.session, "receipt":self.receipt,
            "bundle":self.reviewed(now).map(|bundle| bundle.data(now)),
        })
    }

    /// Ask for one bundle and keep it for review. Never repeated.
    async fn preview_bundle(
        &mut self,
        visit: &EndpointVisit,
        row: &Row,
        seconds: u16,
    ) -> Result<()> {
        self.bundle = None;
        let Some(detail) = row.detail.as_ref().filter(|_| row.exports()) else {
            return Err(Failure::Invalid);
        };
        let left = detail.remaining_secs.saturating_sub(BUNDLE_SLACK_SECS);
        let operation = Op::BundlePreview {
            captures: Vec::new(),
            destination: DiagnosticDestination::File,
            retention_secs: seconds.min(left),
        };
        if !detail.allows(&operation) {
            return Err(Failure::Invalid);
        }
        let asked = Instant::now();
        match visit.query_v2(detail, operation).await? {
            Reply::Bundle { digest, bundle } => {
                self.bundle =
                    Some(Reviewed::new(digest, &bundle, asked).ok_or(Failure::Unsupported)?);
            }
            other => self.refuse(&other)?,
        }
        Ok(())
    }

    /// The digest which the browser names must be the one under review.
    fn chosen(&self, digest: &str) -> Result<ContentDigest> {
        let digest: ContentDigest = digest.parse().map_err(|_| Failure::Invalid)?;
        self.reviewed(Instant::now())
            .filter(|bundle| bundle.digest == digest)
            .map(|bundle| bundle.digest)
            .ok_or(Failure::Invalid)
    }

    /// Release the shown text for saving, if the source still has exactly it.
    async fn export_bundle(
        &mut self,
        visit: &EndpointVisit,
        row: &Row,
        digest: &str,
    ) -> Result<()> {
        let digest = self.chosen(digest)?;
        let Some(detail) = row.detail.as_ref().filter(|_| row.exports()) else {
            return Err(Failure::Invalid);
        };
        match visit.query_v2(detail, Op::BundleExport { digest }).await? {
            Reply::Bundle { bundle, .. } => {
                let document = bundle.document();
                match &mut self.bundle {
                    Some(kept) if document.as_ref() == Some(&kept.document) => {
                        kept.exported = true;
                    }
                    _ => {
                        self.bundle = None;
                        return Err(Failure::Changed);
                    }
                }
            }
            other => {
                if matches!(other, Reply::Unavailable) {
                    self.bundle = None;
                }
                self.refuse(&other)?;
            }
        }
        Ok(())
    }

    fn refuse(&mut self, reply: &Reply) -> Result<()> {
        self.state = Some(match reply {
            Reply::Unavailable => "unavailable",
            Reply::Busy => "busy",
            _ => return Err(Failure::Invalid),
        });
        Ok(())
    }

    async fn perform(
        &mut self,
        visit: &EndpointVisit,
        row: &Row,
        action: Action,
        home: &Path,
        binding: &Binding,
        access: &BrowserAccess,
    ) -> Result<()> {
        let endpoint = &row.endpoint;
        self.state = None;
        let op = match action {
            Action::Select {} | Action::Status {} => Op::Status,
            Action::Poll {} => {
                if let Some(id) = self.subscription {
                    self.request(
                        visit,
                        row,
                        Op::Next {
                            id,
                            after: self.cursor,
                        },
                    )
                    .await?;
                }
                if let Some(id) = self.capture {
                    self.request(visit, row, Op::CaptureStatus { id }).await?;
                }
                return Ok(());
            }
            Action::Snapshot { reset } => {
                if reset {
                    self.cursor = 0;
                    self.gap = false;
                    self.events.clear();
                }
                Op::Snapshot { after: self.cursor }
            }
            Action::Subscribe { seconds } if self.subscription.is_none() => Op::Subscribe {
                id: new_id()?,
                after: self.cursor,
                duration_secs: seconds,
            },
            Action::Unsubscribe {} => Op::Unsubscribe {
                id: self.subscription.ok_or(Failure::Invalid)?,
            },
            Action::PreviewCapture { seconds } if self.capture.is_none() => {
                if !endpoint.allows(&Op::StartCapture {
                    id: 1,
                    duration_secs: seconds,
                }) {
                    return Err(Failure::Invalid);
                }
                let review = Review {
                    id: token()?,
                    summary: format!(
                        "Diagnose · {:?} · {} · {:?} · Freigabe {} · Fortschrittsereignisse für höchstens {seconds} s",
                        endpoint.kind,
                        endpoint.target.node.as_str(),
                        endpoint.domain,
                        endpoint.target.grant_revision,
                    ),
                };
                binding
                    .reviews(home, vec![review.clone()])
                    .map_err(|_| Failure::Review)?;
                self.proposal = Some(Proposal {
                    endpoint: endpoint.clone(),
                    review: review.id,
                    seconds,
                });
                return Ok(());
            }
            Action::StartCapture { review } if self.capture.is_none() => {
                let proposal = self
                    .proposal
                    .as_ref()
                    .filter(|p| {
                        p.review == review
                            && same(endpoint, &p.endpoint)
                            && p.seconds <= endpoint.remaining_secs
                    })
                    .ok_or(Failure::Review)?;
                let id = new_id()?;
                binding
                    .authorize(
                        home,
                        &review,
                        access.code.as_deref().ok_or(Failure::Review)?,
                    )
                    .map_err(|_| Failure::Review)?;
                let duration_secs = proposal.seconds;
                self.proposal = None;
                self.capture = Some(id);
                self.receipt = None;
                Op::StartCapture { id, duration_secs }
            }
            Action::StopCapture {} => Op::StopCapture {
                id: self.capture.ok_or(Failure::Invalid)?,
            },
            Action::CaptureStatus {} => Op::CaptureStatus {
                id: self.capture.ok_or(Failure::Invalid)?,
            },
            Action::Inspect { session } => {
                let session = match (endpoint.kind, session) {
                    (EndpointKind::Server, Some(session)) => {
                        SessionId::try_from_str(session).map_err(|_| Failure::Invalid)?
                    }
                    (EndpointKind::Android, None) => {
                        let shared = match &row.detail {
                            Some(detail) => visit.shared_session(detail).await?,
                            None => None,
                        };
                        let Some(session) = shared else {
                            self.session = None;
                            self.proposed = None;
                            self.state = Some("unavailable");
                            return Ok(());
                        };
                        session
                    }
                    _ => return Err(Failure::Invalid),
                };
                if row.detail.as_ref().is_some_and(|d| d.protocol >= 2) {
                    Op::InspectV2 { session }
                } else {
                    Op::Inspect { session }
                }
            }
            Action::PreviewBundle { seconds } => {
                return self.preview_bundle(visit, row, seconds).await;
            }
            Action::ExportBundle { digest } => {
                return self.export_bundle(visit, row, &digest).await;
            }
            Action::DiscardBundle {} => {
                self.bundle = None;
                return Ok(());
            }
            _ => return Err(Failure::Invalid),
        };
        self.request(visit, row, op).await
    }

    async fn request(&mut self, visit: &EndpointVisit, row: &Row, op: Op) -> Result<()> {
        let endpoint = &row.endpoint;
        // Only a full inspection needs the verified details.
        let detail = row
            .detail
            .as_ref()
            .filter(|_| matches!(op, Op::InspectV2 { .. }));
        let reply = match detail {
            Some(detail) => visit.query_v2(detail, op.clone()).await,
            None => visit.query(endpoint, op.clone()).await,
        };
        let result = match reply {
            Ok(reply) => reply,
            Err(error) => {
                let (Op::StartCapture { id, .. } | Op::StopCapture { id }) = op else {
                    return Err(error.into());
                };
                // A lost acknowledgement permits a status request only.
                let reason = Failure::from(error);
                if matches!(reason, Failure::Denied | Failure::Expired) {
                    return Err(reason);
                }
                visit
                    .query(endpoint, Op::CaptureStatus { id })
                    .await
                    .map_err(|_| Failure::Unknown)?
            }
        };
        match result {
            Reply::Events {
                cursor,
                dropped,
                gap,
                events,
                ..
            } => {
                if gap {
                    self.events.clear();
                }
                self.gap |= gap;
                self.cursor = cursor;
                self.dropped = dropped;
                self.events.extend(events);
                while self.events.len() > 96 {
                    self.events.pop_front();
                }
                if let Op::Subscribe { id, .. } = op {
                    self.subscription = Some(id);
                }
            }
            Reply::Unsubscribed { .. } => self.subscription = None,
            Reply::Capture {
                id,
                remaining_secs,
                state,
            } => {
                self.capture = (state == CaptureState::Active).then_some(id);
                self.receipt = Some(json!({"seconds":remaining_secs, "state":state}));
            }
            Reply::Status {
                last_event_age_ms,
                active_captures,
                subscriptions,
            } => {
                self.status = Some(json!({
                    "age":last_event_age_ms.map(|v| v.to_string()),
                    "captures":active_captures, "subscriptions":subscriptions,
                }))
            }
            Reply::Inspection {
                session,
                state,
                last_event_age_ms,
            } => {
                self.proposed = None;
                self.session = Some(json!({
                    "id":session.as_str(),"state":format!("{state:?}"),
                    "age":last_event_age_ms.map(|v| v.to_string()), "detail":null,
                }))
            }
            Reply::InspectionV2 {
                last_event_age_ms,
                inspect,
            } => {
                let (recovery, verification) = self.recover(&inspect, last_event_age_ms);
                let state = inspect.state.value();
                self.session = Some(json!({
                    "id":inspect.session.as_str(),
                    "state":state.map_or_else(|| "unknown".into(), |state| format!("{state:?}")),
                    "age":last_event_age_ms.map(|v| v.to_string()), "detail":detailed(&inspect, last_event_age_ms),
                    "recovery":recovery, "verification":verification,
                }))
            }
            // Rights arrive with the directory and are never requested here.
            // A comparison and a bundle are read elsewhere.
            Reply::Capabilities { .. } | Reply::Correlated { .. } | Reply::Bundle { .. } => {
                return Err(Failure::Invalid);
            }
            Reply::Unavailable => {
                if matches!(op, Op::Next { .. } | Op::Unsubscribe { .. }) {
                    self.subscription = None;
                }
                if matches!(
                    op,
                    Op::CaptureStatus { .. } | Op::StopCapture { .. } | Op::StartCapture { .. }
                ) {
                    self.capture = None;
                    self.receipt = None;
                }
                if matches!(op, Op::Inspect { .. } | Op::InspectV2 { .. }) {
                    self.session = None;
                    self.proposed = None;
                }
                self.state = Some("unavailable");
            }
            Reply::Busy | Reply::Conflict => {
                if matches!(op, Op::StartCapture { .. }) {
                    self.capture = None;
                }
                self.state = Some(if matches!(result, Reply::Busy) {
                    "busy"
                } else {
                    "conflict"
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::{
        HostedState,
        endpoint::{
            BUNDLE_FORMAT, BundleManifest, CorrelatedPage, DiagnosticDomain, DiagnosticEventV2,
            DiagnosticRights, EndpointRef, LastProgress, PendingApproval, SessionOwner, WorkCounts,
        },
    };
    use harw_types::NodeId;

    #[test]
    fn a_proposal_is_checked_only_against_a_later_read_of_its_session() -> Result<()> {
        const STILL: Option<u64> = Some(120_000);
        let read = |session: &str, observed_at, state| -> Result<SessionInspect> {
            Ok(SessionInspect {
                session: SessionId::try_from_str(session).map_err(|_| Failure::Invalid)?,
                owner: SessionOwner::Server,
                observed_at,
                attached: Observed::Unknown,
                state: Observed::Known {
                    value: state,
                    age_ms: 0,
                },
                stage: Observed::Unknown,
                approval: Observed::Unknown,
                workers: Observed::Unknown,
                jobs: Observed::Unknown,
                provider_class: Observed::Unknown,
                provider_stage: Observed::Unknown,
            })
        };
        let mut view = Inspection::default();
        let running = HostedState::Running;

        let (recovery, verification) =
            view.recover(&read("one", 1_000_000, running.clone())?, STILL);
        assert!(recovery.is_some() && verification.is_none());
        let (recovery, verification) =
            view.recover(&read("one", 1_030_000, running.clone())?, STILL);
        assert!(recovery.is_some());
        assert_eq!(verification, Some(RecoveryVerification::NotRecovered));
        let (recovery, verification) =
            view.recover(&read("one", 1_060_000, running.clone())?, None);
        assert!(recovery.is_none() && view.proposed.is_some());
        assert_eq!(verification, Some(RecoveryVerification::Unverified));
        let (recovery, verification) =
            view.recover(&read("one", 1_090_000, HostedState::Idle)?, STILL);
        assert!(recovery.is_none() && view.proposed.is_none());
        assert_eq!(verification, Some(RecoveryVerification::Recovered));

        view.recover(&read("one", 1_100_000, running)?, STILL);
        let (recovery, verification) =
            view.recover(&read("two", 1_110_000, HostedState::Idle)?, STILL);
        assert!(recovery.is_none() && verification.is_none() && view.proposed.is_none());
        Ok(())
    }

    #[test]
    fn an_unknown_value_has_neither_a_value_nor_an_age() {
        assert_eq!(
            observed(&Observed::<WorkCounts>::Unknown),
            json!({"certainty":"unknown", "value":null, "age":null})
        );
        assert_eq!(
            observed(&Observed::Partial {
                value: WorkCounts::default(),
                age_ms: 0,
            }),
            json!({
                "certainty":"partial",
                "value":{"running":0, "waiting":0, "done":0, "failed":0},
                "age":"0",
            })
        );
        assert_eq!(
            observed(&Observed::<Option<PendingApproval>>::Stale {
                value: None,
                age_ms: u64::MAX,
            }),
            json!({"certainty":"stale", "value":null, "age":u64::MAX.to_string()})
        );
    }

    #[test]
    fn a_lost_capture_right_keeps_the_row_but_not_the_proposal()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let reachable = Endpoint {
            target: EndpointRef {
                node: NodeId::try_from_str("phone")?,
                runtime_epoch: 1,
                grant_revision: 2,
                route_epoch: 3,
            },
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            allow_capture: true,
            remaining_secs: 60,
        };
        let offline = Endpoint {
            allow_capture: false,
            remaining_secs: 50,
            ..reachable.clone()
        };
        assert!(same_grant(&reachable, &offline));
        assert!(!same(&reachable, &offline));
        let mut replaced = offline.clone();
        replaced.target.grant_revision += 1;
        assert!(!same_grant(&reachable, &replaced));
        assert!(
            Row {
                key: "row".into(),
                endpoint: offline,
                detail: None,
            }
            .reachable()
        );
        Ok(())
    }

    #[test]
    fn only_a_recordable_ui_phone_and_a_server_are_compared()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("phone")?;
        let detail = Detail {
            target: EndpointRef {
                node: node.clone(),
                runtime_epoch: 1,
                grant_revision: 2,
                route_epoch: 3,
            },
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Ui,
            tenant: harw_types::TenantId::try_from_str("tenant")?,
            issuer: NodeId::try_from_str("server")?,
            owner: "owner".into(),
            device: Some(harw_types::DeviceId::try_from_str("device")?),
            protocol: 2,
            features: Vec::new(),
            presence: EndpointPresence::Reachable,
            observed_at: 1,
            remaining_secs: 60,
            rights: DiagnosticRights {
                read: true,
                subscribe: true,
                capture: true,
                ..DiagnosticRights::default()
            },
        };
        let row = |detail: Detail| Row {
            key: "row".into(),
            endpoint: detail.to_v1(),
            detail: Some(detail),
        };
        let phone = row(detail.clone());
        assert!(comparable(&phone, EndpointKind::Android, 60));
        assert!(!comparable(&phone, EndpointKind::Android, 61));
        assert!(!comparable(&phone, EndpointKind::Server, 60));
        let stream = row(Detail {
            domain: DiagnosticDomain::Stream,
            ..detail.clone()
        });
        assert!(!comparable(&stream, EndpointKind::Android, 60));
        let mut unrecorded = detail.clone();
        unrecorded.rights.capture = false;
        assert!(!comparable(&row(unrecorded), EndpointKind::Android, 60));
        let server = row(Detail {
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            device: None,
            issuer: node,
            ..detail
        });
        assert!(comparable(&server, EndpointKind::Server, 60));
        let mut older = server;
        older.detail = None;
        assert!(!comparable(&older, EndpointKind::Server, 60));
        Ok(())
    }

    #[test]
    fn a_comparison_shows_unknown_as_null_and_names_no_id()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let id = CorrelationId::new(555_666_777).ok_or("zero")?;
        let mut compare = Comparing {
            phone: "phone-row".into(),
            server: "server-row".into(),
            seconds: 20,
            proposal: None,
            run: None,
        };
        let unknown = json!({"certainty":"unknown", "value":null, "age":null});
        let waiting = compare.data();
        assert_eq!(waiting["running"], json!(false));
        assert_eq!(waiting["finding"], json!(null));
        assert_eq!(waiting["same"], json!(null));
        assert_eq!(waiting["work"], unknown);
        assert_eq!(waiting["sources"], json!([]));

        let alias = id.alias(&SessionId::try_from_str("private-chat")?, None);
        let mut run = Run::new(id, 20);
        assert!(run.over());
        run.phone.apply(
            1_000,
            1_100,
            Reply::Correlated {
                page: Box::new(CorrelatedPage {
                    id,
                    source_epoch: 987_654_321,
                    elapsed_ms: 1_000,
                    session: Some(alias),
                    last: LastProgress {
                        ui: Observed::Unknown,
                        stream: Observed::Known {
                            value: DiagnosticStage::AnswerProgress,
                            age_ms: 0,
                        },
                        server: Observed::Unknown,
                    },
                    cursor: 1,
                    gap: false,
                    remaining_secs: 10,
                    events: vec![DiagnosticEventV2 {
                        source_epoch: 987_654_321,
                        sequence: 1,
                        elapsed_ms: 0,
                        wall_time: None,
                        uncertainty_ms: None,
                        alias: Some(alias),
                        stage: DiagnosticStage::AnswerProgress,
                    }],
                }),
            },
        );
        assert!(!run.over());
        run.server.lose();
        compare.run = Some(run);
        let data = compare.data();
        let text = data.to_string();
        for private in [
            "private-chat".to_owned(),
            "555666777".to_owned(),
            "987654321".to_owned(),
            alias.get().to_string(),
        ] {
            assert!(!text.contains(&private));
        }
        assert_eq!(data["running"], json!(true));
        assert_eq!(data["finding"], json!("unknown"));
        assert_eq!(data["ui"], unknown);
        assert_eq!(data["stream"]["age"], json!("0"));
        assert_eq!(data["events"][0]["from"], json!(null));
        assert_eq!(data["events"][0]["to"], json!("101"));
        assert_eq!(data["events"][0]["round"], json!(1));
        assert_eq!(data["sources"][1]["state"], json!("lost"));
        Ok(())
    }

    fn bundle() -> Option<DiagnosticBundle> {
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            runtime_epoch: 3,
            grant_revision: 4,
            created_at: None,
            elapsed_ms: 5,
            destination: DiagnosticDestination::File,
            retention_secs: 30,
            captures: Vec::new(),
            dropped: 2,
            omitted: 0,
            gap: false,
        };
        DiagnosticBundle::fit(manifest, None, Vec::new())
    }

    #[test]
    fn the_browser_gets_exactly_the_reviewed_file_until_its_deadline()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let bundle = bundle().ok_or("bundle")?;
        let digest = bundle.digest().ok_or("digest")?;
        let document = bundle.document().ok_or("document")?;
        let now = Instant::now();
        let mut inspection = Inspection {
            key: "row".into(),
            ..Default::default()
        };
        assert_eq!(inspection.data()["bundle"], json!(null));
        assert!(matches!(
            inspection.chosen(&digest.to_string()),
            Err(Failure::Invalid)
        ));
        inspection.bundle = Reviewed::new(digest, &bundle, now);
        let data = inspection.reviewed(now).ok_or("kept")?.data(now);
        assert_eq!(
            data,
            json!({
                "digest":digest.to_string(), "document":document, "size":document.len(),
                "seconds":30, "dropped":"2", "omitted":"0", "gap":true, "exported":false,
            })
        );
        for private in ["session", "node", "device", "tenant", "issuer", "approval"] {
            assert!(!data.to_string().contains(private));
        }
        assert!(matches!(
            inspection.chosen(&digest.to_string()),
            Ok(chosen) if chosen == digest
        ));
        // An earlier digest or free text never selects the current file.
        for other in [
            ContentDigest::of(b"earlier").to_string(),
            "x".into(),
            String::new(),
        ] {
            assert!(matches!(inspection.chosen(&other), Err(Failure::Invalid)));
        }
        let late = now + Duration::from_secs(30);
        let last = late - Duration::from_nanos(1);
        let kept = inspection.reviewed(last).ok_or("last moment")?;
        assert_eq!(kept.data(last)["seconds"], json!(1));
        assert!(inspection.reviewed(late).is_none());
        Ok(())
    }

    #[test]
    fn only_a_reachable_row_with_the_right_exports()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("server")?;
        let mut detail = Detail {
            target: EndpointRef {
                node: node.clone(),
                runtime_epoch: 1,
                grant_revision: 2,
                route_epoch: 3,
            },
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            tenant: harw_types::TenantId::try_from_str("tenant")?,
            issuer: node,
            owner: "owner".into(),
            device: None,
            protocol: 2,
            features: Vec::new(),
            presence: EndpointPresence::Reachable,
            observed_at: 1,
            remaining_secs: 60,
            rights: DiagnosticRights {
                read: true,
                ..DiagnosticRights::default()
            },
        };
        let exports = |detail: Option<&Detail>, endpoint: Endpoint| {
            Row {
                key: "row".into(),
                endpoint,
                detail: detail.cloned(),
            }
            .exports()
        };
        assert!(!exports(Some(&detail), detail.to_v1()));
        detail.rights.export = true;
        assert!(exports(Some(&detail), detail.to_v1()));
        assert!(!exports(None, detail.to_v1()));
        detail.presence = EndpointPresence::Offline;
        assert!(!exports(Some(&detail), detail.to_v1()));
        Ok(())
    }
}
