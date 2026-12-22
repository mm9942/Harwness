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
    EndpointDescriptor as Endpoint, EndpointDescriptorV2 as Detail, EndpointKind, EndpointPresence,
    INVITATION_SECS, Observed, SessionInspect,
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
    rows: Vec<Row>,
    truncated: bool,
    invitation: Option<(String, Instant)>,
    selected: Option<Inspection>,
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

fn detailed(inspect: &SessionInspect) -> Value {
    json!({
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
            Command::Endpoints {} => {}
            Command::InviteEndpoint {} if self.selected.is_none() && self.invitation.is_none() => {
                let code = invitation().map_err(|_| Failure::Offline)?;
                let until = Instant::now() + Duration::from_secs(INVITATION_SECS);
                self.visit.invite(code).await?;
                self.invitation = Some((code.to_string(), until));
            }
            Command::Endpoint { target, operation } => {
                let row = self
                    .rows
                    .iter()
                    .find(|row| row.key == target)
                    .ok_or(Failure::Changed)?;
                if row.reachable() {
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
        json!({"endpoints":rows, "truncated":self.truncated, "invitation":invitation, "inspection":self.selected.as_ref().map(Inspection::data)})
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
                    self.request(visit, row, Op::CaptureStatus { id })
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
            Action::Inspect { session } => {
                let session = SessionId::try_from_str(session).map_err(|_| Failure::Invalid)?;
                if row.detail.as_ref().is_some_and(|d| d.protocol >= 2) {
                    Op::InspectV2 { session }
                } else {
                    Op::Inspect { session }
                }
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
                self.session = Some(json!({
                    "id":session.as_str(),"state":format!("{state:?}"),
                    "age":last_event_age_ms.map(|v| v.to_string()), "detail":null,
                }))
            }
            Reply::InspectionV2 {
                last_event_age_ms,
                inspect,
            } => {
                let state = inspect.state.value();
                self.session = Some(json!({
                    "id":inspect.session.as_str(),
                    "state":state.map_or_else(|| "unknown".into(), |state| format!("{state:?}")),
                    "age":last_event_age_ms.map(|v| v.to_string()), "detail":detailed(&inspect),
                }))
            }
            // Rights arrive with the directory and are never requested here.
            Reply::Capabilities { .. } => return Err(Failure::Invalid),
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
    use harw_protocol::endpoint::{DiagnosticDomain, EndpointRef, PendingApproval, WorkCounts};
    use harw_types::NodeId;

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
}
