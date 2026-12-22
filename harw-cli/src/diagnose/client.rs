//! The CLI never accepts raw routing information from an operator. A handle
//! identifies a single entry in a newly authenticated, pinned directory.

pub(crate) mod review;

use std::{path::Path, sync::Arc, time::Duration};

use harw_config::UiLanguage;
use harw_protocol::endpoint::{
    CapturePurpose, CaptureState, DiagnosticOperation as Op, DiagnosticResult as Reply,
    DiagnosticViewer, EndpointDescriptor as Endpoint, EndpointDescriptorV2 as Detail,
    EndpointFeature, EndpointKind, EndpointPresence, INVITATION_SECS,
};
use harw_tui::{
    endpoint::{inspect_lines, observed_time, presence_label},
    i18n::tr_for,
};
use harw_types::SessionId;
use harwness_sdk::{
    EndpointVisit, RemoteCallErrorKind as Call, RemoteConnectErrorKind as Connect, RolloverFailure,
    SdkError,
};
use serde_json::json;
use tokio::time::{Instant, sleep, sleep_until};

use super::{
    Action, CaptureOptions, DISABLED, budget_text, confirm, console, invitation, no_subscribe,
    purpose_text, random_id, rights_text, terms_text,
};
use crate::{
    attach_cmd::hosted::{PinnedSource, discovery},
    output::Printer,
};

const LOST: &str = "Der Endpunkt ist nicht erreichbar. Erneut auflisten und Freigabe prüfen.";
const CHANGED: &str = "Die Diagnosefreigabe fehlt oder hat sich geändert. Bitte erneut auflisten.";
const UNSUPPORTED: &str =
    "Der Host unterstützt diesen Diagnosezugang nicht oder die Antwort ist ungültig.";

fn message(error: SdkError) -> String {
    match error {
        SdkError::RemoteConnect(e) | SdkError::Rollover(RolloverFailure::Connect(e)) => {
            match e.kind() {
                Connect::UnsupportedRoute | Connect::Protocol => UNSUPPORTED,
                Connect::Unavailable | Connect::Timeout | Connect::Cancelled => LOST,
                _ => DISABLED,
            }
        }
        SdkError::RemoteCall(Call::Transport) | SdkError::Rollover(RolloverFailure::Probe) => LOST,
        SdkError::RemoteCall(Call::Busy) => {
            "Der Endpunkt ist ausgelastet. Bitte später erneut versuchen."
        }
        SdkError::RemoteCall(Call::Protocol) | SdkError::Rollover(RolloverFailure::Unsupported) => {
            UNSUPPORTED
        }
        SdkError::InvalidInput { .. } => {
            "Diese Aktion ist für die Freigabe oder Restdauer ungültig."
        }
        _ => CHANGED,
    }
    .into()
}

fn handle(binding: &str, viewer: &DiagnosticViewer, endpoint: &Endpoint) -> Result<String, String> {
    let identity = serde_json::to_vec(&(
        "harw.diagnostics.v1",
        binding,
        viewer,
        &endpoint.target,
        endpoint.kind,
        endpoint.domain,
        endpoint.allow_capture,
    ))
    .map_err(|_| DISABLED)?;
    Ok(blake3::hash(&identity).to_hex()[..32].to_owned())
}

/// Whether a handle once named this grant. The rights of a status row are
/// empty, so the previously offered capture right is not known any more.
fn refers(binding: &str, viewer: &DiagnosticViewer, endpoint: &Endpoint, key: &str) -> bool {
    [false, true].into_iter().any(|allow_capture| {
        let offered = Endpoint {
            allow_capture,
            ..endpoint.clone()
        };
        handle(binding, viewer, &offered).is_ok_and(|id| id == key)
    })
}

struct Row {
    /// Missing for a status only. Such a row accepts no action.
    handle: Option<String>,
    endpoint: Endpoint,
    /// Missing if the host does not report it.
    detail: Option<Detail>,
}

/// What a capture is for and what it may record at most.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    purpose: CapturePurpose,
    max_events: u16,
    max_bytes: u32,
}

impl Limits {
    pub(super) fn text(self, language: UiLanguage) -> String {
        format!(
            "{} {} · {}",
            tr_for(language, "personal.endpoint_purpose", "Purpose"),
            purpose_text(language, Some(self.purpose)),
            budget_text(language, self.max_events, self.max_bytes)
        )
    }
}

/// An older host or endpoint accepts a capture without limits only.
pub(super) fn start(id: u64, duration_secs: u16, limits: Option<Limits>) -> Op {
    match limits {
        Some(limits) => Op::StartCaptureV2 {
            id,
            purpose: limits.purpose,
            duration_secs,
            max_events: limits.max_events,
            max_bytes: limits.max_bytes,
        },
        None => Op::StartCapture { id, duration_secs },
    }
}

/// Everything about the session, or the short state from an older host.
pub(super) fn inspect(detail: Option<&Detail>, session: SessionId) -> Op {
    if detail.is_some_and(|detail| detail.protocol >= 2) {
        Op::InspectV2 { session }
    } else {
        Op::Inspect { session }
    }
}

pub(super) struct Client {
    source: Arc<PinnedSource>,
    binding: String,
    visit: EndpointVisit,
    pub(super) language: UiLanguage,
}

impl Client {
    async fn connect(home: &Path, alias: &str) -> Result<Self, String> {
        let (source, binding) = discovery::web_source(home, alias).await?;
        let client = discovery::client(&source).await.map_err(|_| LOST)?;
        let visit = client.open_endpoint_diagnostics().await.map_err(message)?;
        discovery::verify(&source).await?;
        Ok(Self {
            source,
            binding,
            visit,
            language: crate::onboarding::setup_language(home).unwrap_or_default(),
        })
    }

    /// The directory with verified details, and whether rows are missing.
    async fn rows(&self) -> Result<(Vec<Row>, bool), String> {
        discovery::verify(&self.source).await?;
        let listing = self.visit.listing().await.map_err(message)?;
        discovery::verify(&self.source).await?;
        let viewer = self.visit.viewer().ok_or(DISABLED)?;
        let rows = listing
            .rows
            .into_iter()
            .map(|(endpoint, detail)| {
                let handle = detail
                    .as_ref()
                    .is_none_or(|detail| detail.presence == EndpointPresence::Reachable)
                    .then(|| handle(&self.binding, viewer, &endpoint))
                    .transpose()?;
                Ok(Row {
                    handle,
                    endpoint,
                    detail,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok((rows, listing.truncated))
    }

    /// After a lost or missing grant, look once whether the host still knows
    /// its status. The failed operation itself is never repeated.
    async fn explain(&self, key: &str, error: String) -> String {
        if error != CHANGED && error != LOST {
            return error;
        }
        let Ok((rows, _)) = self.rows().await else {
            return error;
        };
        let Some(viewer) = self.visit.viewer() else {
            return error;
        };
        rows.iter()
            .filter(|row| row.handle.is_none())
            .find(|row| refers(&self.binding, viewer, &row.endpoint, key))
            .and_then(|row| row.detail.as_ref())
            .map_or(error, |detail| observed(self.language, detail))
    }

    /// The exact rights as the host states them. An older host reports none.
    async fn rights(&self, row: &Row) -> Result<Option<Reply>, String> {
        let Some(detail) = &row.detail else {
            return Ok(None);
        };
        discovery::verify(&self.source).await?;
        let rights = self.visit.capabilities(detail).await.map_err(message)?;
        discovery::verify(&self.source).await?;
        Ok(Some(rights))
    }

    /// The limits for a capture, never above those of the grant. `None` means
    /// that this host or endpoint cannot state any.
    async fn limits(&self, row: &Row, options: CaptureOptions) -> Result<Option<Limits>, String> {
        if row.detail.as_ref().is_none_or(|detail| detail.protocol < 2) {
            return if options.stated() {
                Err(UNSUPPORTED.into())
            } else {
                Ok(None)
            };
        }
        let terms = match self.rights(row).await? {
            Some(Reply::Capabilities { terms, .. }) if terms.rights.capture => terms,
            Some(Reply::Busy) => return Err(text(&Reply::Busy, self.language)),
            _ => return Err(CHANGED.into()),
        };
        Ok(Some(Limits {
            purpose: options.purpose.map_or(CapturePurpose::Other, Into::into),
            max_events: options
                .max_events
                .map_or(terms.max_events, |wanted| wanted.min(terms.max_events)),
            max_bytes: options
                .max_bytes
                .map_or(terms.max_bytes, |wanted| wanted.min(terms.max_bytes)),
        }))
    }

    async fn status(&self, key: &str, row: &Row, printer: Printer) -> Result<(), String> {
        let status = self.query(&row.endpoint, Op::Status).await?;
        // The status is complete and verified. Losing the additional read
        // must not discard it, so the reason goes to its own stream.
        let rights = match self.rights(row).await {
            Ok(rights) => rights,
            Err(error) => {
                let reason = self.explain(key, error).await;
                eprintln!(
                    "{}: {reason}",
                    tr_for(self.language, "personal.endpoint_rights", "Rights")
                );
                None
            }
        };
        let mut lines = text(&status, self.language);
        if let Some(rights) = &rights {
            lines.push('\n');
            lines.push_str(&text(rights, self.language));
        }
        let mut value = serde_json::to_value(&status).map_err(|_| DISABLED)?;
        value["capabilities"] = json!(rights);
        printer.value(&lines, value)
    }

    async fn directory(&self) -> Result<Vec<(String, Endpoint)>, String> {
        discovery::verify(&self.source).await?;
        let rows = self.visit.directory().await.map_err(message)?;
        discovery::verify(&self.source).await?;
        let viewer = self.visit.viewer().ok_or(DISABLED)?;
        rows.into_iter()
            .map(|endpoint| Ok((handle(&self.binding, viewer, &endpoint)?, endpoint)))
            .collect()
    }

    pub(super) async fn query(&self, endpoint: &Endpoint, operation: Op) -> Result<Reply, String> {
        self.ask(endpoint, None, operation).await
    }

    /// Like `query`. A capture with limits and a full inspection need the
    /// verified details.
    pub(super) async fn ask(
        &self,
        endpoint: &Endpoint,
        detail: Option<&Detail>,
        operation: Op,
    ) -> Result<Reply, String> {
        let detailed = matches!(
            operation,
            Op::StartCaptureV2 { .. } | Op::InspectV2 { .. }
        );
        discovery::verify(&self.source).await?;
        let response = match detail.filter(|_| detailed) {
            Some(detail) => self.visit.query_v2(detail, operation).await,
            None => self.visit.query(endpoint, operation).await,
        }
        .map_err(message)?;
        discovery::verify(&self.source).await?;
        Ok(response)
    }

    async fn invite(&self, prior: &[Row], printer: Printer) -> Result<(), String> {
        let code = invitation()?;
        discovery::verify(&self.source).await?;
        self.visit.invite(code).await.map_err(message)?;
        discovery::verify(&self.source).await?;
        println!("Auf Android die Diagnose öffnen, {code} eingeben und das Gerät prüfen.");
        println!("Der Code gilt höchstens zwei Minuten. Strg+C bricht ab.");
        let deadline = Instant::now() + Duration::from_secs(INVITATION_SECS);
        loop {
            let (rows, truncated) = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = sleep_until(deadline) => return Err("Die Einladung ist abgelaufen.".into()),
                rows = async {
                    sleep(Duration::from_secs(2)).await;
                    self.rows().await
                } => rows?,
            };
            if rows.iter().any(|row| {
                row.endpoint.kind == EndpointKind::Android
                    && row.handle.is_some()
                    && !prior
                        .iter()
                        .any(|old| old.endpoint.target == row.endpoint.target)
            }) {
                return list(&rows, truncated, self.language, printer);
            }
        }
    }

    async fn follow(
        &self,
        row: &Row,
        from: u64,
        duration_secs: u16,
        printer: Printer,
    ) -> Result<(), String> {
        if row
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.rights.subscribe)
        {
            return Err(no_subscribe(self.language).into());
        }
        let endpoint = &row.endpoint;
        let id = random_id()?;
        let deadline = Instant::now() + Duration::from_secs(u64::from(duration_secs));
        let result = async {
            let mut page = self
                .query(
                    endpoint,
                    Op::Subscribe {
                        id,
                        after: from,
                        duration_secs,
                    },
                )
                .await?;
            loop {
                show(&page, self.language, printer)?;
                let Reply::Events { cursor, .. } = page else {
                    return Ok(());
                };
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                    _ = sleep_until(deadline) => return Ok(()),
                    _ = sleep(Duration::from_secs(1)) => {},
                }
                page = self.query(endpoint, Op::Next { id, after: cursor }).await?;
            }
        }
        .await;
        // This unsubscribe acts on the subscription only. Closing the visit
        // retires outstanding leases even if the acknowledgement is lost.
        let _ = self.query(endpoint, Op::Unsubscribe { id }).await;
        result
    }

    async fn trace(
        &self,
        key: &str,
        row: &Row,
        duration_secs: u16,
        options: CaptureOptions,
        printer: Printer,
    ) -> Result<(), String> {
        let endpoint = &row.endpoint;
        let limits = self.limits(row, options).await?;
        let id = random_id()?;
        let operation = start(id, duration_secs, limits);
        let allowed = match &row.detail {
            Some(detail) => detail.allows(&operation),
            None => endpoint.allows(&operation),
        };
        if !allowed {
            return Err(CHANGED.into());
        }
        let scope = limits.map_or_else(String::new, |limits| {
            format!("\n{}", limits.text(self.language))
        });
        confirm(&format!(
            "Endpunkt {key} · {} · {:?} · {:?}{scope}\nFortschrittsereignisse für höchstens {duration_secs} Sekunden erfassen?",
            endpoint.target.node.as_str().escape_default(),
            endpoint.kind,
            endpoint.domain,
        ))?;
        println!(
            "Erfassung {id}. Bei unklarer Antwort mit „capture-status --device {key} --capture {id}“ prüfen."
        );
        let mut reply = match self.ask(endpoint, row.detail.as_ref(), operation).await {
            Ok(reply) => reply,
            Err(error) => {
                // A failed call is not a negative acknowledgement. Never
                // repeat a write, even if its status is also unavailable.
                self.query(endpoint, Op::CaptureStatus { id })
                    .await
                    .map_err(|_| error)?
            }
        };
        println!("Strg+C beendet diese Erfassung.");
        loop {
            show(&reply, self.language, printer)?;
            let Reply::Capture {
                remaining_secs,
                state: CaptureState::Active,
                ..
            } = reply
            else {
                return Ok(());
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    let stopped = self.query(endpoint, Op::StopCapture { id }).await?;
                    return show(&stopped, self.language, printer);
                }
                _ = sleep(Duration::from_secs(u64::from(remaining_secs.min(3)))) => {}
            }
            reply = self.query(endpoint, Op::CaptureStatus { id }).await?;
        }
    }
}

fn support_text(language: UiLanguage, protocol: u16, features: &[EndpointFeature]) -> String {
    let names: Vec<_> = features
        .iter()
        .map(|feature| format!("{feature:?}"))
        .collect();
    format!(
        "{} {protocol} ({})",
        tr_for(language, "personal.endpoint_protocol", "Protocol"),
        names.join(", ")
    )
}

/// An observation with its time. It says nothing about the present.
fn observed(language: UiLanguage, detail: &Detail) -> String {
    format!(
        "{} · {} {}",
        presence_label(language, detail.presence),
        tr_for(language, "personal.endpoint_verified", "Last verified"),
        observed_time(detail.observed_at)
    )
}

fn identity(language: UiLanguage, detail: &Detail) -> String {
    let device = detail.device.as_ref().map_or_else(
        || "—".into(),
        |device| device.as_str().escape_default().to_string(),
    );
    format!(
        "{} {device} · {} {} · {} {} · {} {} · {}",
        tr_for(language, "personal.endpoint_device", "Device"),
        tr_for(language, "personal.endpoint_tenant", "Tenant"),
        detail.tenant.as_str().escape_default(),
        tr_for(language, "personal.endpoint_issuer", "Issuer"),
        detail.issuer.as_str().escape_default(),
        tr_for(language, "personal.endpoint_owner", "Owner"),
        detail.owner.escape_default(),
        support_text(language, detail.protocol, &detail.features),
    )
}

fn list(
    rows: &[Row],
    truncated: bool,
    language: UiLanguage,
    printer: Printer,
) -> Result<(), String> {
    let mut text = Vec::new();
    let mut json = Vec::new();
    for row in rows {
        let (endpoint, detail) = (&row.endpoint, row.detail.as_ref());
        let capture = match (&row.handle, endpoint.allow_capture) {
            (None, _) => "",
            (Some(_), true) => " · Erfassung möglich",
            (Some(_), false) => " · Erfassung gesperrt",
        };
        text.push(format!(
            "{}  {} · {:?} · {:?} · {} s{capture}",
            row.handle.as_deref().unwrap_or("—"),
            endpoint.target.node.as_str().escape_default(),
            endpoint.kind,
            endpoint.domain,
            endpoint.remaining_secs
        ));
        if let Some(detail) = detail {
            text.push(format!("    {}", observed(language, detail)));
            text.push(format!("    {}", identity(language, detail)));
            if row.handle.is_some() {
                text.push(format!("    {}", rights_text(language, detail.rights)));
            }
        }
        // A missing value means that the host does not report it.
        json.push(json!({
            "device":row.handle, "node":endpoint.target.node, "kind":endpoint.kind,
            "domain":endpoint.domain, "remaining_secs":endpoint.remaining_secs,
            "allow_capture":endpoint.allow_capture,
            "presence":detail.map(|d| d.presence), "observed_at":detail.map(|d| d.observed_at),
            "tenant":detail.map(|d| &d.tenant), "issuer":detail.map(|d| &d.issuer),
            "owner":detail.map(|d| &d.owner), "device_id":detail.and_then(|d| d.device.as_ref()),
            "protocol":detail.map(|d| d.protocol), "features":detail.map(|d| &d.features),
            "rights":detail.map(|d| d.rights),
        }));
    }
    if text.is_empty() {
        text.push("Keine aktiven Diagnosefreigaben.".into());
    }
    if truncated {
        // The JSON form is a plain list, so the notice has its own stream.
        eprintln!(
            "{}",
            tr_for(
                language,
                "personal.endpoint_truncated",
                "There are more entries than can be shown.",
            )
        );
    }
    printer.value(&text.join("\n"), serde_json::Value::Array(json))
}

pub(super) fn text(reply: &Reply, language: UiLanguage) -> String {
    let age =
        |age: &Option<u64>| age.map_or_else(|| "unbekannt".into(), |ms| format!("vor {ms} ms"));
    match reply {
        Reply::Status {
            last_event_age_ms,
            active_captures,
            subscriptions,
        } => format!(
            "Letztes Ereignis {} · {active_captures} Erfassungen · {subscriptions} Abonnements",
            age(last_event_age_ms)
        ),
        Reply::Events {
            cursor,
            dropped,
            gap,
            events,
            remaining_secs,
        } => {
            let mut lines: Vec<_> = events
                .iter()
                .map(|event| {
                    format!(
                        "#{}  +{} ms  {:?}",
                        event.sequence, event.elapsed_ms, event.stage
                    )
                })
                .collect();
            let gap = if *gap { "Lücke · " } else { "" };
            let remaining =
                remaining_secs.map_or_else(String::new, |s| format!(" · Abo noch {s} s"));
            lines.push(format!(
                "{gap}Cursor {cursor} · {dropped} verworfen{remaining}"
            ));
            lines.join("\n")
        }
        Reply::Unsubscribed { id } => format!("Abonnement {id} beendet."),
        Reply::Capture {
            id,
            remaining_secs,
            state,
        } => format!("Erfassung {id} · {state:?} · {remaining_secs} s"),
        Reply::Inspection {
            session,
            state,
            last_event_age_ms,
        } => format!(
            "Sitzung {} · {state:?} · Letztes Ereignis {}",
            session.as_str().escape_default(),
            age(last_event_age_ms)
        ),
        Reply::InspectionV2 {
            last_event_age_ms,
            inspect,
        } => inspect_lines(language, inspect, *last_event_age_ms).join("\n"),
        Reply::Capabilities {
            protocol,
            features,
            terms,
            remaining_secs,
        } => format!(
            "{} · {} · {remaining_secs} s",
            terms_text(language, terms),
            support_text(language, *protocol, features)
        ),
        Reply::Unavailable => "Die Diagnose ist nicht mehr verfügbar.".into(),
        Reply::Busy => "Der Endpunkt ist ausgelastet.".into(),
        Reply::Conflict => "Die Kennung bezeichnet bereits eine andere Aktion.".into(),
    }
}

/// A full inspection keeps the keys of the short one for existing scripts.
fn value(reply: &Reply) -> Result<serde_json::Value, String> {
    match reply {
        Reply::InspectionV2 {
            last_event_age_ms,
            inspect,
        } => Ok(json!({
            "result":"inspection", "session":inspect.session, "state":inspect.state.value(),
            "last_event_age_ms":last_event_age_ms, "inspect":inspect,
        })),
        _ => serde_json::to_value(reply).map_err(|_| DISABLED.into()),
    }
}

fn show(reply: &Reply, language: UiLanguage, printer: Printer) -> Result<(), String> {
    printer.value(&text(reply, language), value(reply)?)
}

pub(super) async fn run(
    home: &Path,
    alias: &str,
    action: Action,
    printer: Printer,
) -> Result<(), String> {
    let client = Client::connect(home, alias).await?;
    let (rows, truncated) = client.rows().await?;
    let key = match &action {
        Action::List => return list(&rows, truncated, client.language, printer),
        Action::Invite => return client.invite(&rows, printer).await,
        Action::Allow { .. } => return Err(DISABLED.into()),
        Action::Status(target)
        | Action::Logs { target, .. }
        | Action::Trace { target, .. }
        | Action::CaptureStatus { target, .. }
        | Action::Stop { target, .. }
        | Action::Session { target, .. }
        | Action::Tui { target, .. } => target.device.clone(),
    };
    let result = match rows.iter().find(|row| row.handle.as_ref() == Some(&key)) {
        Some(row) => operate(&client, action, &key, row, printer).await,
        None => Err(CHANGED.into()),
    };
    match result {
        Err(error) => Err(client.explain(&key, error).await),
        done => done,
    }
}

async fn operate(
    client: &Client,
    action: Action,
    key: &str,
    row: &Row,
    printer: Printer,
) -> Result<(), String> {
    let endpoint = &row.endpoint;
    let op = match action {
        Action::Status(_) => return client.status(key, row, printer).await,
        Action::Logs {
            after,
            follow: false,
            ..
        } => Op::Snapshot { after },
        Action::Logs {
            after,
            follow: true,
            seconds,
            ..
        } => {
            let duration =
                seconds.unwrap_or_else(|| endpoint.remaining_secs.saturating_sub(1).clamp(1, 60));
            return client.follow(row, after, duration, printer).await;
        }
        Action::Trace {
            seconds, options, ..
        } => {
            return client.trace(key, row, seconds, options, printer).await;
        }
        Action::CaptureStatus { capture, .. } => Op::CaptureStatus { id: capture },
        Action::Stop { capture, .. } => Op::StopCapture { id: capture },
        Action::Session { session, .. } => inspect(
            row.detail.as_ref(),
            SessionId::try_from_str(session).map_err(|_| DISABLED)?,
        ),
        Action::Tui {
            seconds,
            options,
            session,
            ..
        } => {
            let session = session
                .map(SessionId::try_from_str)
                .transpose()
                .map_err(|_| DISABLED)?;
            if session.is_some() && endpoint.kind != EndpointKind::Server {
                return Err(CHANGED.into());
            }
            // Without the capture right the view still reads and follows.
            let limits = if endpoint.allow_capture || options.stated() {
                client.limits(row, options).await?
            } else {
                None
            };
            let detail = row.detail.as_ref();
            return console::run(client, key, endpoint, detail, seconds, limits, session).await;
        }
        Action::List | Action::Invite | Action::Allow { .. } => return Err(DISABLED.into()),
    };
    let reply = client.ask(endpoint, row.detail.as_ref(), op).await?;
    show(&reply, client.language, printer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::{
        HostedState,
        endpoint::{
            DiagnosticDomain, DiagnosticRights, EndpointRef, Observed, SessionInspect, SessionOwner,
        },
    };
    use harw_types::{DeviceId, NodeId};

    #[test]
    fn only_a_detailed_host_gets_the_full_inspection() -> Result<(), String> {
        let node = NodeId::try_from_str("server").map_err(|_| DISABLED)?;
        let session = SessionId::try_from_str("session").map_err(|_| DISABLED)?;
        let mut detail = Detail {
            target: EndpointRef {
                node: node.clone(),
                runtime_epoch: 2,
                grant_revision: 1,
                route_epoch: 3,
            },
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            issuer: node,
            owner: "owner".into(),
            device: None,
            protocol: 2,
            features: vec![EndpointFeature::Inspect],
            presence: EndpointPresence::Reachable,
            observed_at: 1,
            remaining_secs: 60,
            rights: DiagnosticRights {
                read: true,
                ..DiagnosticRights::default()
            },
        };
        let full = inspect(Some(&detail), session.clone());
        assert!(matches!(full, Op::InspectV2 { .. }) && detail.allows(&full));
        detail.protocol = 1;
        for older in [
            inspect(Some(&detail), session.clone()),
            inspect(None, session),
        ] {
            assert!(matches!(older, Op::Inspect { .. }));
        }
        Ok(())
    }

    #[test]
    fn a_full_inspection_keeps_the_script_keys() -> Result<(), String> {
        let mut inspect = SessionInspect {
            session: SessionId::try_from_str("session").map_err(|_| DISABLED)?,
            owner: SessionOwner::Server,
            observed_at: 1,
            attached: Observed::Unknown,
            state: Observed::Known {
                value: HostedState::Idle,
                age_ms: 0,
            },
            stage: Observed::Unknown,
            approval: Observed::Unknown,
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        };
        let shown = |inspect: &SessionInspect| {
            value(&Reply::InspectionV2 {
                last_event_age_ms: Some(7),
                inspect: Box::new(inspect.clone()),
            })
        };
        let full = shown(&inspect)?;
        assert_eq!(full["result"], json!("inspection"));
        assert_eq!(full["session"], json!("session"));
        assert_eq!(full["state"], json!({"state":"idle"}));
        assert_eq!(full["last_event_age_ms"], json!(7));
        assert_eq!(full["inspect"]["workers"], json!({"certainty":"unknown"}));
        inspect.state = Observed::Unknown;
        assert_eq!(shown(&inspect)?["state"], json!(null));
        Ok(())
    }

    #[test]
    fn limits_select_the_start_operation_and_are_named() {
        assert_eq!(
            start(4, 20, None),
            Op::StartCapture {
                id: 4,
                duration_secs: 20
            }
        );
        let limits = Limits {
            purpose: CapturePurpose::Slow,
            max_events: 12,
            max_bytes: 3456,
        };
        let operation = start(4, 20, Some(limits));
        assert!(operation.valid());
        assert_eq!(
            operation,
            Op::StartCaptureV2 {
                id: 4,
                purpose: CapturePurpose::Slow,
                duration_secs: 20,
                max_events: 12,
                max_bytes: 3456,
            }
        );
        let text = limits.text(UiLanguage::default());
        assert!(text.contains("12") && text.contains("3456"));
    }

    #[test]
    fn a_status_row_is_found_by_the_handle_of_either_capture_right() -> Result<(), String> {
        let viewer = DiagnosticViewer {
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            device: DeviceId::try_from_str("device").map_err(|_| DISABLED)?,
            node: NodeId::try_from_str("client").map_err(|_| DISABLED)?,
            key_fingerprint: [1; 32],
            membership_revision: 3,
        };
        let status = Endpoint {
            target: EndpointRef {
                node: NodeId::try_from_str("phone").map_err(|_| DISABLED)?,
                runtime_epoch: 2,
                grant_revision: 1,
                route_epoch: 3,
            },
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            allow_capture: false,
            remaining_secs: 20,
        };
        for allow_capture in [false, true] {
            let reachable = Endpoint {
                allow_capture,
                remaining_secs: 60,
                ..status.clone()
            };
            let key = handle("source", &viewer, &reachable)?;
            assert!(refers("source", &viewer, &status, &key));
            assert!(!refers("other", &viewer, &status, &key));
            let mut replaced = status.clone();
            replaced.target.grant_revision += 1;
            assert!(!refers("source", &viewer, &replaced, &key));
        }
        Ok(())
    }

    #[test]
    fn selector_tracks_exact_scope_and_viewer_across_countdown() -> Result<(), String> {
        let mut viewer = DiagnosticViewer {
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            device: DeviceId::try_from_str("device").map_err(|_| DISABLED)?,
            node: NodeId::try_from_str("client").map_err(|_| DISABLED)?,
            key_fingerprint: [1; 32],
            membership_revision: 3,
        };
        let mut row = Endpoint {
            target: EndpointRef {
                node: NodeId::try_from_str("server").map_err(|_| DISABLED)?,
                runtime_epoch: 2,
                grant_revision: 1,
                route_epoch: 3,
            },
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            allow_capture: false,
            remaining_secs: 60,
        };
        let initial = handle("source", &viewer, &row)?;
        row.remaining_secs -= 1;
        assert_eq!(handle("source", &viewer, &row)?, initial);
        assert_ne!(handle("alias", &viewer, &row)?, initial);
        row.allow_capture = true;
        assert_ne!(handle("source", &viewer, &row)?, initial);
        row.allow_capture = false;
        row.target.route_epoch += 1;
        assert_ne!(handle("source", &viewer, &row)?, initial);
        row.target.route_epoch -= 1;
        viewer.membership_revision += 1;
        assert_ne!(handle("source", &viewer, &row)?, initial);
        Ok(())
    }
}
