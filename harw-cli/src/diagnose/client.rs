//! The CLI never accepts raw routing information from an operator. A handle
//! identifies a single entry in a newly authenticated, pinned directory.

pub(crate) mod review;

use std::{path::Path, sync::Arc, time::Duration};

use harw_protocol::endpoint::{
    CaptureState, DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticViewer,
    EndpointDescriptor as Endpoint, EndpointKind, INVITATION_SECS,
};
use harw_types::SessionId;
use harwness_sdk::{
    EndpointVisit, RemoteCallErrorKind as Call, RemoteConnectErrorKind as Connect, RolloverFailure,
    SdkError,
};
use serde_json::json;
use tokio::time::{Instant, sleep, sleep_until};

use super::{Action, DISABLED, confirm, console, invitation, random_id};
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

pub(super) struct Client {
    source: Arc<PinnedSource>,
    binding: String,
    visit: EndpointVisit,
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
        })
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
        discovery::verify(&self.source).await?;
        let response = self
            .visit
            .query(endpoint, operation)
            .await
            .map_err(message)?;
        discovery::verify(&self.source).await?;
        Ok(response)
    }

    async fn invite(&self, prior: &[(String, Endpoint)], printer: Printer) -> Result<(), String> {
        let code = invitation()?;
        discovery::verify(&self.source).await?;
        self.visit.invite(code).await.map_err(message)?;
        discovery::verify(&self.source).await?;
        println!("Auf Android die Diagnose öffnen, {code} eingeben und das Gerät prüfen.");
        println!("Der Code gilt höchstens zwei Minuten. Strg+C bricht ab.");
        let deadline = Instant::now() + Duration::from_secs(INVITATION_SECS);
        loop {
            let entries = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = sleep_until(deadline) => return Err("Die Einladung ist abgelaufen.".into()),
                entries = async {
                    sleep(Duration::from_secs(2)).await;
                    self.directory().await
                } => entries?,
            };
            if entries.iter().any(|(key, row)| {
                row.kind == EndpointKind::Android && !prior.iter().any(|(old, _)| old == key)
            }) {
                return list(&entries, printer);
            }
        }
    }

    async fn follow(
        &self,
        endpoint: &Endpoint,
        from: u64,
        duration_secs: u16,
        printer: Printer,
    ) -> Result<(), String> {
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
                show(&page, printer)?;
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
        endpoint: &Endpoint,
        duration_secs: u16,
        printer: Printer,
    ) -> Result<(), String> {
        let id = random_id()?;
        let start = Op::StartCapture { id, duration_secs };
        if !endpoint.allows(&start) {
            return Err(CHANGED.into());
        }
        confirm(&format!(
            "Endpunkt {key} · {} · {:?} · {:?}\nFortschrittsereignisse für höchstens {duration_secs} Sekunden erfassen?",
            endpoint.target.node.as_str().escape_default(),
            endpoint.kind,
            endpoint.domain,
        ))?;
        println!(
            "Erfassung {id}. Bei unklarer Antwort mit „capture-status --device {key} --capture {id}“ prüfen."
        );
        let mut reply = match self.query(endpoint, start).await {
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
            show(&reply, printer)?;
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
                    return show(&stopped, printer);
                }
                _ = sleep(Duration::from_secs(u64::from(remaining_secs.min(3)))) => {}
            }
            reply = self.query(endpoint, Op::CaptureStatus { id }).await?;
        }
    }
}

fn list(entries: &[(String, Endpoint)], printer: Printer) -> Result<(), String> {
    let mut text = Vec::new();
    let mut json = Vec::new();
    for (device, row) in entries {
        let capture = if row.allow_capture {
            "möglich"
        } else {
            "gesperrt"
        };
        text.push(format!(
            "{device}  {} · {:?} · {:?} · {} s · Erfassung {capture}",
            row.target.node.as_str().escape_default(),
            row.kind,
            row.domain,
            row.remaining_secs
        ));
        json.push(json!({
            "device":device, "node":row.target.node, "kind":row.kind, "domain":row.domain,
            "remaining_secs":row.remaining_secs, "allow_capture":row.allow_capture,
        }));
    }
    if text.is_empty() {
        text.push("Keine aktiven Diagnosefreigaben.".into());
    }
    printer.value(&text.join("\n"), serde_json::Value::Array(json))
}

fn show(reply: &Reply, printer: Printer) -> Result<(), String> {
    let age =
        |age: &Option<u64>| age.map_or_else(|| "unbekannt".into(), |ms| format!("vor {ms} ms"));
    let text = match reply {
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
        Reply::Unavailable => "Die Diagnose ist nicht mehr verfügbar.".into(),
        Reply::Busy => "Der Endpunkt ist ausgelastet.".into(),
        Reply::Conflict => "Die Kennung bezeichnet bereits eine andere Aktion.".into(),
    };
    printer.value(&text, serde_json::to_value(reply).map_err(|_| DISABLED)?)
}

pub(super) async fn run(
    home: &Path,
    alias: &str,
    action: Action,
    printer: Printer,
) -> Result<(), String> {
    let client = Client::connect(home, alias).await?;
    let entries = client.directory().await?;
    let key = match &action {
        Action::List => return list(&entries, printer),
        Action::Invite => return client.invite(&entries, printer).await,
        Action::Allow { .. } => return Err(DISABLED.into()),
        Action::Status(target)
        | Action::Logs { target, .. }
        | Action::Trace { target, .. }
        | Action::CaptureStatus { target, .. }
        | Action::Stop { target, .. }
        | Action::Session { target, .. }
        | Action::Tui { target, .. } => &target.device,
    };
    let (key, endpoint) = entries
        .iter()
        .find(|(device, _)| device == key)
        .ok_or(CHANGED)?;
    let op = match action {
        Action::Status(_) => Op::Status,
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
            return client.follow(endpoint, after, duration, printer).await;
        }
        Action::Trace { seconds, .. } => {
            return client.trace(key, endpoint, seconds, printer).await;
        }
        Action::CaptureStatus { capture, .. } => Op::CaptureStatus { id: capture },
        Action::Stop { capture, .. } => Op::StopCapture { id: capture },
        Action::Session { session, .. } => Op::Inspect {
            session: SessionId::try_from_str(session).map_err(|_| DISABLED)?,
        },
        Action::Tui { seconds, .. } => return console::run(&client, key, endpoint, seconds).await,
        Action::List | Action::Invite | Action::Allow { .. } => return Err(DISABLED.into()),
    };
    show(&client.query(endpoint, op).await?, printer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::endpoint::{DiagnosticDomain, EndpointRef};
    use harw_types::{DeviceId, NodeId};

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
