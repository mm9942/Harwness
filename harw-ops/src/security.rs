//! `security.*` — die lesenden Seiten der Sicherheitszentrale im Web-Client.
//!
//! # Verantwortungsbereich
//! Fünf Operationen liefern je eine begrenzte Seite für `/security`:
//! `security.findings.list` (neueste DoD-Befunde), `security.samples.list`
//! (Zählerstände der Sensoren), `security.events.list` (Zustandswechsel der
//! Sensoren), `security.verdicts.list` (Modell-Urteile) und
//! `security.freeze.list` (Verlauf von Einfrieren und Freigabe). Rohe
//! Hostmesswerte und rohe Ereignisse exportiert der Sentinel nicht; die
//! Seiten zeigen deshalb nur, was der Zustandsbericht wirklich belegt.
//!
//! # Nur lesend, kein neues Recht
//! Jede Operation trägt genau eine Fläche (`GET`, ohne Freigabe) und die Stufe
//! `operator`, also die Leseautorität des menschlichen `/dod`-Befehls. Es gibt
//! keine Modell-, Befehls- oder Agentenfläche. Diese Datei schreibt nichts,
//! erreicht weder Warden noch Eskalation (Invariante S1) und bietet weder
//! Einfrieren noch Freigabe an. Mandantengebundene Aufrufer werden abgelehnt:
//! die Aufzeichnungen gelten für den ganzen Host und tragen keinen Mandanten.
//!
//! # Datenwege
//! Befunde, Sensoren und Status kommen aus demselben gepufferten
//! [`DodSnapshot`] wie `/dod` ([`crate::dod::dod_service`]). Urteile und
//! Schutzverlauf liest der injizierte Dienst
//! [`harw_web::security::SecurityHistory`]; fehlt er im Kontext, melden die
//! beiden Seiten `unavailable`.
//!
//! # Antwortform
//! Alle fünf Seiten haben dieselben Schlüssel (camelCase): `state`
//! (`readable`, `missing`, `unreadable`, `unavailable`), `observedAt`,
//! `recordedAt`, `stale`, `verified`, `truncated`, `total`, `items` und
//! `status`. `null` heißt „unbekannt“ und wird nie durch `0` oder `false`
//! ersetzt; eine fehlende oder unlesbare Quelle ist nie eine leere Liste mit
//! `state = "readable"`. `OpOutput::text` trägt dieselbe Seite als JSON, weil
//! der Web-Client nur den Text erhält.
//!
//! # Was nie ausgegeben wird
//! Hostname, cgroup, Belegkarte, Exportpfade, Unit-Gründe, Hinweise, Profil,
//! Konfigurations-Digest, UIDs und Fehlertexte der Leser. Freitext aus
//! Befunden und Urteilen läuft zusätzlich durch `public_text`: Geheimnisse
//! werden geschwärzt, absolute Pfade ersetzt, Steuerzeichen escapt und die
//! Länge begrenzt.
//!
//! # Fehlertypen
//! [`OpError::NotAvailable`] für mandantengebundene Aufrufer und ohne
//! gebundenes harw-Home, [`OpError::Execution`] für einen abgebrochenen
//! Lesevorgang. Ein nicht lesbarer Export ist kein Fehler, sondern ein
//! `state`.

use std::cmp::Reverse;
use std::sync::Arc;

use harw_dod_client::{ExportState, FindingKind, FindingLine, HealthReport, SensorHealthState};
use harw_macros::operation;
use harw_operations::{OpContext, OpError, OpOutput};
use harw_session_store::dod_verdict::VerdictRecord;
use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseOutcome};
use harw_web::security::{HistoryRead, SecurityHistory};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::dod::{
    DodSnapshot, FindingsQuery, HEALTH_MAX_AGE, bounded, fetch, model_output, rfc3339,
    select_findings, sensor_inventory, sensor_state_label, warden_label,
};

/// Höchstzahl der Einträge einer Seite mit Befunden, Ereignissen, Urteilen
/// oder Schutzverlauf.
pub const SECURITY_PAGE_LIMIT: usize = 50;

/// Höchstzahl der Zählerstände in `security.samples.list` (bis zu zwei je
/// Sensor).
pub const SAMPLE_PAGE_LIMIT: usize = 200;

/// Ersatz für einen absoluten Pfad in Freitext.
const PATH_PLACEHOLDER: &str = "[Pfad]";

// ── Seitenform ──────────────────────────────────────────────────────────────

/// Lesezustand einer Quelle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageState {
    /// Gelesen; eine leere Liste ist dann wirklich leer.
    Readable,
    /// Es gibt keine Aufzeichnung.
    Missing,
    /// Vorhanden, aber nicht lesbar oder ungültig.
    Unreadable,
    /// Diese Quelle steht hier nicht bereit.
    Unavailable,
}

impl PageState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Readable => "readable",
            Self::Missing => "missing",
            Self::Unreadable => "unreadable",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Der quellenabhängige Teil einer Seite.
struct PageBody {
    state: PageState,
    recorded_at: Option<String>,
    stale: Option<bool>,
    verified: bool,
    truncated: bool,
    total: Option<u64>,
    items: Vec<Value>,
}

impl PageBody {
    /// Seite ohne Daten: alles Unbekannte bleibt `null`.
    const fn without_data(state: PageState, verified: bool) -> Self {
        Self {
            state,
            recorded_at: None,
            stale: None,
            verified,
            truncated: false,
            total: None,
            items: Vec::new(),
        }
    }

    /// Die vollständige Seite samt Status aus `snapshot`.
    fn into_page(self, snapshot: &DodSnapshot) -> Value {
        json!({
            "state": self.state.as_str(),
            "observedAt": rfc3339(snapshot.as_of),
            "recordedAt": self.recorded_at,
            "stale": self.stale,
            "verified": self.verified,
            "truncated": self.truncated,
            "total": self.total,
            "items": self.items,
            "status": status_page(snapshot),
        })
    }
}

fn count(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// Der Zustandsbericht, oder warum es keinen gibt.
fn health(snapshot: &DodSnapshot) -> Result<&HealthReport, PageState> {
    let status = &snapshot.status;
    match (&status.health_export, &status.health) {
        (ExportState::Missing, _) => Err(PageState::Missing),
        (ExportState::Readable, Some(report))
            if status.unsupported_health_schema_version.is_none() =>
        {
            Ok(report)
        }
        (ExportState::Readable | ExportState::Unreadable { .. }, _) => Err(PageState::Unreadable),
    }
}

/// Lesezustand des Befundexports; ohne gelesenes Endstück nie `Readable`.
fn findings_state(snapshot: &DodSnapshot) -> PageState {
    match &snapshot.status.findings_export {
        ExportState::Missing => PageState::Missing,
        ExportState::Readable if snapshot.findings.is_some() => PageState::Readable,
        ExportState::Readable | ExportState::Unreadable { .. } => PageState::Unreadable,
    }
}

/// Der gemeinsame Status-Abschnitt. Eigene Projektion statt
/// `crate::dod::status_view`, die Pfade, Profil und Gründe enthält.
fn status_page(snapshot: &DodSnapshot) -> Value {
    let status = &snapshot.status;
    let health = match health(snapshot) {
        Ok(report) => json!({
            "state": PageState::Readable.as_str(),
            "writtenAt": rfc3339(report.written_at),
            "stale": report.is_stale(snapshot.as_of, HEALTH_MAX_AGE),
            "reported": report.sensors.len(),
            "degraded": report.degraded_sensors(),
            "missing": sensor_inventory(snapshot).map(|(_, missing)| missing.len()),
            "truncated": report.sensors_truncated,
        }),
        Err(state) => json!({
            "state": state.as_str(),
            "writtenAt": null,
            "stale": null,
            "reported": null,
            "degraded": null,
            "missing": null,
            "truncated": false,
        }),
    };
    let readable = findings_state(snapshot) == PageState::Readable;
    json!({
        "installed": status.suite_installed(),
        "warden": warden_label(status.warden),
        "health": health,
        "findings": {
            "windowSecs": status.findings.window_secs,
            "total": readable.then(|| status.findings.total()),
            "lowerBound": !status.findings.complete,
        },
    })
}

// ── Öffentlicher Freitext ───────────────────────────────────────────────────

/// Freitext aus Befunden und Urteilen für die Seite: Geheimnisse geschwärzt,
/// absolute Pfade ersetzt, escapt und begrenzt.
fn public_text(text: &str) -> String {
    bounded(&without_paths(&harw_memory::redact(text)))
}

/// Ersetzt je Wort den Rest ab einem absoluten Pfad durch
/// [`PATH_PLACEHOLDER`].
fn without_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        match path_start(word) {
            Some(start) => {
                out.push_str(&word[..start]);
                out.push_str(PATH_PLACEHOLDER);
            }
            None => out.push_str(word),
        }
        out.push_str(&piece[word.len()..]);
    }
    out
}

/// Beginn eines absoluten Pfads oder einer `file://`-URL in einem Wort ohne
/// Leerraum.
///
/// Ein `/` zählt nur mit einem Zeichen dahinter und wenn davor nichts steht,
/// was zu einem Netz, Anteil oder relativen Namen gehört (`10.0.0.0/8`,
/// `tcp/443`, `n/a`). Nach `:` beginnt ein Pfad, außer bei `https://…` und
/// einer IPv6-Präfixlänge (`fe80::/10`).
fn path_start(word: &str) -> Option<usize> {
    let file_url = word.to_ascii_lowercase().find("file://");
    let mut before = None;
    let mut absolute = None;
    for (at, ch) in word.char_indices() {
        if ch == '/'
            && let Some(next) = word[at + 1..].chars().next()
        {
            let starts = match before {
                None => true,
                Some(':') => next != '/' && !next.is_ascii_digit(),
                Some(prev) => !(char::is_alphanumeric(prev) || matches!(prev, '.' | '/' | '-')),
            };
            if starts {
                absolute = Some(at);
                break;
            }
        }
        before = Some(ch);
    }
    match (file_url, absolute) {
        (Some(url), Some(path)) => Some(url.min(path)),
        (url, path) => url.or(path),
    }
}

// ── Befunde ─────────────────────────────────────────────────────────────────

/// Schreibweise der Befundart auf der Seite; bewusst nicht
/// `FindingKind::as_str` (Exportform mit Unterstrich).
const fn finding_kind(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::RuleTriggered => "rule-triggered",
        FindingKind::Anomaly => "anomaly",
    }
}

/// Ein Befund. Immer `rule-checked`: eine gespeicherte Modell-Einstufung ist
/// kein Triage-Ergebnis.
fn finding_item(line: &FindingLine) -> Value {
    json!({
        "state": "rule-checked",
        "findingId": bounded(line.finding_id.as_str()),
        "ruleId": bounded(&line.rule_id),
        "kind": line.kind.map(finding_kind),
        "severity": line.severity.to_string(),
        "hardness": line.hardness.map(|hardness| hardness.as_str()),
        "summary": public_text(&line.summary),
        "observedAt": rfc3339(line.observed_at),
    })
}

fn findings_page(snapshot: &DodSnapshot) -> Value {
    let verified = snapshot.status.export_verified();
    let state = findings_state(snapshot);
    if state != PageState::Readable {
        return PageBody::without_data(state, verified).into_page(snapshot);
    }
    let selection = select_findings(
        snapshot,
        &FindingsQuery {
            limit: SECURITY_PAGE_LIMIT,
            ..FindingsQuery::default()
        },
    );
    PageBody {
        state,
        // Der Befundexport trägt keine Schreibzeit; wie frisch die Sensoren
        // sind, steht in `status.health`.
        recorded_at: None,
        stale: None,
        verified,
        truncated: !selection.complete || selection.matched > selection.shown.len(),
        total: selection.complete.then(|| count(selection.matched)),
        items: selection.shown.iter().map(finding_item).collect(),
    }
    .into_page(snapshot)
}

// ── Sensoren ────────────────────────────────────────────────────────────────

/// Zählerstände der Sensoren. Ein nicht gemeldeter Zähler fehlt, statt als `0`
/// zu erscheinen.
fn samples_page(snapshot: &DodSnapshot) -> Value {
    let verified = snapshot.status.export_verified();
    let report = match health(snapshot) {
        Ok(report) => report,
        Err(state) => return PageBody::without_data(state, verified).into_page(snapshot),
    };
    let written_at = rfc3339(report.written_at);
    let mut items = Vec::new();
    for sensor in &report.sensors {
        for (metric, value) in [
            ("readings_total", sensor.readings_total),
            ("errors_total", sensor.errors_total),
        ] {
            let Some(value) = value else {
                continue;
            };
            items.push(json!({
                "sensor": bounded(&sensor.id),
                "observedAt": written_at,
                "metric": metric,
                "value": value,
            }));
        }
    }
    let truncated = report.sensors_truncated || items.len() > SAMPLE_PAGE_LIMIT;
    items.truncate(SAMPLE_PAGE_LIMIT);
    PageBody {
        state: PageState::Readable,
        recorded_at: Some(written_at),
        stale: Some(report.is_stale(snapshot.as_of, HEALTH_MAX_AGE)),
        verified,
        truncated,
        total: (!truncated).then(|| count(items.len())),
        items,
    }
    .into_page(snapshot)
}

fn event_kind(sensor: &str, state: SensorHealthState, virtual_machine: bool) -> Value {
    match state {
        SensorHealthState::Degraded => json!({ "kind": "sensor-degraded", "sensor": sensor }),
        SensorHealthState::Bound | SensorHealthState::Retrying | SensorHealthState::Unknown => {
            json!({
                "kind": "sensor-state",
                "sensor": sensor,
                "state": sensor_state_label(state),
            })
        }
        SensorHealthState::NotPresent => {
            let mut kind = json!({
                "kind": "sensor-state",
                "sensor": sensor,
                "state": sensor_state_label(state),
            });
            if virtual_machine {
                kind["reason"] = json!("virtual_machine");
            }
            kind
        }
    }
}

/// Zustandswechsel der Sensoren, neueste zuerst.
///
/// Immer als gekürzt markiert: der Bericht hält je Sensor nur die letzten
/// Wechsel, und rohe Ereignisse werden nicht exportiert.
fn events_page(snapshot: &DodSnapshot) -> Value {
    let verified = snapshot.status.export_verified();
    let report = match health(snapshot) {
        Ok(report) => report,
        Err(state) => return PageBody::without_data(state, verified).into_page(snapshot),
    };
    let mut reported = false;
    let mut changes = Vec::new();
    for sensor in &report.sensors {
        let Some(history) = sensor
            .detail
            .as_ref()
            .and_then(|detail| detail.history.as_ref())
        else {
            continue;
        };
        reported = true;
        let id = bounded(&sensor.id);
        // Der Bericht führt den ältesten Wechsel zuerst; umgekehrt gelesen
        // bleibt bei gleicher Zeit der jüngere vorn (stabile Sortierung).
        // Vom Grund bleibt nur der feste Beleg: anderer Text kann Pfade tragen.
        changes.extend(history.iter().rev().map(|change| {
            (
                change.at,
                id.clone(),
                change.health,
                change.degrade_reason.as_deref() == Some("virtual_machine"),
            )
        }));
    }
    if !reported {
        return PageBody::without_data(PageState::Unavailable, verified).into_page(snapshot);
    }
    changes.sort_by_key(|(at, ..)| Reverse(*at));
    changes.truncate(SECURITY_PAGE_LIMIT);
    PageBody {
        state: PageState::Readable,
        recorded_at: Some(rfc3339(report.written_at)),
        stale: Some(report.is_stale(snapshot.as_of, HEALTH_MAX_AGE)),
        verified,
        truncated: true,
        total: None,
        items: changes
            .into_iter()
            .map(|(at, sensor, state, virtual_machine)| {
                json!({
                    "sensor": sensor,
                    "observedAt": rfc3339(at),
                    "actor": null,
                    "kind": event_kind(&sensor, state, virtual_machine),
                })
            })
            .collect(),
    }
    .into_page(snapshot)
}

// ── Aufgezeichneter Verlauf ─────────────────────────────────────────────────

/// Die Daten eines Verlaufs oder der Zustand der Seite ohne sie; `None` ist
/// ein nicht verdrahteter Dienst.
fn recorded<T>(read: Option<HistoryRead<T>>) -> Result<T, PageState> {
    match read {
        Some(HistoryRead::Readable(data)) => Ok(data),
        Some(HistoryRead::Missing) => Err(PageState::Missing),
        Some(HistoryRead::Unreadable) => Err(PageState::Unreadable),
        None => Err(PageState::Unavailable),
    }
}

fn verdict_item(record: &VerdictRecord) -> Value {
    json!({
        "findingId": bounded(record.finding_id().as_str()),
        "boundEvidenceDigest": record.record_digest().to_string(),
        "classification": record.classification().as_str(),
        "severity": record.severity().as_str(),
        "rationale": public_text(record.rationale()),
        "suggestedResponse": record.suggested_response().map(|response| response.as_str()),
        "issuedBy": record.model().map(bounded),
        "issuedAt": record.created_at().to_string(),
    })
}

fn verdicts_page(
    snapshot: &DodSnapshot,
    read: Option<HistoryRead<(u64, Vec<VerdictRecord>)>>,
) -> Value {
    let (records, rows) = match recorded(read) {
        Ok(chain) => chain,
        Err(state) => return PageBody::without_data(state, false).into_page(snapshot),
    };
    PageBody {
        state: PageState::Readable,
        recorded_at: rows.last().map(|record| record.created_at().to_string()),
        stale: None,
        // Der Speicher liefert nur eine vollständig geprüfte Kette.
        verified: true,
        truncated: records > count(rows.len()),
        total: Some(records),
        // Der Speicher liefert das älteste Urteil zuerst.
        items: rows.iter().rev().map(verdict_item).collect(),
    }
    .into_page(snapshot)
}

const fn action_label(action: DefenseAction) -> &'static str {
    match action {
        DefenseAction::Freeze => "freeze",
        DefenseAction::Thaw => "thaw",
        DefenseAction::IsolateNetwork => "isolate_network",
        DefenseAction::LiftIsolation => "lift_isolation",
        DefenseAction::KillProcessTree => "kill_process_tree",
    }
}

const fn outcome_label(outcome: DefenseOutcome) -> &'static str {
    match outcome {
        DefenseOutcome::Denied => "denied",
        DefenseOutcome::ObservedFrozen => "observed_frozen",
        DefenseOutcome::ObservedThawed => "observed_thawed",
        DefenseOutcome::ObservedIsolated => "observed_isolated",
        DefenseOutcome::ObservedIsolationLifted => "observed_isolation_lifted",
        DefenseOutcome::ObservedProcessesGone => "observed_processes_gone",
        DefenseOutcome::RecordedExecution => "recorded_execution",
        DefenseOutcome::RecordedFailure => "recorded_failure",
        DefenseOutcome::NoEffect => "no_effect",
        DefenseOutcome::Unresolved => "unresolved",
        DefenseOutcome::RetiredUnresolved => "retired_unresolved",
    }
}

fn unix_rfc3339(unix: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(unix).ok().map(rfc3339)
}

/// Einträge und Schreibzeit des Schutzverlaufs; `None`, sobald eine Zeit nicht
/// darstellbar ist. Ein solcher Bericht ist ungültig, und eine einzelne Zeile
/// still wegzulassen würde das verdecken.
fn freeze_items(audit: &DefenseAudit) -> Option<(String, Vec<Value>)> {
    let items = audit
        .rows
        .iter()
        .take(SECURITY_PAGE_LIMIT)
        .map(|row| {
            unix_rfc3339(row.issued_unix).map(|issued_at| {
                json!({
                    "recordDigest": row.record_digest.to_string(),
                    "issuedAt": issued_at,
                    "action": action_label(row.action),
                    "outcome": outcome_label(row.outcome),
                })
            })
        })
        .collect::<Option<Vec<Value>>>()?;
    Some((unix_rfc3339(audit.written_unix)?, items))
}

fn freeze_page(snapshot: &DodSnapshot, read: Option<HistoryRead<DefenseAudit>>) -> Value {
    let audit = match recorded(read) {
        Ok(audit) => audit,
        Err(state) => return PageBody::without_data(state, false).into_page(snapshot),
    };
    let Some((written_at, items)) = freeze_items(&audit) else {
        return PageBody::without_data(PageState::Unreadable, false).into_page(snapshot);
    };
    let truncated = audit.truncated || audit.rows.len() > items.len();
    PageBody {
        state: PageState::Readable,
        recorded_at: Some(written_at),
        // Die Datei entsteht nur bei Journalaktivität; ihr Alter beweist
        // nichts.
        stale: None,
        verified: true,
        truncated,
        total: (!truncated).then(|| count(items.len())),
        items,
    }
    .into_page(snapshot)
}

// ── Operationen ─────────────────────────────────────────────────────────────

/// Argument-Container der fünf Operationen — leer, weil `GET`-Routen weder
/// Rumpf noch Parameter tragen.
#[derive(Debug, Default, serde::Deserialize, harw_macros::FromRawArgs)]
pub struct SecurityListArgs {}

/// Der gemeinsame Anfang: Mandanten ablehnen, dann den DoD-Stand lesen.
async fn host_snapshot(ctx: &OpContext) -> Result<Arc<DodSnapshot>, OpError> {
    if ctx.tenant().is_some() {
        return Err(OpError::NotAvailable(
            "die DoD-Aufzeichnungen gelten für den ganzen Host und stehen mandantengebundenen \
             Aufrufern nicht zur Verfügung"
                .to_owned(),
        ));
    }
    fetch(ctx).await
}

/// Liest einen Verlauf abseits des Async-Workers; `None`, wenn der Dienst
/// nicht verdrahtet ist.
async fn read_history<T: Send + 'static>(
    ctx: &OpContext,
    read: impl FnOnce(&SecurityHistory) -> HistoryRead<T> + Send + 'static,
) -> Result<Option<HistoryRead<T>>, OpError> {
    let Some(history) = ctx.service::<SecurityHistory>().cloned() else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || read(&history))
        .await
        .map(Some)
        .map_err(|_| OpError::Execution("der DoD-Verlauf konnte nicht gelesen werden".to_owned()))
}

/// Listet die Zustandswechsel der DoD-Sensoren, neueste zuerst.
///
/// # Returns
/// Die Seite als JSON in `text` und `data` (siehe Moduldoku, „Antwortform“).
///
/// # Errors
/// [`OpError::NotAvailable`] und [`OpError::Execution`], siehe Moduldoku.
#[operation(
    name = "security.events.list",
    summary = "Listet Zustandswechsel der DoD-Sensoren. Nur lesend.",
    domain = "security",
    permission = "operator",
    web(path = "/api/security/events", method = "get", approval = "none")
)]
async fn security_events_list(
    ctx: &OpContext,
    _args: SecurityListArgs,
) -> Result<OpOutput, OpError> {
    let snapshot = host_snapshot(ctx).await?;
    model_output(events_page(&snapshot))
}

/// Listet die neuesten DoD-Befunde, höchstens [`SECURITY_PAGE_LIMIT`].
///
/// # Returns
/// Die Seite als JSON in `text` und `data` (siehe Moduldoku, „Antwortform“).
///
/// # Errors
/// [`OpError::NotAvailable`] und [`OpError::Execution`], siehe Moduldoku.
#[operation(
    name = "security.findings.list",
    summary = "Listet die neuesten DoD-Befunde. Nur lesend.",
    domain = "security",
    permission = "operator",
    web(path = "/api/security/findings", method = "get", approval = "none")
)]
async fn security_findings_list(
    ctx: &OpContext,
    _args: SecurityListArgs,
) -> Result<OpOutput, OpError> {
    let snapshot = host_snapshot(ctx).await?;
    model_output(findings_page(&snapshot))
}

/// Listet den aufgezeichneten Schutzverlauf; kein Nachweis über den heutigen
/// Zustand einer cgroup.
///
/// # Returns
/// Die Seite als JSON in `text` und `data` (siehe Moduldoku, „Antwortform“).
///
/// # Errors
/// [`OpError::NotAvailable`] und [`OpError::Execution`], siehe Moduldoku.
#[operation(
    name = "security.freeze.list",
    summary = "Listet den aufgezeichneten Verlauf von Einfrieren und Freigabe. Nur lesend.",
    domain = "security",
    permission = "operator",
    web(path = "/api/security/freeze", method = "get", approval = "none")
)]
async fn security_freeze_list(
    ctx: &OpContext,
    _args: SecurityListArgs,
) -> Result<OpOutput, OpError> {
    let snapshot = host_snapshot(ctx).await?;
    // Frische Zeit statt `snapshot.as_of`: der Stand ist kurz gepuffert, ein
    // neuerer Bericht sähe sonst aus, als käme er aus der Zukunft.
    let read = read_history(ctx, |history| {
        history.defense_audit(OffsetDateTime::now_utc().unix_timestamp())
    })
    .await?;
    model_output(freeze_page(&snapshot, read))
}

/// Listet die Zählerstände der DoD-Sensoren, höchstens [`SAMPLE_PAGE_LIMIT`].
///
/// # Returns
/// Die Seite als JSON in `text` und `data` (siehe Moduldoku, „Antwortform“).
///
/// # Errors
/// [`OpError::NotAvailable`] und [`OpError::Execution`], siehe Moduldoku.
#[operation(
    name = "security.samples.list",
    summary = "Listet die Zählerstände der DoD-Sensoren. Nur lesend.",
    domain = "security",
    permission = "operator",
    web(path = "/api/security/samples", method = "get", approval = "none")
)]
async fn security_samples_list(
    ctx: &OpContext,
    _args: SecurityListArgs,
) -> Result<OpOutput, OpError> {
    let snapshot = host_snapshot(ctx).await?;
    model_output(samples_page(&snapshot))
}

/// Listet die neuesten Modell-Urteile zu DoD-Befunden. Ein Urteil ist eine
/// Aussage des Modells, kein Triage-Ergebnis und keine Anweisung.
///
/// # Returns
/// Die Seite als JSON in `text` und `data` (siehe Moduldoku, „Antwortform“).
///
/// # Errors
/// [`OpError::NotAvailable`] und [`OpError::Execution`], siehe Moduldoku.
#[operation(
    name = "security.verdicts.list",
    summary = "Listet die neuesten Modell-Urteile zu DoD-Befunden. Nur lesend.",
    domain = "security",
    permission = "operator",
    web(path = "/api/security/verdicts", method = "get", approval = "none")
)]
async fn security_verdicts_list(
    ctx: &OpContext,
    _args: SecurityListArgs,
) -> Result<OpOutput, OpError> {
    let snapshot = host_snapshot(ctx).await?;
    let read = read_history(ctx, |history| history.verdicts(SECURITY_PAGE_LIMIT)).await?;
    model_output(verdicts_page(&snapshot, read))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use harw_dod_client::health::{SensorDetail, SensorTransition};
    use harw_dod_client::{
        ConfigReport, DodStatus, ExportPaths, ExportSource, FindingHardness, FindingsTail,
        InstallState, SensorHealthEntry, UnitState, UnitStatus, WardenState, parse_finding_line,
        summarize,
    };
    use harw_operations::context::ServiceMap;
    use harw_operations::{
        ApprovalPolicy, OpInput, Operation, OperationDomain, PermissionTier, Surface, WebMethod,
    };
    use harw_session_store::dod_verdict::{
        NewVerdict, StoredClassification, StoredResponse, StoredSeverity, VerdictStore,
    };
    use harw_types::dod_audit::DefenseAuditRow;
    use harw_types::{ContentDigest, FindingId, TenantId};

    use super::*;
    use crate::dod::{DodBackend, DodService};
    use crate::knowledge_test_support::op_context;
    use crate::test_support::{TestError, TestResult, ctx};

    const NOW_UNIX: i64 = 1_790_000_000;

    fn at(offset_secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(NOW_UNIX + offset_secs)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH)
    }

    fn line(id: &str, offset_secs: i64, summary: &str) -> TestResult<FindingLine> {
        let raw = json!({
            "schema_version": 2,
            "finding_id": id,
            "host": "host-a",
            "rule_id": "egress-flow",
            "severity": "high",
            "summary": summary,
            "observed_at": rfc3339(at(offset_secs)),
            "scope": "/sys/fs/cgroup/harw.slice",
        });
        parse_finding_line(&raw.to_string()).ok_or(TestError::Unexpected(format!("{id} parses")))
    }

    fn sensor(id: &str, state: SensorHealthState) -> SensorHealthEntry {
        SensorHealthEntry {
            id: id.to_owned(),
            health: state,
            degrade_reason: Some("probe below /var/lib/harw-dod gone".to_owned()),
            last_ok_at: None,
            readings_total: Some(42),
            errors_total: Some(0),
            detail: None,
        }
    }

    fn snapshot_of(lines: Vec<FindingLine>) -> DodSnapshot {
        DodSnapshot {
            status: DodStatus {
                unsupported_health_schema_version: None,
                install: InstallState::Installed {
                    libexec_dir: PathBuf::from("/usr/local/libexec/harw-dod"),
                },
                config: ConfigReport::Missing {
                    path: PathBuf::from("/etc/harw-dod/config.toml"),
                },
                units: vec![UnitState {
                    unit: "harw-sentinel.service".to_owned(),
                    status: UnitStatus::Unknown {
                        reason: "/var/lib/systemd unreadable on host-a".to_owned(),
                    },
                }],
                warden: WardenState::Unknown,
                health: Some(HealthReport {
                    schema_version: 1,
                    written_at: at(0),
                    config_digest: None,
                    profile: Some("host-a".to_owned()),
                    expected_sensors: None,
                    sensors: vec![sensor("exec", SensorHealthState::Bound)],
                    sensors_truncated: false,
                    ipc: None,
                    landlock: None,
                    coverage: None,
                    findings_export: None,
                }),
                health_export: ExportState::Readable,
                findings: summarize(&lines, Duration::from_secs(24 * 3600), at(0)),
                findings_export: ExportState::Readable,
                export_paths: ExportPaths::in_dir(
                    Path::new("/var/lib/harw-dod/export"),
                    ExportSource::System,
                ),
            },
            findings: Some(FindingsTail {
                lines,
                truncated: false,
            }),
            as_of: at(0),
            notes: vec!["/var/lib/harw-dod/export changed".to_owned()],
        }
    }

    fn report(snapshot: &mut DodSnapshot) -> TestResult<&mut HealthReport> {
        snapshot
            .status
            .health
            .as_mut()
            .ok_or(TestError::Missing("fixture health"))
    }

    struct FakeBackend(DodSnapshot);

    impl DodBackend for FakeBackend {
        fn read(&self, _now: OffsetDateTime) -> DodSnapshot {
            self.0.clone()
        }
    }

    fn context(snapshot: DodSnapshot, history: Option<SecurityHistory>) -> TestResult<OpContext> {
        let mut services = ServiceMap::new();
        services.insert(Arc::new(DodService::new(Arc::new(FakeBackend(snapshot)))));
        if let Some(history) = history {
            services.insert(history);
        }
        op_context(services)
    }

    async fn call(op: &dyn Operation, context: &OpContext) -> TestResult<Value> {
        let output = op
            .run(context, OpInput::model_tool(Value::Null))
            .await
            .map_err(ctx("operation runs"))?;
        let parsed: Value = serde_json::from_str(&output.text).map_err(ctx("text is JSON"))?;
        assert_eq!(Some(&parsed), output.data.as_ref(), "text and data agree");
        Ok(parsed)
    }

    fn operations() -> [&'static dyn Operation; 5] {
        [
            &SecurityEventsListOperation,
            &SecurityFindingsListOperation,
            &SecurityFreezeListOperation,
            &SecuritySamplesListOperation,
            &SecurityVerdictsListOperation,
        ]
    }

    fn one_freeze(_now: i64) -> std::io::Result<DefenseAudit> {
        Ok(DefenseAudit::capture(
            1_000,
            false,
            vec![DefenseAuditRow {
                record_digest: ContentDigest::of(b"record"),
                issued_unix: 900,
                action: DefenseAction::Freeze,
                outcome: DefenseOutcome::ObservedFrozen,
            }],
        ))
    }

    fn history_at(state: &Path) -> SecurityHistory {
        SecurityHistory::new(VerdictStore::new(state), one_freeze)
    }

    fn append_verdict(store: &VerdictStore, id: &str, created_secs: i64) -> TestResult {
        store
            .append(&NewVerdict {
                finding_id: FindingId::from_str(id),
                record_digest: ContentDigest::of(id.as_bytes()),
                classification: StoredClassification::Suspicious,
                severity: StoredSeverity::High,
                suggested_response: Some(StoredResponse::Escalate),
                confidence: None,
                rationale: "schreibt nach /var/lib/other".to_owned(),
                model: None,
                created_at: jiff::Timestamp::from_second(created_secs)
                    .map_err(ctx("timestamp in range"))?,
            })
            .map(|_| ())
            .map_err(ctx("append verdict"))
    }

    fn assert_no_data(page: &Value, state: &str) {
        assert_eq!(page["state"], json!(state));
        assert_eq!(page["items"], json!([]));
        for unknown in ["total", "recordedAt", "stale"] {
            assert_eq!(page[unknown], Value::Null, "{unknown}");
        }
        assert_eq!(page["truncated"], json!(false));
    }

    #[test]
    fn every_operation_has_only_the_read_only_web_surface() {
        let paths = [
            "/api/security/events",
            "/api/security/findings",
            "/api/security/freeze",
            "/api/security/samples",
            "/api/security/verdicts",
        ];
        for (op, path) in operations().into_iter().zip(paths) {
            let meta = op.meta();
            assert_eq!(meta.permission, PermissionTier::Operator, "{}", meta.name);
            assert_eq!(meta.domain, OperationDomain::Security, "{}", meta.name);
            assert_eq!(
                meta.surfaces,
                [Surface::Web {
                    path,
                    method: WebMethod::Get,
                    approval: ApprovalPolicy::None,
                }],
                "{}",
                meta.name
            );
        }
    }

    #[tokio::test]
    async fn findings_are_newest_first_bounded_and_marked_truncated() -> TestResult {
        let mut lines = Vec::new();
        for n in 0..51_i64 {
            lines.push(line(&format!("f-{n}"), n - 100, "egress")?);
        }
        let newest = lines.last_mut().ok_or(TestError::Missing("newest line"))?;
        newest.kind = Some(FindingKind::RuleTriggered);
        newest.hardness = Some(FindingHardness::Correlated);
        let context = context(snapshot_of(lines), None)?;
        let page = call(&SecurityFindingsListOperation, &context).await?;
        assert_eq!(page["state"], json!("readable"));
        assert_eq!(page["verified"], json!(true));
        assert_eq!(page["truncated"], json!(true));
        assert_eq!(page["total"], json!(51));
        assert_eq!(
            page["items"].as_array().map(Vec::len),
            Some(SECURITY_PAGE_LIMIT)
        );
        assert_eq!(
            page["items"][0],
            json!({
                "state": "rule-checked",
                "findingId": "f-50",
                "ruleId": "egress-flow",
                "kind": "rule-triggered",
                "severity": "high",
                "hardness": "correlated",
                "summary": "egress",
                "observedAt": rfc3339(at(-50)),
            })
        );
        // Ältere Exportformen nennen Art und Härte nicht.
        assert_eq!(page["items"][1]["kind"], Value::Null);
        assert_eq!(page["items"][1]["hardness"], Value::Null);
        assert_eq!(page["status"]["findings"]["total"], json!(51));
        Ok(())
    }

    #[test]
    fn missing_unreadable_and_empty_findings_stay_apart() {
        let mut snapshot = snapshot_of(Vec::new());
        let empty = findings_page(&snapshot);
        assert_eq!(empty["state"], json!("readable"));
        assert_eq!(empty["total"], json!(0));
        assert_eq!(empty["truncated"], json!(false));

        snapshot.findings = None;
        // Zwischen Status und Endstück verschwunden: nichts gelesen.
        assert_no_data(&findings_page(&snapshot), "unreadable");
        snapshot.status.findings_export = ExportState::Missing;
        let page = findings_page(&snapshot);
        assert_no_data(&page, "missing");
        assert_eq!(page["status"]["findings"]["total"], Value::Null);
        snapshot.status.findings_export = ExportState::Unreadable {
            reason: "/var/lib/harw-dod/export: denied".to_owned(),
        };
        let page = findings_page(&snapshot);
        assert_no_data(&page, "unreadable");
        assert!(!page.to_string().contains("denied"));
    }

    #[test]
    fn an_incomplete_tail_has_no_total() {
        let mut snapshot = snapshot_of(Vec::new());
        snapshot.findings = Some(FindingsTail {
            lines: Vec::new(),
            truncated: true,
        });
        let page = findings_page(&snapshot);
        assert_eq!(page["state"], json!("readable"));
        assert_eq!(page["truncated"], json!(true));
        assert_eq!(page["total"], Value::Null);
    }

    #[test]
    fn stale_and_unverified_sources_are_marked() -> TestResult {
        let mut snapshot = snapshot_of(Vec::new());
        report(&mut snapshot)?.written_at = at(-3_600);
        let page = samples_page(&snapshot);
        assert_eq!(page["stale"], json!(true));
        assert_eq!(page["recordedAt"], json!(rfc3339(at(-3_600))));
        assert_eq!(page["status"]["health"]["stale"], json!(true));
        assert_eq!(page["status"]["health"]["missing"], Value::Null);
        assert_eq!(page["status"]["warden"], json!("unknown"));

        snapshot.status.export_paths =
            ExportPaths::in_dir(Path::new("/var/lib/export"), ExportSource::Home);
        for page in [
            findings_page(&snapshot),
            samples_page(&snapshot),
            events_page(&snapshot),
        ] {
            assert_eq!(page["verified"], json!(false));
        }
        Ok(())
    }

    #[test]
    fn a_health_export_without_a_usable_report_has_no_counts() {
        let mut snapshot = snapshot_of(Vec::new());
        snapshot.status.health = None;
        assert_no_data(&samples_page(&snapshot), "unreadable");
        snapshot.status.health_export = ExportState::Missing;
        let page = events_page(&snapshot);
        assert_no_data(&page, "missing");
        let health = &page["status"]["health"];
        for unknown in ["writtenAt", "stale", "reported", "degraded", "missing"] {
            assert_eq!(health[unknown], Value::Null, "{unknown}");
        }
    }

    #[test]
    fn an_unreported_counter_is_omitted_and_never_zero() -> TestResult {
        let mut snapshot = snapshot_of(Vec::new());
        let mut silent = sensor("tcp-connect", SensorHealthState::Degraded);
        silent.readings_total = None;
        report(&mut snapshot)?.sensors.push(silent);
        let page = samples_page(&snapshot);
        assert_eq!(page["total"], json!(3));
        let of_silent: Vec<&Value> = page["items"]
            .as_array()
            .ok_or(TestError::Missing("items"))?
            .iter()
            .filter(|item| item["sensor"] == json!("tcp-connect"))
            .collect();
        assert_eq!(of_silent.len(), 1);
        assert_eq!(of_silent[0]["metric"], json!("errors_total"));
        assert_eq!(page["status"]["health"]["degraded"], json!(1));

        report(&mut snapshot)?.sensors_truncated = true;
        let page = samples_page(&snapshot);
        assert_eq!(page["truncated"], json!(true));
        assert_eq!(page["total"], Value::Null);
        Ok(())
    }

    #[test]
    fn sensor_changes_are_newest_first_and_never_complete() -> TestResult {
        let mut snapshot = snapshot_of(Vec::new());
        assert_no_data(&events_page(&snapshot), "unavailable");

        let change = |offset, health| SensorTransition {
            at: at(offset),
            health,
            degrade_reason: Some("lost /var/lib/probe".to_owned()),
        };
        report(&mut snapshot)?.sensors[0].detail = Some(SensorDetail {
            history: Some(vec![
                change(-30, SensorHealthState::Bound),
                change(-10, SensorHealthState::Degraded),
            ]),
            ..SensorDetail::default()
        });
        let page = events_page(&snapshot);
        assert_eq!(page["state"], json!("readable"));
        assert_eq!(page["truncated"], json!(true));
        assert_eq!(page["total"], Value::Null);
        assert_eq!(
            page["items"],
            json!([
                {
                    "sensor": "exec",
                    "observedAt": rfc3339(at(-10)),
                    "actor": null,
                    "kind": { "kind": "sensor-degraded", "sensor": "exec" },
                },
                {
                    "sensor": "exec",
                    "observedAt": rfc3339(at(-30)),
                    "actor": null,
                    "kind": { "kind": "sensor-state", "sensor": "exec", "state": "bound" },
                },
            ])
        );
        Ok(())
    }

    #[test]
    fn missing_hardware_names_only_a_proven_virtual_machine() -> TestResult {
        let mut snapshot = snapshot_of(Vec::new());
        let change = |offset, reason: Option<&str>| SensorTransition {
            at: at(offset),
            health: SensorHealthState::NotPresent,
            degrade_reason: reason.map(str::to_owned),
        };
        report(&mut snapshot)?.sensors[0].detail = Some(SensorDetail {
            history: Some(vec![
                change(-30, Some("virtual_machine")),
                change(-20, None),
                change(-10, Some("/var/lib/probe")),
            ]),
            ..SensorDetail::default()
        });
        let page = events_page(&snapshot);
        let kinds: Vec<&Value> = page["items"]
            .as_array()
            .ok_or(TestError::Missing("items"))?
            .iter()
            .map(|item| &item["kind"])
            .collect();
        let bare = json!({ "kind": "sensor-state", "sensor": "exec", "state": "not_present" });
        let mut proven = bare.clone();
        proven["reason"] = json!("virtual_machine");
        assert_eq!(kinds, [&bare, &bare, &proven]);
        assert!(!page.to_string().contains("/var/lib"));
        Ok(())
    }

    #[tokio::test]
    async fn an_unwired_history_is_unavailable_and_not_empty() -> TestResult {
        let context = context(snapshot_of(Vec::new()), None)?;
        for op in [
            &SecurityVerdictsListOperation as &dyn Operation,
            &SecurityFreezeListOperation,
        ] {
            assert_no_data(&call(op, &context).await?, "unavailable");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_injected_history_is_listed_newest_first() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = context(snapshot_of(Vec::new()), Some(history_at(temp.path())))?;
        // Ein fehlender Speicher ist keine leere Liste.
        assert_no_data(
            &call(&SecurityVerdictsListOperation, &context).await?,
            "missing",
        );

        let store = VerdictStore::new(temp.path());
        append_verdict(&store, "f-1", 100)?;
        append_verdict(&store, "f-2", 200)?;
        let page = call(&SecurityVerdictsListOperation, &context).await?;
        assert_eq!(page["state"], json!("readable"));
        assert_eq!(page["verified"], json!(true));
        assert_eq!(page["total"], json!(2));
        assert_eq!(page["truncated"], json!(false));
        assert_eq!(page["recordedAt"], json!("1970-01-01T00:03:20Z"));
        assert_eq!(
            page["items"][0],
            json!({
                "findingId": "f-2",
                "boundEvidenceDigest": ContentDigest::of(b"f-2").to_string(),
                "classification": "suspicious",
                "severity": "high",
                "rationale": "schreibt nach [Pfad]",
                "suggestedResponse": "escalate",
                "issuedBy": null,
                "issuedAt": "1970-01-01T00:03:20Z",
            })
        );

        let page = call(&SecurityFreezeListOperation, &context).await?;
        assert_eq!(page["state"], json!("readable"));
        assert_eq!(page["total"], json!(1));
        assert_eq!(page["recordedAt"], json!("1970-01-01T00:16:40Z"));
        assert_eq!(
            page["items"],
            json!([{
                "recordDigest": ContentDigest::of(b"record").to_string(),
                "issuedAt": "1970-01-01T00:15:00Z",
                "action": "freeze",
                "outcome": "observed_frozen",
            }])
        );
        Ok(())
    }

    #[test]
    fn a_retired_or_unrepresentable_freeze_history_is_not_presented_as_complete() {
        let snapshot = snapshot_of(Vec::new());
        let page = freeze_page(
            &snapshot,
            Some(HistoryRead::Readable(DefenseAudit::capture(
                1_000,
                true,
                Vec::new(),
            ))),
        );
        assert_eq!(page["truncated"], json!(true));
        assert_eq!(page["total"], Value::Null);
        let page = freeze_page(
            &snapshot,
            Some(HistoryRead::Readable(DefenseAudit::capture(
                i64::MAX,
                false,
                Vec::new(),
            ))),
        );
        assert_no_data(&page, "unreadable");
    }

    /// Die Ergebnisse tragen dieselbe Schreibweise wie die Datei des
    /// Eskalators.
    #[test]
    fn freeze_labels_match_the_wire_form() -> TestResult {
        for outcome in [
            DefenseOutcome::Denied,
            DefenseOutcome::ObservedFrozen,
            DefenseOutcome::ObservedThawed,
            DefenseOutcome::ObservedIsolated,
            DefenseOutcome::ObservedIsolationLifted,
            DefenseOutcome::ObservedProcessesGone,
            DefenseOutcome::RecordedExecution,
            DefenseOutcome::RecordedFailure,
            DefenseOutcome::NoEffect,
            DefenseOutcome::Unresolved,
            DefenseOutcome::RetiredUnresolved,
        ] {
            assert_eq!(
                serde_json::to_value(outcome).map_err(ctx("outcome encodes"))?,
                json!(outcome_label(outcome))
            );
        }
        for action in [
            DefenseAction::Freeze,
            DefenseAction::Thaw,
            DefenseAction::IsolateNetwork,
            DefenseAction::LiftIsolation,
            DefenseAction::KillProcessTree,
        ] {
            assert_eq!(
                serde_json::to_value(action).map_err(ctx("action encodes"))?,
                json!(action_label(action))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_tenant_bound_caller_is_refused() -> TestResult {
        let context =
            context(snapshot_of(Vec::new()), None)?.with_tenant(TenantId::from_str("tenant-a"));
        for op in operations() {
            let result = op.run(&context, OpInput::model_tool(Value::Null)).await;
            assert!(
                matches!(result, Err(OpError::NotAvailable(_))),
                "{}",
                op.meta().name
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pages_carry_no_host_scope_or_path() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        append_verdict(&VerdictStore::new(temp.path()), "f-1", 100)?;
        let mut snapshot = snapshot_of(vec![line(
            "f-1",
            -10,
            "write below /var/lib/harw-dod by cgroup=/sys/fs/cgroup/harw.slice",
        )?]);
        report(&mut snapshot)?.sensors[0].detail = Some(SensorDetail {
            history: Some(vec![SensorTransition {
                at: at(-5),
                health: SensorHealthState::Degraded,
                degrade_reason: Some("/var/lib/probe on host-a".to_owned()),
            }]),
            ..SensorDetail::default()
        });
        let context = context(snapshot, Some(history_at(temp.path())))?;
        for op in operations() {
            let text = call(op, &context).await?.to_string();
            for private in ["/sys/fs/cgroup", "host-a", "/var/lib", "/etc/", "/usr/"] {
                assert!(
                    !text.contains(private),
                    "{}: {private}: {text}",
                    op.meta().name
                );
            }
        }
        Ok(())
    }

    #[test]
    fn public_text_replaces_paths_and_secrets_but_keeps_networks() {
        for (raw, shown) in [
            ("/etc/passwd", "[Pfad]"),
            ("las /etc/passwd, dann mehr", "las [Pfad] dann mehr"),
            ("(cwd=/root/x)", "(cwd=[Pfad]"),
            ("pfad:/var/lib/x", "pfad:[Pfad]"),
            ("\"/var/lib/x\"", "\"[Pfad]"),
            ("file:///home/a/b", "[Pfad]"),
            ("siehe FILE:///home/a", "siehe [Pfad]"),
            ("10.0.0.0/8", "10.0.0.0/8"),
            ("fe80::/10", "fe80::/10"),
            ("n/a", "n/a"),
            ("tcp/443", "tcp/443"),
            ("a / b", "a / b"),
            ("https://example.org/a", "https://example.org/a"),
        ] {
            assert_eq!(public_text(raw), shown, "{raw}");
        }
        let secret = public_text("token=abc123 gesetzt");
        assert!(!secret.contains("abc123"), "{secret}");
    }
}
