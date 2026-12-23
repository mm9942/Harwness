//! Small, read-only operator summary. Machine output keeps the original
//! typed snapshot. No raw sensor text, command arguments or operator data
//! are interpolated here.

use harw_protocol::dod::{
    DefenseAuditState, ExportSource, LiveContainment, MAX_CONTAINMENT_AGE_SECS, Snapshot,
    WardenState,
};
use std::time::Duration;

use harw_ops::dod::bounded;

fn bit(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "ja",
        Some(false) => "nein",
        None => "unbekannt",
    }
}

fn controls(sample: &LiveContainment) -> String {
    let rules = match sample.network_generation.zip(sample.network_observed_unix) {
        Some((generation, at)) => format!(
            "Netzregeln um {at} · Generation {generation} · eingehend {} · ausgehend {}",
            bit(sample.network_ingress),
            bit(sample.network_egress)
        ),
        None => "Netzregeln unbekannt".into(),
    };
    let timer = match sample
        .warden_hold_checked_unix
        .zip(sample.warden_thaw_at_unix)
    {
        Some((at, deadline)) => {
            format!("Timer geprüft {at} · geplante Freigabe {deadline} · Wirkung separat prüfen")
        }
        None => "Timer unbekannt".into(),
    };
    format!(
        "  Ziel {} · Stand {} · Freeze angefordert {} · Kernel eingefroren {} · Warden-Marker {}\n  {timer}\n  {rules}",
        bounded(&sample.target_digest),
        sample.observed_unix,
        bit(sample.freeze_requested),
        bit(sample.kernel_frozen),
        bit(sample.warden_marker_present)
    )
}

pub(super) fn summary(snapshot: &Snapshot) -> Vec<String> {
    let trusted = snapshot.source == ExportSource::System;
    let source = if trusted {
        "Systemexport"
    } else {
        "Quelle ungeprüft"
    };
    let health = match (trusted, snapshot.health_stale, snapshot.health_written_unix) {
        (true, Some(false), Some(at))
            if at > 0
                && at <= snapshot.as_of_unix
                && snapshot.as_of_unix.abs_diff(at)
                    <= harw_types::dod_health::MAX_HEALTH_AGE_SECS =>
        {
            "aktuell"
        }
        (true, Some(true), _) => "veraltet",
        _ => "unbekannt",
    };
    let activation = match snapshot.warden {
        WardenState::Enabled => "aktiviert",
        WardenState::Disabled => "deaktiviert",
        WardenState::Unknown => "unbekannt",
    };
    let journal = match snapshot.defense_audit_state(Duration::from_secs(MAX_CONTAINMENT_AGE_SECS))
    {
        DefenseAuditState::Missing => "nicht verfügbar",
        DefenseAuditState::Invalid => "ungeprüft",
        DefenseAuditState::Stale => "veraltet",
        DefenseAuditState::Verified => "geprüfte Historie",
    };
    let mut lines = vec![
        format!(
            "DoD · {source} · Stand {} UTC (Unix) · Sensorbericht {health}",
            snapshot.as_of_unix
        ),
        format!("Warden-Socket {activation} · Prüfjournal {journal} · Wirkung separat prüfen"),
    ];
    if let Some(expected) = &snapshot.expected_sensors {
        let missing: Vec<_> = expected
            .iter()
            .filter(|id| !snapshot.sensors.iter().any(|sensor| sensor.id == **id))
            .collect();
        lines.push(format!(
            "Sensoren · {} erwartet · {} fehlen · {} gemeldet",
            expected.len(),
            missing.len(),
            snapshot.sensors.len()
        ));
        if !missing.is_empty() {
            let ids = missing
                .iter()
                .take(6)
                .map(|id| bounded(id))
                .collect::<Vec<_>>();
            lines.push(format!("  Fehlend (max. 6) · {}", ids.join(", ")));
        }
    } else {
        lines.push("Erwartete Sensoren unbekannt.".to_owned());
    }
    let retained = snapshot
        .findings_retained_total
        .map_or_else(|| "unbekannt".into(), |n| n.to_string());
    lines.push(format!(
        "Befunde · {} sichtbar · {retained} im Export",
        snapshot.findings.len()
    ));
    let mut seen = 0;
    for finding in &snapshot.findings {
        let Some(sample) = finding
            .containment
            .as_ref()
            .filter(|_| trusted && snapshot.installed)
        else {
            continue;
        };
        seen += 1;
        if seen <= 3 {
            lines.push(format!("  Befund {}", bounded(&finding.id)));
            lines.push(controls(sample));
        }
    }
    if seen < snapshot.findings.len() {
        lines.push(format!(
            "Aktueller Zielzustand bei {} Befunden unbekannt.",
            snapshot.findings.len() - seen
        ));
    }
    if seen > 3 {
        lines.push(format!(
            "Weitere {} Zielbeobachtungen mit harw --json dod inbox.",
            seen - 3
        ));
    }
    if seen != 0 {
        lines.push(
            "Dateisystem, IPC, Geräte und geerbte Handles bleiben hier ungeprüft.".to_owned(),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_target_evidence_preserves_pending_freeze_partial_rules_and_absent_timer() {
        let summary = controls(&LiveContainment {
            target_digest: "ab".repeat(32),
            observed_unix: 31,
            freeze_requested: Some(true),
            kernel_frozen: Some(false),
            warden_marker_present: None,
            warden_hold_checked_unix: None,
            warden_thaw_at_unix: None,
            network_generation: Some(12),
            network_observed_unix: Some(22),
            network_ingress: Some(true),
            network_egress: None,
        });
        for required in [
            "Freeze angefordert ja",
            "Kernel eingefroren nein",
            "Warden-Marker unbekannt",
            "Timer unbekannt",
            "Netzregeln um 22",
            "Generation 12",
            "eingehend ja",
            "ausgehend unbekannt",
        ] {
            assert!(summary.contains(required), "missing {required}");
        }
    }
}
