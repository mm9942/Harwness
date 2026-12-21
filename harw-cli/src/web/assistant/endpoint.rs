//! Browser diagnostics owns a separate, authenticated Client visit. The
//! browser gets ephemeral handles, bounded typed events and decimal strings.
//! Grant revisions, routes, membership pins and operation ids stay in Rust.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_protocol::endpoint::{
    CaptureState, DiagnosticEvent, DiagnosticOperation as Op, DiagnosticResult as Reply,
    EndpointDescriptor as Endpoint, EndpointKind, INVITATION_SECS,
};
use harw_types::SessionId;
use harw_web::assistant::EndpointCommand as Action;
use harwness_sdk::EndpointVisit;
use tokio::sync::watch;

use super::{
    BrowserAccess, Command, Failure, Path, Result, Session, Value, json,
    pairing::{Binding, Review},
    token,
};
use crate::diagnose::{invitation, random_id};

const IDLE: Duration = Duration::from_secs(30);

pub(super) struct Monitor {
    visit: Arc<EndpointVisit>,
    heartbeat: watch::Sender<()>,
    rows: Vec<(String, Endpoint)>,
    invitation: Option<(String, Instant)>,
    selected: Option<Inspection>,
}

struct Proposal {
    endpoint: Endpoint,
    review: String,
    seconds: u16,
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
    receipt: Option<Value>,
}

fn same(a: &Endpoint, b: &Endpoint) -> bool {
    a.target == b.target
        && a.domain == b.domain
        && a.kind == b.kind
        && a.allow_capture == b.allow_capture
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
            invitation: None,
            selected: None,
        }
    }

    async fn refresh(&mut self) -> Result<()> {
        let endpoints = self.visit.directory().await?;
        if self
            .invitation
            .as_ref()
            .is_some_and(|(_, until)| *until <= Instant::now())
            || endpoints.iter().any(|e| {
                e.kind == EndpointKind::Android && !self.rows.iter().any(|(_, row)| same(e, row))
            })
        {
            self.invitation = None;
        }
        let mut rows = Vec::new();
        for row in endpoints {
            let key = match self.rows.iter().find(|(_, old)| same(old, &row)) {
                Some((key, _)) => key.clone(),
                None => token()?,
            };
            rows.push((key, row));
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|selected| !rows.iter().any(|(key, _)| key == &selected.key))
        {
            self.selected = None;
        }
        self.rows = rows;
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
            Command::Endpoints {} => {}
            Command::InviteEndpoint {} if self.selected.is_none() && self.invitation.is_none() => {
                let code = invitation().map_err(|_| Failure::Offline)?;
                let until = Instant::now() + Duration::from_secs(INVITATION_SECS);
                self.visit.invite(code).await?;
                self.invitation = Some((code.to_string(), until));
            }
            Command::Endpoint { target, operation } => {
                let (_, endpoint) = self
                    .rows
                    .iter()
                    .find(|(key, _)| key == &target)
                    .ok_or(Failure::Changed)?;
                if matches!(operation, Action::Select {}) && self.selected.is_none() {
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
                    .perform(&self.visit, endpoint, operation, home, binding, access)
                    .await?;
            }
            _ => return Err(Failure::Invalid),
        }
        // Reconfirm the exact grant on delivery, including local preview
        // responses and opaque handles derived from previous observations.
        self.refresh().await?;
        Ok(self.data())
    }

    fn data(&self) -> Value {
        let rows: Vec<_> = self.rows.iter().map(|(key, endpoint)| json!({
            "key":key, "node": endpoint.target.node, "kind": endpoint.kind, "domain":endpoint.domain,
            "seconds": endpoint.remaining_secs, "capture": endpoint.allow_capture,
        })).collect();
        let invitation = self.invitation.as_ref().map(|(code, until)| {
            json!({
                "code":code, "seconds":until.saturating_duration_since(Instant::now()).as_secs(),
            })
        });
        json!({"endpoints":rows, "invitation":invitation, "inspection":self.selected.as_ref().map(Inspection::data)})
    }
}

impl Inspection {
    fn data(&self) -> Value {
        let events: Vec<_> = self.events.iter().map(|event| json!({
            "sequence":event.sequence.to_string(), "stage":event.stage, "elapsed":event.elapsed_ms.to_string(),
        })).collect();
        json!({
            "key":self.key, "cursor":self.cursor.to_string(), "gap":self.gap,
            "dropped":self.dropped.to_string(), "events":events,
            "subscribed":self.subscription.is_some(), "capturing":self.capture.is_some(),
            "proposal":self.proposal.as_ref().map(|p|json!({"review":p.review,"seconds":p.seconds})),
            "state":self.state, "status":self.status, "session":self.session, "receipt":self.receipt,
        })
    }

    async fn perform(
        &mut self,
        visit: &EndpointVisit,
        endpoint: &Endpoint,
        action: Action,
        home: &Path,
        binding: &Binding,
        access: &BrowserAccess,
    ) -> Result<()> {
        self.state = None;
        let op = match action {
            Action::Select {} | Action::Status {} => Op::Status,
            Action::Poll {} => {
                if let Some(id) = self.subscription {
                    self.request(
                        visit,
                        endpoint,
                        Op::Next {
                            id,
                            after: self.cursor,
                        },
                    )
                    .await?;
                }
                if let Some(id) = self.capture {
                    self.request(visit, endpoint, Op::CaptureStatus { id })
                        .await?;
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
            Action::Inspect { session } => Op::Inspect {
                session: SessionId::try_from_str(session).map_err(|_| Failure::Invalid)?,
            },
            _ => return Err(Failure::Invalid),
        };
        self.request(visit, endpoint, op).await
    }

    async fn request(&mut self, visit: &EndpointVisit, endpoint: &Endpoint, op: Op) -> Result<()> {
        let result = match visit.query(endpoint, op.clone()).await {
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
                self.session = Some(json!({
                    "id":session.as_str(),"state":format!("{state:?}"),
                    "age":last_event_age_ms.map(|v| v.to_string()),
                }))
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
                if matches!(op, Op::Inspect { .. }) {
                    self.session = None;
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
