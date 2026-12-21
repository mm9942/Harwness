//! Explicit projection. Never serialize the SDK snapshot, source commitment,
//! ticket, terminal text from a finding, operator identity or model output.
use harwness_sdk::{AssignedIncident, AssignmentAdvice};
use serde_json::{Value, json};

use super::{EXIT_FAILURE, EXIT_OK, Outcome};

#[derive(Default)]
pub(super) struct Report {
    lines: Vec<String>,
    hosts: Vec<Value>,
    missing: usize,
    rows: usize,
}

impl Report {
    pub(super) fn missing(&mut self, alias: &str) {
        self.missing += 1;
        self.lines
            .push(format!("{alias} · Kein verifizierbarer Stand."));
        self.hosts
            .push(json!({"host": alias, "state": "unavailable", "assignments": []}));
    }

    pub(super) fn empty(&mut self, alias: &str) {
        self.lines.push(format!(
            "{alias} · Keine freigegebenen Hinweise in dieser Abfrage."
        ));
        self.hosts
            .push(json!({"host": alias, "state": "empty", "assignments": []}));
    }

    pub(super) fn current<'a>(
        &mut self,
        alias: &str,
        as_of: i64,
        incidents: impl Iterator<Item = (&'a AssignedIncident, usize)>,
    ) -> Option<()> {
        let mut rows = Vec::new();
        self.lines
            .push(format!("{alias} · Stand {as_of} (Unix-Zeit)"));
        for (row, sources) in incidents {
            if !(1..=8).contains(&sources)
                || row.expires_unix <= as_of
                || rows.len() >= harw_protocol::dod::MAX_ASSIGNED_INCIDENTS
            {
                return None;
            }
            let name = inline(&row.assistant_name);
            let instance = inline(&row.assistant_instance);
            let rule = inline(&row.rule);
            let finding = inline(&row.finding_id);
            let digest = inline(&row.record_digest);
            let sentinel = inline(&row.sentinel);
            let guidance = match row.advice {
                AssignmentAdvice::MonitorOnly => "Beobachtung",
                AssignmentAdvice::ReviewCoverage => "Sensorabdeckung prüfen",
                AssignmentAdvice::InspectControls => "Schutzstatus prüfen",
                AssignmentAdvice::AwaitingOwner => "Entscheidung des Operators ausstehend",
            };
            self.lines
                .push(format!("  {name} ({instance}) · {rule} · {guidance}"));
            self.lines.push(format!(
                "  Befund {finding} · Sentinel {sentinel} · Folge {}",
                row.sequence
            ));
            self.lines.push(format!("  Prüfsumme {digest}"));
            self.lines.push(format!(
                "  Epoche {} · Zuweisung {} · Freigabe {} · gültig bis {}",
                row.coordinator_epoch,
                row.assignment_revision,
                row.grant_revision,
                row.expires_unix
            ));
            if sources > 1 {
                self.lines.push(format!(
                    "  Dieselbe Regel erscheint auf {sources} Hosts. Ein Zusammenhang ist ungeklärt."
                ));
            }
            rows.push(json!({
                "assistant": {"instance": instance, "name": name},
                "rule": rule, "advice": row.advice, "sources_for_rule": sources,
                "finding_id": finding, "record_digest": digest, "sentinel": sentinel,
                "sequence": row.sequence.to_string(),
                "coordinator_epoch": row.coordinator_epoch.to_string(),
                "assignment_revision": row.assignment_revision.to_string(),
                "grant_revision": row.grant_revision.to_string(),
                "expires_unix": row.expires_unix,
            }));
        }
        if rows.is_empty() {
            return None;
        }
        self.rows += rows.len();
        self.hosts.push(json!({
            "host": alias, "state": "current", "as_of_unix": as_of, "assignments": rows,
        }));
        Some(())
    }

    pub(super) fn finish(self) -> Outcome {
        let state = if self.missing == self.hosts.len() {
            "unavailable"
        } else if self.missing > 0 {
            "partial"
        } else if self.rows == 0 {
            "empty"
        } else {
            "current"
        };
        let status = if self.missing == 0 {
            EXIT_OK
        } else {
            EXIT_FAILURE
        };
        Outcome::new(
            status,
            format!(
                "DoD · {} freigegebene Hinweise · {} Hosts ohne verifizierbaren Stand\n{}\nNur zur Orientierung. Entscheidungen bleiben in der Operator-Inbox.",
                self.rows,
                self.missing,
                self.lines.join("\n")
            ),
            json!({"state": state, "advisory_only": true, "hosts": self.hosts}),
        )
    }
}

/// Keep printable text while showing control, bidirectional and invisible
/// formatting characters as escaped data in both output formats.
fn inline(value: &str) -> String {
    let mut text = String::new();
    for ch in value.chars() {
        if ch.is_control()
            || matches!(ch,
                '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{180e}' |
                '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' |
                '\u{3164}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}'
            )
        {
            text.extend(ch.escape_unicode());
        } else {
            text.push(ch);
        }
    }
    text
}
