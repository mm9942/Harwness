//! A separate operator status read. The assistant never learns which node,
//! diagnostic counters or invitations the human operator can access.

use super::*;
use harw_protocol::endpoint::EndpointPresence;
use harw_tui::{
    endpoint::{observed_time, presence_label},
    hosted::HostedConnector as _,
};
use harwness_sdk::{
    DiagnosticOperation, DiagnosticResult, DiagnosticViewer, EndpointDescriptor as Endpoint,
};
use std::{sync::Arc, time::Duration};

fn identifier(context: &str, viewer: &DiagnosticViewer, item: &Endpoint) -> Result<String, String> {
    digest(&(
        "harw.cli.personal.endpoint-status.v1",
        context,
        viewer,
        &item.target,
        item.kind,
        item.domain,
        item.allow_capture,
    ))
}

fn deadline(start: Instant, item: &Endpoint) -> Result<Instant, String> {
    let seconds = item.remaining_secs.saturating_sub(1).min(60);
    start
        .checked_add(Duration::from_secs(u64::from(seconds)))
        .filter(|value| Instant::now() < *value)
        .ok_or_else(|| CHANGED.into())
}

impl Chat {
    pub(in super::super) async fn endpoints(&self, review: Option<&str>) -> Result<Report, String> {
        self.verify().await?;
        let row = self.require(Capability::Discover)?;
        let context = digest(&(
            self.store.binding(),
            selection_review(row)?,
            self.permissions.as_ref().map(|p| p.grant_revision),
        ))?;
        let visit = self
            .client
            .open_endpoint_diagnostics()
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let start = Instant::now();
        let listing = visit.listing().await.map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let viewer = visit.viewer().filter(|v| v.valid()).ok_or(CHANGED)?;
        let mut report = self.report(self.label("personal.nodes", "Endpoint status"), json!({}))?;
        let mut until = start + Duration::from_secs(60);
        let mut selected = None;
        let mut rows = Vec::new();
        for (endpoint, detail) in &listing.rows {
            let Ok(expiry) = deadline(start, endpoint) else {
                continue;
            };
            let mut label = format!(
                "{} · {} · {}",
                slug(&endpoint.kind)?,
                endpoint.target.node.as_str(),
                slug(&endpoint.domain)?
            );
            if let Some(detail) = detail {
                if let Some(device) = &detail.device {
                    label.push_str(" · ");
                    label.push_str(device.as_str());
                }
                // A status only. It is neither reviewed nor offered.
                let reachable = detail.presence == EndpointPresence::Reachable;
                if !reachable {
                    label.push_str(" · ");
                    label.push_str(presence_label(self.language, detail.presence));
                }
                label.push_str(&format!(
                    " · {} {}",
                    self.label("personal.endpoint_verified", "Last verified"),
                    observed_time(detail.observed_at)
                ));
                if !reachable {
                    if review.is_none() {
                        until = until.min(expiry);
                        rows.push(json!({
                            "node":endpoint.target.node, "kind":endpoint.kind,
                            "domain":endpoint.domain, "review":null, "device":detail.device,
                            "presence":detail.presence, "observed_at":detail.observed_at,
                        }));
                        report.view.rows.push(label);
                    }
                    continue;
                }
            }
            if !endpoint.allows(&DiagnosticOperation::Status) {
                continue;
            }
            let key = identifier(&context, viewer, endpoint)?;
            if let Some(expected) = review {
                if expected == key {
                    if selected.replace((endpoint, label)).is_some() {
                        return Err(CHANGED.into());
                    }
                    until = until.min(expiry);
                }
            } else {
                until = until.min(expiry);
                rows.push(json!({
                    "node":endpoint.target.node, "kind":endpoint.kind,
                    "domain":endpoint.domain, "review":key,
                    "device":detail.as_ref().and_then(|d| d.device.as_ref()),
                    "presence":detail.as_ref().map(|d| d.presence),
                    "observed_at":detail.as_ref().map(|d| d.observed_at),
                }));
                report.cli_notes.push(format!("{label} · --review {key}"));
                offer(
                    &mut report,
                    label,
                    Command::Endpoints { review: Some(key) },
                    None,
                );
            }
        }
        if let Some(expected) = review {
            let (endpoint, label) = selected.ok_or(CHANGED)?;
            if Instant::now() >= until {
                return Err(CHANGED.into());
            }
            let status = visit
                .query(endpoint, DiagnosticOperation::Status)
                .await
                .map_err(|_| UNAVAILABLE)?;
            self.verify().await?;
            let next = Instant::now();
            let fresh = visit.directory().await.map_err(|_| UNAVAILABLE)?;
            self.verify().await?;
            let mut matching = fresh
                .iter()
                .filter(|item| identifier(&context, viewer, item).is_ok_and(|key| key == expected));
            let exact = matching.next().ok_or(CHANGED)?;
            if matching.next().is_some() {
                return Err(CHANGED.into());
            }
            until = until.min(deadline(next, exact)?);
            let DiagnosticResult::Status {
                last_event_age_ms,
                active_captures,
                subscriptions,
            } = status
            else {
                return Err(UNAVAILABLE.into());
            };
            report.view.rows.extend([
                label,
                format!(
                    "{} · {}",
                    self.label("personal.endpoint_age", "Last event age"),
                    last_event_age_ms.map_or_else(|| "—".into(), |age| format!("{age} ms"))
                ),
                format!(
                    "{} · {active_captures}",
                    self.label("personal.endpoint_captures", "Active captures")
                ),
                format!(
                    "{} · {subscriptions}",
                    self.label("personal.endpoint_subs", "Subscriptions")
                ),
            ]);
            report.json["data"] = json!({"node":endpoint.target.node,"kind":endpoint.kind,"domain":endpoint.domain,"status":status});
            offer(
                &mut report,
                self.label("personal.nodes", "Endpoint status"),
                Command::Endpoints { review: None },
                None,
            );
        } else {
            if rows.is_empty() {
                report.view.rows.push(
                    self.label("personal.review_empty", "No eligible entries")
                        .into(),
                );
            }
            if listing.truncated {
                report.view.rows.push(
                    self.label(
                        "personal.endpoint_truncated",
                        "There are more entries than can be shown.",
                    )
                    .into(),
                );
            }
            report.json["data"] = json!({"endpoints":rows,"truncated":listing.truncated});
        }
        let source = Arc::clone(&self.source);
        report.view.valid_until = Some(report.view.valid_until.map_or(until, |end| end.min(until)));
        report.view.current_visit = Some(Box::new(move || {
            let _retained = &visit;
            source.verify().is_ok()
        }));
        if report.view.expired() {
            return Err(CHANGED.into());
        }
        Ok(report)
    }
}
