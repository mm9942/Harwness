//! `/jobs` — Hintergrund-Jobs der Sitzung ansehen, stoppen und ihre Logs
//! lesen (Plan R9, Teil F; `harw-tool-job`).
//!
//! # Unterbefehle
//! - `/jobs` bzw. `/jobs list` — alle Jobs der Sitzung (auch frühere,
//!   abgelöste), eine Zeile je Job: Kennung, Zustand, Laufzeit, Fortschritt,
//!   Name.
//! - `/jobs show <id>` — Zustand, Befehl, Besitzer, Fortschritt,
//!   Fehler-/Warnzahlen und die letzten Ausgabezeilen.
//! - `/jobs stop <id> [TERM|INT|HUP|KILL]` — Signal an die ganze
//!   Prozessgruppe, nach der Gnadenfrist SIGKILL.
//! - `/jobs logs <id> [n]` — die letzten `n` Zeilen (Vorgabe 40, höchstens
//!   400) von stdout und stderr sowie der Pfad der Logdateien.
//! - `/jobs work` — die durablen Arbeitsaufträge des Job-Stores (auch
//!   `memory_maintenance`) mit Art, Zustand, `end` (Disposition:
//!   `succeeded`, `failed`, `timed_out`, `cancelled`), Frist und Grund;
//!   Abbruch über `/stop <id>`.
//! - `/jobs wait <id> [sekunden]` — wartet auf das Ende eines durablen Jobs
//!   (Vorgabe 30 s, höchstens 300 s) und zeigt dann dieselbe Zeile; kehrt
//!   nach Ablauf der Wartezeit mit dem aktuellen Stand zurück.
//! - `/jobs permits [lane] [n]` — variable Parallelität: ohne Argumente die
//!   Lanes (`work_driver`, `memory` des Job-Workers; `process` der
//!   Prozess-Jobs) mit Limit und belegten Permits, mit `lane n` setzt es das
//!   Limit zur Laufzeit (Erhöhen startet wartende Jobs sofort, Senken stoppt
//!   keinen laufenden Job). Der Worker übernimmt Änderungen beim nächsten
//!   Poll (`lane-limits.json` im Job-Store). Vorgabe aus `[jobs] max_running`.
//!
//! # Rechte
//! Nur Kommando-Fläche (`tui_only`, kein Modell-Werkzeug): die getippte
//! Eingabe handelt als Bedienerin ([`Caller::Operator`]) über alle Jobs der
//! Sitzung. Modelle erreichen Jobs ausschließlich über `job.*` mit
//! Besitzprüfung. Die Verwaltung liegt als `Arc<JobManager>` nur in der
//! Slash-`ServiceMap` der TUI-Montage; sonst meldet die Operation
//! [`OpError::NotAvailable`].
//!
//! # Nebenläufigkeit
//! `stop` wartet höchstens die Gnadenfrist der Verwaltung plus die
//! SIGKILL-Wartezeit; alle anderen Unterbefehle lesen nur.

use std::sync::Arc;

use harw_job_runtime::WorkId;
use harw_macros::operation;
use harw_operations::operation::{RemoteEffect, RemoteInvocation, RemotePolicy, RemoteVerb};
use harw_operations::{FromRawArgs, OpContext, OpError, OpOutput};
use harw_session_store::{JobListQuery, JobStore};
use harw_tool_job::logs::tail_of_file;
use harw_tool_job::model::{STDERR_LOG, STDOUT_LOG};
use harw_tool_job::{
    Caller, JobId, JobManager, JobMeta, JobSignal, JobState, JobStatus, format_duration,
};

/// Vorgabe für `/jobs logs <id>` ohne Zeilenzahl.
const DEFAULT_LOG_LINES: usize = 40;
/// Höchstzahl Zeilen je Stream für `/jobs logs`.
const MAX_LOG_LINES: usize = 400;
/// Meldung ohne Job-Verwaltung.
const NOT_AVAILABLE: &str = "Hintergrund-Jobs gibt es nur in der interaktiven TUI-Sitzung";

/// Remote-Allowlist von `/jobs` (Vertrag K-W3a, Abschnitt 7): list/ls/show
/// lesend, `stop <id> …` als Session-Steuerung. `logs`, `work`, `wait` und
/// `permits` bleiben der TUI vorbehalten (fail-closed).
pub const REMOTE: RemotePolicy = RemotePolicy {
    path: "/jobs",
    verbs: &[
        RemoteVerb::read(&["-"]),
        RemoteVerb::read(&["list", "-"]),
        RemoteVerb::read(&["ls", "-"]),
        RemoteVerb::read(&["show", "*"]),
        RemoteVerb::steer(&["stop", "*"], RemoteEffect::Applied),
    ],
    denied_tokens: &[],
};

/// Stabiler Maschinenwert des Zustands, unabhängig von der deutschen
/// Anzeige ([`state_label`]): `queued|running|suspended|succeeded|failed|
/// stopped|detached|unknown`. Ein noch eingefrorener Job ist immer
/// `suspended` ([`JobMeta::is_suspended`]).
#[must_use]
pub fn state_code(meta: &JobMeta) -> &'static str {
    if meta.is_suspended() {
        return "suspended";
    }
    match meta.state {
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Suspended => "suspended",
        JobState::Succeeded => "succeeded",
        JobState::Failed => "failed",
        JobState::Stopped => "stopped",
        JobState::Detached => "detached",
        JobState::Unknown => "unknown",
    }
}

/// Argument-Container für `/jobs`: rohe Tokens.
#[derive(Debug, Default, serde::Deserialize)]
pub struct JobsArgs {
    /// Alle Tokens nach `/jobs`.
    #[serde(default)]
    pub tokens: Vec<String>,
}

impl FromRawArgs for JobsArgs {
    fn from_raw_args(tokens: &[String]) -> Result<Self, OpError> {
        Ok(Self {
            tokens: tokens.to_vec(),
        })
    }
}

/// Kurzform des Zustands für Listen und das Agenten-Panel.
#[must_use]
pub fn state_label(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "wartet",
        JobState::Running => "läuft",
        // PL-100 WP 3.5: eingefroren (`job.suspend`), lebt weiter.
        JobState::Suspended => "angehalten",
        JobState::Succeeded => "fertig",
        JobState::Failed => "fehlgeschlagen",
        JobState::Stopped => "gestoppt",
        JobState::Detached => "abgelöst",
        JobState::Unknown => "unbekannt",
    }
}

/// Kurzform des Zustands eines Jobs für Listen: wie [`state_label`], aber
/// ein noch eingefrorener Job heißt immer „angehalten“ — auch ein
/// abgelöster aus einer früheren Sitzung, dessen cgroup eingefroren blieb
/// ([`JobMeta::is_suspended`]; PL-100 WP 3.5, THREAT-MODEL B13: ein Freeze
/// bleibt sichtbar).
#[must_use]
pub fn meta_state_label(meta: &JobMeta) -> &'static str {
    if meta.is_suspended() {
        state_label(JobState::Suspended)
    } else {
        state_label(meta.state)
    }
}

/// Erkannter Fortschritt als kurzer Text (`ninja 120/900 13%`), sonst `—`.
#[must_use]
pub fn progress_label(status: &JobStatus) -> String {
    status
        .meta
        .progress
        .as_ref()
        .map_or_else(|| "—".to_owned(), harw_tool_job::ProgressSnapshot::render)
}

/// Laufzeit als kurzer Text (`1m15s`), `—` ohne Start.
#[must_use]
pub fn runtime_label(status: &JobStatus) -> String {
    status
        .runtime_secs
        .map_or_else(|| "—".to_owned(), format_duration)
}

/// Eine Listenzeile: `job-… · läuft · 1m15s · ninja 120/900 · Name`.
#[must_use]
pub fn job_line(status: &JobStatus) -> String {
    let phase = match status.meta.suspension_phase() {
        Some(harw_tool_job::SuspendPhase::Intent) => " · ungeklärt (intent)",
        Some(harw_tool_job::SuspendPhase::Applied) => " · angefordert (applied)",
        None => "",
    };
    format!(
        "{} · {}{phase} · {} · {} · {}",
        status.meta.job_id,
        meta_state_label(&status.meta),
        runtime_label(status),
        progress_label(status),
        status.meta.name
    )
}

/// Führt `/jobs` aus (siehe Moduldoku).
///
/// # Fehler
/// - [`OpError::NotAvailable`] ohne Job-Verwaltung.
/// - [`OpError::InvalidArguments`] bei unbekanntem Unterbefehl, fehlender
///   bzw. ungültiger Kennung oder ungültigem Signal.
/// - [`OpError::Execution`] für einen unbekannten Job.
#[operation(
    name = "jobs",
    summary = "Hintergrund-Jobs der Sitzung: list, show <id>, stop <id> [signal], logs <id> [n].",
    domain = "execution",
    permission = "operator",
    command(path = "/jobs", visibility = "tui_only", busy = "immediate")
)]
async fn jobs(ctx: &OpContext, args: JobsArgs) -> Result<OpOutput, OpError> {
    let tokens = args.tokens;
    // Durable Arbeitsaufträge und Permits brauchen keine Prozess-Verwaltung.
    match tokens.first().map(String::as_str) {
        Some("work") => return work_text(ctx),
        Some("wait") => return wait_text(ctx, &tokens).await,
        Some("permits" | "limits") => return permits_text(ctx, &tokens[1..]),
        _ => {}
    }
    let manager = ctx
        .service::<Arc<JobManager>>()
        .ok_or_else(|| OpError::NotAvailable(NOT_AVAILABLE.to_owned()))?;
    match tokens.first().map(String::as_str) {
        None | Some("list" | "ls") => Ok(OpOutput {
            text: list_text(manager),
            data: Some(list_data(manager)),
        }),
        Some("show") => {
            let id = job_id_arg(&tokens, "show")?;
            let status = status_of(manager, &id)?;
            let text = if ctx.service::<RemoteInvocation>().is_some() {
                show_text_remote(&status)
            } else {
                show_text(&status)
            };
            Ok(OpOutput {
                text,
                data: Some(show_data(&status)),
            })
        }
        Some("stop") => {
            let id = job_id_arg(&tokens, "stop")?;
            let signal = match tokens.get(2) {
                None => JobSignal::Term,
                Some(raw) => JobSignal::parse(raw).ok_or_else(|| {
                    OpError::InvalidArguments(format!(
                        "unbekanntes Signal `{raw}` (TERM, INT, HUP oder KILL)"
                    ))
                })?,
            };
            let status = manager
                .stop(&id, Caller::Operator, signal)
                .await
                .map_err(|error| OpError::Execution(error.to_string()))?;
            tracing::info!(job_id = %id, signal = signal.name(), "ops.jobs.stop");
            Ok(OpOutput {
                text: format!(
                    "{} an Job {id} gesendet: {}",
                    signal.name(),
                    job_line(&status)
                ),
                data: Some(serde_json::json!({
                    "action": "stop",
                    "id": id.to_string(),
                    "signal": signal.name(),
                    "state": state_code(&status.meta),
                })),
            })
        }
        Some("logs" | "log") => {
            let id = job_id_arg(&tokens, "logs")?;
            let lines = match tokens.get(2) {
                None => DEFAULT_LOG_LINES,
                Some(raw) => raw
                    .parse::<usize>()
                    .ok()
                    .filter(|lines| *lines > 0)
                    .ok_or_else(|| {
                        OpError::InvalidArguments(format!("ungültige Zeilenzahl `{raw}`"))
                    })?
                    .min(MAX_LOG_LINES),
            };
            let status = status_of(manager, &id)?;
            Ok(OpOutput::from(logs_text(&status, lines)))
        }
        Some(other) => Err(OpError::InvalidArguments(format!(
            "unbekannter Unterbefehl `{other}` — /jobs [list|show <id>|stop <id> [signal]|logs <id> [n]|work|wait <id> [s]|permits [lane] [n]]"
        ))),
    }
}

/// Obergrenze der Wartezeit von `/jobs wait` (Sekunden).
const MAX_WAIT_SECS: u64 = 300;
/// Vorgabe der Wartezeit von `/jobs wait` (Sekunden).
const DEFAULT_WAIT_SECS: u64 = 30;

fn job_store(ctx: &OpContext) -> Result<&Arc<JobStore>, OpError> {
    ctx.service::<Arc<JobStore>>()
        .ok_or_else(|| OpError::NotAvailable("durable job store is not configured".to_owned()))
}

/// `/jobs work`: die sichtbaren durablen Jobs, eine Zeile je Job
/// (siehe [`crate::ps::work_row`]).
fn work_text(ctx: &OpContext) -> Result<OpOutput, OpError> {
    let store = job_store(ctx)?;
    let records = crate::job_tenant::list_visible_jobs(ctx, store, JobListQuery::default())
        .map_err(|error| OpError::Execution(format!("could not list durable jobs: {error}")))?;
    if records.is_empty() {
        return Ok(OpOutput::from("No durable jobs.".to_owned()));
    }
    Ok(OpOutput::from(
        records
            .iter()
            .map(crate::ps::work_row)
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

/// `/jobs wait <id> [s]`: pollt den Store, bis die Disposition endgültig ist
/// oder die Wartezeit abläuft.
async fn wait_text(ctx: &OpContext, tokens: &[String]) -> Result<OpOutput, OpError> {
    let raw_id = tokens
        .get(1)
        .ok_or_else(|| OpError::InvalidArguments("/jobs wait <job-id> [sekunden]".to_owned()))?;
    let secs = match tokens.get(2) {
        None => DEFAULT_WAIT_SECS,
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|secs| *secs > 0)
            .ok_or_else(|| OpError::InvalidArguments(format!("ungültige Wartezeit `{raw}`")))?
            .min(MAX_WAIT_SECS),
    };
    let store = job_store(ctx)?;
    let work_id = WorkId::from_str(raw_id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let record = crate::job_tenant::get_visible_job(ctx, store, &work_id)
            .map_err(|error| OpError::Execution(format!("job `{raw_id}`: {error}")))?;
        if record.disposition().is_final() || std::time::Instant::now() >= deadline {
            return Ok(OpOutput::from(crate::ps::work_row(&record)));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// `/jobs permits [lane] [n]`.
fn permits_text(ctx: &OpContext, args: &[String]) -> Result<OpOutput, OpError> {
    let principal = crate::plan::require_principal(ctx)?;
    if principal.kind() != harw_types::PrincipalKind::Human
        || principal.tier() < harw_types::PermissionTier::Operator
        || !matches!(
            principal.surface(),
            harw_types::IngressSurface::Tui | harw_types::IngressSurface::Cli
        )
        || ctx.service::<RemoteInvocation>().is_some()
    {
        return Err(OpError::NotAvailable(
            "Nur lokale Bediener dürfen die Job-Limits verwalten.".into(),
        ));
    }
    if !matches!(args.len(), 0 | 2) {
        return Err(OpError::InvalidArguments(
            "/jobs permits [<lane> <n>]".into(),
        ));
    }
    let manager = ctx.service::<Arc<JobManager>>();
    let store = ctx.service::<Arc<JobStore>>();
    if manager.is_none() && store.is_none() {
        return Err(OpError::NotAvailable(NOT_AVAILABLE.to_owned()));
    }
    if let Some(lane) = args.first() {
        let raw = args.get(1).ok_or_else(|| {
            OpError::InvalidArguments("/jobs permits <lane> <n> (n >= 1)".to_owned())
        })?;
        let wanted = raw
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| OpError::InvalidArguments(format!("ungültiges Limit `{raw}` (>= 1)")))?;
        if lane == "process" {
            let manager = manager.ok_or_else(|| OpError::NotAvailable(NOT_AVAILABLE.to_owned()))?;
            let applied = manager.set_max_running(wanted);
            return Ok(OpOutput::from(format!(
                "process: Limit {applied} (sofort wirksam; laufende Jobs bleiben)"
            )));
        }
        let store = store.ok_or_else(|| {
            OpError::NotAvailable("durable job store is not configured".to_owned())
        })?;
        let applied = harw_job_runtime::lanes::write_limit(store.root(), lane, wanted)
            .map_err(|error| OpError::InvalidArguments(error.to_string()))?;
        return Ok(OpOutput {
            text: format!(
                "{lane} hat jetzt profilweit ein Limit von {applied}. Laufende Jobs bleiben aktiv."
            ),
            data: Some(serde_json::json!({"lane":lane,"limit":applied})),
        });
    }
    let mut lines = Vec::new();
    let mut profile = None;
    if let Some(store) = store {
        let published = harw_job_runtime::lanes::profile::read_status_checked(store.root())
            .map_err(|error| OpError::Execution(error.to_string()))?;
        let overrides = harw_job_runtime::lanes::profile::read_limits_checked(store.root())
            .map_err(|error| OpError::Execution(error.to_string()))?;
        if published.is_empty() {
            lines.push("work_driver, memory: kein laufender Job-Worker gemeldet".to_owned());
            for (lane, wanted) in &overrides {
                lines.push(format!("{lane} hat ein konfiguriertes Limit von {wanted}."));
            }
        }
        for status in &published {
            let pending = overrides
                .get(&status.lane)
                .filter(|wanted| **wanted != status.limit)
                .map_or(String::new(), |wanted| format!(" (angefordert {wanted})"));
            let draining = if status.in_use > status.limit {
                " (keine neuen Starts bis Plätze frei sind)"
            } else {
                ""
            };
            lines.push(format!(
                "{}: Limit {}{pending}, belegt {}, frei {}{draining}",
                status.lane, status.limit, status.in_use, status.available
            ));
        }
        profile = Some(serde_json::json!({"lanes":published,"overrides":overrides}));
    }
    if let Some(manager) = manager {
        lines.push(format!(
            "process: Limit {}, belegt {}",
            manager.max_running(),
            manager.running_count()
        ));
    }
    Ok(OpOutput {
        text: lines.join("\n"),
        data: profile,
    })
}

fn job_id_arg(tokens: &[String], sub: &str) -> Result<JobId, OpError> {
    let raw = tokens
        .get(1)
        .ok_or_else(|| OpError::InvalidArguments(format!("/jobs {sub} <job-id>")))?;
    JobId::parse(raw)
        .ok_or_else(|| OpError::InvalidArguments(format!("ungültige Job-Kennung `{raw}`")))
}

fn status_of(manager: &JobManager, id: &JobId) -> Result<JobStatus, OpError> {
    manager
        .status(id, Caller::Operator)
        .map_err(|error| OpError::Execution(error.to_string()))
}

fn list_text(manager: &JobManager) -> String {
    let jobs = manager.list(Caller::Operator);
    if jobs.is_empty() {
        return "Keine Jobs. Agenten starten lang laufende Prozesse mit job.start.".to_owned();
    }
    let running = jobs
        .iter()
        .filter(|status| !status.meta.state.is_terminal())
        .count();
    let mut text = format!("Jobs: {} ({running} aktiv)", jobs.len());
    for status in &jobs {
        text.push_str("\n  ");
        text.push_str(&job_line(status));
    }
    text.push_str("\n/jobs show <id> · /jobs logs <id> · /jobs stop <id>");
    text
}

/// `progress_label` als JSON: `null` statt `—`.
fn progress_value(status: &JobStatus) -> serde_json::Value {
    if status.meta.progress.is_some() {
        serde_json::Value::String(progress_label(status))
    } else {
        serde_json::Value::Null
    }
}

/// Strukturierte Liste (`data` von list/ls/bare).
fn list_data(manager: &JobManager) -> serde_json::Value {
    let jobs = manager.list(Caller::Operator);
    let active = jobs
        .iter()
        .filter(|status| !status.meta.state.is_terminal())
        .count();
    let rows: Vec<serde_json::Value> = jobs
        .iter()
        .map(|status| {
            serde_json::json!({
                "id": status.meta.job_id.to_string(),
                "name": status.meta.name,
                "state": state_code(&status.meta),
                "state_label": meta_state_label(&status.meta),
                "suspend_phase": status.meta.suspension_phase(),
                "runtime_secs": status.runtime_secs,
                "progress": progress_value(status),
                "terminal": status.meta.state.is_terminal(),
            })
        })
        .collect();
    serde_json::json!({ "jobs": rows, "active": active })
}

/// Strukturierte Detailansicht (`data` von show): ohne Befehl, PID, Logpfad
/// und Ausgabezeilen. Die Phase stammt aus dem Jobvermerk. Selbst `applied`
/// belegt nur den früheren Schreibzugriff. Für das aktuelle Freeze-Bit,
/// den Kernelzustand und den Warden-Marker fehlen hier unabhängige Messwerte.
fn show_data(status: &JobStatus) -> serde_json::Value {
    let meta = &status.meta;
    serde_json::json!({
        "job": {
            "id": meta.job_id.to_string(),
            "name": meta.name,
            "state": state_code(meta),
            "state_label": meta_state_label(meta),
            "suspend_phase": meta.suspension_phase(),
            "freeze_requested": null,
            "kernel_frozen": null,
            "containment_held": null,
            "runtime_secs": status.runtime_secs,
            "progress": progress_value(status),
            "exit_code": meta.exit_code,
            "location": if meta.executed_on_host { "host" } else { "sandbox" },
        }
    })
}

/// Zeile der Detailansicht für ein ungeklärtes Anhalten
/// ([`JobMeta::is_suspension_unresolved`], PL-100 WP 3.5): harw kann nicht
/// belegen, dass ein Freeze der cgroup sein eigener ist.
const UNRESOLVED_SUSPENSION: &str = "Anhalten ungeklärt: nur die Absicht ist vermerkt; \
     job.resume lehnt ab. Von Hand klären: job.stop (beendet ohne Auftauen) oder \
     job.suspend erneut senden, nur solange die cgroup nicht eingefroren ist";

fn show_text(status: &JobStatus) -> String {
    show_text_with(status, false)
}

/// Gekürzter Text für Remote-Aufrufe: ohne `Befehl:`, PID, Logpfad und
/// Ausgabe-Ende.
fn show_text_remote(status: &JobStatus) -> String {
    show_text_with(status, true)
}

fn show_text_with(status: &JobStatus, remote: bool) -> String {
    let meta = &status.meta;
    let mut lines = vec![
        format!("Job {} „{}“", meta.job_id, meta.name),
        format!(
            "Zustand: {}{} · Laufzeit: {}{}",
            meta_state_label(meta),
            // Ein abgelöster, noch eingefrorener Job nennt beides.
            if meta.state == JobState::Detached && meta.is_suspended() {
                " (abgelöst)"
            } else {
                ""
            },
            runtime_label(status),
            meta.exit_code
                .map(|code| format!(" · Exit-Code {code}"))
                .unwrap_or_default()
        ),
    ];
    let location = if meta.executed_on_host {
        "Host"
    } else {
        "Sandbox"
    };
    if remote {
        lines.push(format!("Ort: {location}"));
    } else {
        lines.push(format!("Befehl: {}", meta.command));
        lines.push(format!(
            "Ort: {location} · PID: {}",
            meta.pid
                .map_or_else(|| "—".to_owned(), |pid| pid.to_string())
        ));
    }
    lines.push(format!("Besitzer: {}", meta.owner.session));
    lines.push(format!(
        "Fortschritt: {} · {} Warnungen · {} Fehler · {} Zeilen",
        progress_label(status),
        meta.warnings,
        meta.errors,
        status.stdout_lines + status.stderr_lines
    ));
    if !remote {
        lines.push(format!("Logs: {}", status.log_dir.display()));
    }
    if let Some(phase) = meta.suspension_phase() {
        let note = match phase {
            harw_tool_job::SuspendPhase::Intent => UNRESOLVED_SUSPENSION,
            harw_tool_job::SuspendPhase::Applied => {
                "harw hat das Anhalten angefordert. Ein Warden-Hold kann job.resume blockieren."
            }
        };
        lines.push(note.to_owned());
        lines.push("Aktueller Kernelzustand und Warden-Hold sind hier ungeprüft.".to_owned());
    }
    if let Some(error) = meta.launch_error.as_ref().filter(|_| !remote) {
        lines.push(format!("Startfehler: {error}"));
    }
    if !remote && !status.last_lines.is_empty() {
        lines.push("Letzte Zeilen:".to_owned());
        lines.extend(status.last_lines.iter().map(|line| format!("  {line}")));
    }
    lines.join("\n")
}

fn logs_text(status: &JobStatus, lines: usize) -> String {
    let mut text = format!(
        "Logs von {} „{}“ ({})",
        status.meta.job_id,
        status.meta.name,
        status.log_dir.display()
    );
    for (label, file) in [("stdout", STDOUT_LOG), ("stderr", STDERR_LOG)] {
        let tail = tail_of_file(&status.log_dir.join(file), lines);
        text.push_str(&format!("\n── {label} (letzte {} Zeilen) ──", tail.len()));
        for line in tail {
            text.push('\n');
            text.push_str(&line);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
    use harw_operations::ServiceMap;
    use harw_tool_job::{JobOwner, NoopNotifier, PreparedJob, StartRequest};
    use harw_types::{SessionId, TenantId, TurnId, WorkspaceId};
    use std::time::Duration;

    fn op_context(
        dir: &std::path::Path,
        manager: Option<Arc<JobManager>>,
    ) -> TestResult<OpContext> {
        op_context_with_store(dir, manager, None)
    }

    fn op_context_with_store(
        dir: &std::path::Path,
        manager: Option<Arc<JobManager>>,
        store: Option<Arc<JobStore>>,
    ) -> TestResult<OpContext> {
        op_context_full(dir, manager, store, false)
    }

    /// Wie `op_context`, mit der Remote-Markierung im `ServiceMap`.
    fn remote_context(dir: &std::path::Path, manager: Arc<JobManager>) -> TestResult<OpContext> {
        op_context_full(dir, Some(manager), None, true)
    }

    fn op_context_full(
        dir: &std::path::Path,
        manager: Option<Arc<JobManager>>,
        store: Option<Arc<JobStore>>,
        remote: bool,
    ) -> TestResult<OpContext> {
        std::fs::create_dir_all(dir.join("ws")).map_err(ctx("workspace"))?;
        let registry = WorkspaceRegistry::build(
            dir,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("t"),
                workspace: WorkspaceId::from_str("ws"),
                root: "ws".into(),
            }],
        )
        .map_err(ctx("registry"))?;
        let binding = registry
            .resolve(&TenantId::from_str("t"), &WorkspaceId::from_str("ws"))
            .map_err(ctx("resolve"))?;
        let mut services = ServiceMap::new();
        services.insert(harw_types::Principal::trusted_ingress(
            harw_types::PrincipalKind::Human,
            "uid:1000",
            harw_types::IngressSurface::Tui,
            harw_types::PermissionTier::Operator,
        ));
        if let Some(manager) = manager {
            services.insert(manager);
        }
        if let Some(store) = store {
            services.insert(store);
        }
        if remote {
            use harw_operations::operation::RemoteGrant;
            static VERB: RemoteVerb = RemoteVerb::read(&["show", "*"]);
            services.insert(RemoteInvocation {
                grant: RemoteGrant {
                    observe: true,
                    steer: false,
                    control: false,
                    tier: harw_operations::PermissionTier::Observer,
                },
                verb: &VERB,
            });
        }
        Ok(OpContext::new(
            SessionId::new(),
            TurnId::new(),
            SandboxSpec::from_resolved(binding, PermissionSet::empty()),
            services,
        ))
    }

    fn sleeper() -> PreparedJob {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("echo hallo; sleep 30")
            .stdin(std::process::Stdio::null())
            .process_group(0)
            .kill_on_drop(false);
        PreparedJob {
            command,
            executed_on_host: true,
            env_cleared: false,
        }
    }

    async fn run(op_ctx: &OpContext, tokens: &[&str]) -> Result<OpOutput, OpError> {
        jobs(
            op_ctx,
            JobsArgs {
                tokens: toks(tokens),
            },
        )
        .await
    }

    /// PL-100 WP 3.5: der angehaltene Zustand hat eine eigene Kurzform, die
    /// sich von allen anderen unterscheidet (die TUI bildet Kurzformen in
    /// Tests auf den Zustand zurück).
    #[test]
    fn state_labels_are_distinct_and_name_suspended() -> TestResult {
        assert_eq!(state_label(JobState::Suspended), "angehalten");
        let states = [
            JobState::Queued,
            JobState::Running,
            JobState::Suspended,
            JobState::Succeeded,
            JobState::Failed,
            JobState::Stopped,
            JobState::Detached,
            JobState::Unknown,
        ];
        let labels: std::collections::BTreeSet<&str> =
            states.into_iter().map(state_label).collect();
        assert_eq!(labels.len(), states.len(), "{labels:?}");
        Ok(())
    }

    /// PL-100 WP 3.5 (THREAT-MODEL B13): ein abgelöster Job, dessen cgroup
    /// noch eingefroren ist (`detached` mit `suspended_at`), heißt in Liste
    /// und Detailansicht „angehalten“; ohne Vermerk bleibt er „abgelöst“,
    /// ein beendeter Job mit altem Vermerk zeigt seinen Endzustand.
    #[test]
    fn frozen_detached_job_is_labelled_suspended() -> TestResult {
        let status = |state: &str, suspended_at: Option<&str>| -> TestResult<JobStatus> {
            let mut meta = serde_json::json!({
                "version": 2,
                "job_id": "job-1",
                "name": "schlaf",
                "command": "sleep 30",
                "state": state,
                "harw_instance": "harw-t",
                "owner": {"session": "uia"},
                "created_at": "2026-01-01T00:00:00Z",
                "notify_every_secs": 60,
            });
            if let (Some(fields), Some(at)) = (meta.as_object_mut(), suspended_at) {
                fields.insert("suspended_at".to_owned(), serde_json::json!(at));
            }
            Ok(JobStatus {
                meta: serde_json::from_value(meta).map_err(ctx("meta.json"))?,
                runtime_secs: Some(3),
                stdout_lines: 0,
                stderr_lines: 0,
                last_lines: Vec::new(),
                log_dir: std::path::PathBuf::from("/nonexistent/harw-job-test"),
            })
        };
        let frozen_at = Some("2026-01-01T00:00:03Z");

        let frozen = status("detached", frozen_at)?;
        assert_eq!(meta_state_label(&frozen.meta), "angehalten");
        let line = job_line(&frozen);
        assert!(line.contains(" · angehalten · "), "{line}");
        let show = show_text(&frozen);
        assert!(show.contains("Zustand: angehalten (abgelöst)"), "{show}");

        let suspended = status("suspended", frozen_at)?;
        assert_eq!(meta_state_label(&suspended.meta), "angehalten");
        let suspended_show = show_text(&suspended);
        assert!(suspended_show.contains("Zustand: angehalten ·"));
        // Ohne vermerkte Phase ist das Anhalten ungeklärt (fail closed), auch
        // bei einem abgelösten Job. Die Phase belegt keine aktuelle Wirkung.
        assert!(
            suspended_show.contains(UNRESOLVED_SUSPENSION),
            "{suspended_show}"
        );
        assert!(show.contains(UNRESOLVED_SUSPENSION), "{show}");
        let mut applied = status("suspended", frozen_at)?;
        applied.meta.suspend_phase = Some(harw_tool_job::SuspendPhase::Applied);
        let mut reloaded = status("detached", frozen_at)?;
        reloaded.meta.suspend_phase = Some(harw_tool_job::SuspendPhase::Applied);
        for (job, phase) in [
            (&frozen, "intent"),
            (&applied, "applied"),
            (&reloaded, "applied"),
        ] {
            let data = show_data(job);
            assert_eq!(data["job"]["state"], "suspended");
            assert_eq!(data["job"]["suspend_phase"], phase);
            assert!(job_line(job).contains(&format!("({phase})")));
            assert!(data["job"]["progress"].is_null());
            assert_eq!(progress_label(job), "—");
            for field in ["freeze_requested", "kernel_frozen", "containment_held"] {
                assert_eq!(data["job"].get(field), Some(&serde_json::Value::Null));
            }
            let remote = show_text_remote(job);
            assert!(!remote.contains(&job.meta.command));
            assert!(!data.to_string().contains(&job.meta.command));
            for text in [show_text(job), remote] {
                assert!(text.contains("Warden-Hold sind hier ungeprüft"), "{text}");
                assert_eq!(text.contains(UNRESOLVED_SUSPENSION), phase == "intent");
                assert_eq!(text.contains("kann job.resume"), phase == "applied");
            }
        }

        let detached = status("detached", None)?;
        assert_eq!(meta_state_label(&detached.meta), "abgelöst");
        let mut stopped = status("stopped", frozen_at)?;
        stopped.meta.suspend_phase = Some(harw_tool_job::SuspendPhase::Applied);
        assert_eq!(meta_state_label(&stopped.meta), "gestoppt");
        for job in [&detached, &stopped] {
            let data = show_data(job);
            assert_eq!(
                data["job"].get("suspend_phase"),
                Some(&serde_json::Value::Null)
            );
            assert!(!show_text_remote(job).contains("Warden-Hold"));
            assert!(!job_line(job).contains("(applied)"));
            assert!(!job_line(job).contains("(intent)"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn jobs_without_manager_is_not_available() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let op_ctx = op_context(dir.path(), None)?;
        assert!(matches!(
            run(&op_ctx, &[]).await,
            Err(OpError::NotAvailable(_))
        ));
        Ok(())
    }

    /// Plan R9, Teil F: `/jobs` listet, zeigt, liest Logs und stoppt einen
    /// echten Job als Bedienerin (fremder Besitzer).
    #[tokio::test]
    async fn jobs_list_show_logs_and_stop() -> TestResult {
        harw_command::install_host_default(
            &std::env::temp_dir().join(format!("harw-ops-command-jobs-{}", std::process::id())),
        );
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let manager = JobManager::new(
            harw_tool_job::JobManagerConfig::new(dir.path().join("state")),
            Arc::new(NoopNotifier),
        )
        .map_err(ctx("manager"))?;
        let op_ctx = op_context(dir.path(), Some(Arc::clone(&manager)))?;
        assert!(
            run(&op_ctx, &[])
                .await
                .map_err(ctx("leer"))?
                .text
                .contains("Keine Jobs")
        );

        let status = manager
            .start(
                StartRequest {
                    name: "schlaf".to_owned(),
                    command: "echo hallo; sleep 30".to_owned(),
                    cwd: None,
                    env_keys: Vec::new(),
                    notify_every: Duration::ZERO,
                    owner: JobOwner::new("some-agent", Vec::new()),
                },
                sleeper(),
            )
            .await
            .map_err(ctx("start"))?;
        let id = status.meta.job_id.to_string();

        let list = run(&op_ctx, &["list"]).await.map_err(ctx("list"))?;
        assert!(list.text.contains(&id), "{}", list.text);
        assert!(list.text.contains("läuft"), "{}", list.text);
        let show = run(&op_ctx, &["show", &id]).await.map_err(ctx("show"))?;
        assert!(show.text.contains("Besitzer: some-agent"), "{}", show.text);

        // Die Ausgabe erscheint im Log.
        let mut seen = false;
        for _ in 0..50 {
            let logs = run(&op_ctx, &["logs", &id, "5"])
                .await
                .map_err(ctx("logs"))?;
            if logs.text.contains("hallo") {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(seen, "stdout erscheint in /jobs logs");

        let stopped = run(&op_ctx, &["stop", &id, "KILL"])
            .await
            .map_err(ctx("stop"))?;
        assert!(stopped.text.contains("SIGKILL"), "{}", stopped.text);
        let after = manager
            .status(&status.meta.job_id, Caller::Operator)
            .map_err(ctx("status"))?;
        assert!(after.meta.state.is_terminal(), "{:?}", after.meta.state);
        assert_eq!(manager.running_count(), 0);

        assert!(matches!(
            run(&op_ctx, &["stop", &id, "USR1"]).await,
            Err(OpError::InvalidArguments(_))
        ));
        assert!(matches!(
            run(&op_ctx, &["show", "job-unbekannt"]).await,
            Err(OpError::Execution(_))
        ));
        assert!(matches!(
            run(&op_ctx, &["frobnicate"]).await,
            Err(OpError::InvalidArguments(_))
        ));
        Ok(())
    }

    // -- durable Jobs: Art/Frist/Zustand/Grund, wait, permits ----------------

    fn memory_job(store: &JobStore, deadline: u64) -> TestResult<harw_job_runtime::WorkId> {
        let scope = harw_job_runtime::JobScope::new(
            TenantId::from_str("t"),
            WorkspaceId::from_str("ws"),
            harw_types::ApprovalActor::Operator {
                id: "tester".to_owned(),
            },
        );
        let spec = crate::memory_job::MemoryMaintenanceSpec::new(
            crate::memory_job::MemoryMaintenanceOp::Sweep,
            deadline,
        );
        crate::memory_job::admit_memory_maintenance(store, scope, &spec).map_err(ctx("admit"))
    }

    #[tokio::test]
    async fn work_rows_show_kind_deadline_state_and_a_timed_out_end() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = Arc::new(JobStore::new(&dir.path().join("jobs")));
        let id = memory_job(&store, 45)?;
        let op_ctx = op_context_with_store(dir.path(), None, Some(Arc::clone(&store)))?;
        let ready = run(&op_ctx, &["work"]).await.map_err(ctx("work"))?;
        assert!(
            ready.text.contains("\tkind memory_maintenance"),
            "{}",
            ready.text
        );
        assert!(ready.text.contains("\tdeadline 45s"), "{}", ready.text);
        assert!(ready.text.contains("\tReady\t"), "{}", ready.text);
        assert!(ready.text.contains("end -"), "{}", ready.text);

        let claim = store
            .claim(
                &id,
                &harw_session_store::ClaimRequest {
                    worker_id: "w".to_owned(),
                    lease_ttl: jiff::SignedDuration::from_secs(60),
                    now: jiff::Timestamp::now(),
                },
            )
            .map_err(ctx("claim"))?;
        store
            .complete(
                &id,
                &harw_session_store::CompleteRequest {
                    token: claim.token,
                    completed_at: jiff::Timestamp::now(),
                    outcome: harw_job_runtime::JobOutcome::timed_out("phase 'x'"),
                },
            )
            .map_err(ctx("complete"))?;
        let done = run(&op_ctx, &["wait", id.as_str(), "5"])
            .await
            .map_err(ctx("wait"))?;
        assert!(done.text.contains("\tFailed\t"), "{}", done.text);
        assert!(done.text.contains("end timed_out"), "{}", done.text);
        assert!(
            done.text.contains("reason timed_out: phase 'x'"),
            "{}",
            done.text
        );
        Ok(())
    }

    #[tokio::test]
    async fn wait_returns_the_current_row_when_the_time_is_up() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = Arc::new(JobStore::new(&dir.path().join("jobs")));
        let id = memory_job(&store, 30)?;
        let op_ctx = op_context_with_store(dir.path(), None, Some(store))?;
        let out = run(&op_ctx, &["wait", id.as_str(), "1"])
            .await
            .map_err(ctx("wait"))?;
        assert!(out.text.contains("\tReady\t"), "{}", out.text);
        assert!(matches!(
            run(&op_ctx, &["wait", id.as_str(), "0"]).await,
            Err(OpError::InvalidArguments(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn permits_show_set_and_validate_lanes_and_the_process_cap() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = Arc::new(JobStore::new(&dir.path().join("jobs")));
        let manager = JobManager::new(
            harw_tool_job::JobManagerConfig {
                max_running_jobs: 4,
                ..harw_tool_job::JobManagerConfig::new(dir.path().join("state"))
            },
            Arc::new(NoopNotifier),
        )
        .map_err(ctx("manager"))?;
        let op_ctx = op_context_with_store(
            dir.path(),
            Some(Arc::clone(&manager)),
            Some(Arc::clone(&store)),
        )?;

        let remote = op_context_full(
            dir.path(),
            Some(Arc::clone(&manager)),
            Some(Arc::clone(&store)),
            true,
        )?;
        for args in [
            &["permits"][..],
            &["permits", "process", "9"][..],
            &["permits", "memory", "9"][..],
        ] {
            assert!(matches!(
                run(&remote, args).await,
                Err(OpError::NotAvailable(_))
            ));
        }
        assert_eq!(manager.max_running(), 4);
        assert!(!store.root().join("lane-limits.json").exists());
        let shown = run(&op_ctx, &["permits"]).await.map_err(ctx("permits"))?;
        assert!(
            shown.text.contains("kein laufender Job-Worker"),
            "{}",
            shown.text
        );
        assert!(
            shown.text.contains("process: Limit 4, belegt 0"),
            "{}",
            shown.text
        );

        // A worker publishes its status; an override is shown as requested.
        let lanes = harw_job_runtime::JobLanes::new(2, 1);
        lanes.publish_status(store.root()).map_err(ctx("publish"))?;
        run(&op_ctx, &["permits", "memory", "3"])
            .await
            .map_err(ctx("set"))?;
        let shown = run(&op_ctx, &["permits"]).await.map_err(ctx("permits"))?;
        assert!(
            shown
                .text
                .contains("work_driver: Limit 2, belegt 0, frei 2"),
            "{}",
            shown.text
        );
        assert!(
            shown.text.contains("memory: Limit 1 (angefordert 3)"),
            "{}",
            shown.text
        );
        assert_eq!(lanes.apply_overrides(store.root()), vec!["memory"]);

        run(&op_ctx, &["permits", "process", "7"])
            .await
            .map_err(ctx("process"))?;
        assert_eq!(manager.max_running(), 7);
        for bad in [
            &["permits", "nope", "2"][..],
            &["permits", "memory", "0"][..],
            &["permits", "memory"][..],
            &["permits", "memory", "x"][..],
        ] {
            assert!(
                matches!(run(&op_ctx, bad).await, Err(OpError::InvalidArguments(_))),
                "{bad:?}"
            );
        }
        Ok(())
    }

    // -- Remote-Fläche (Vertrag K-W3a, Abschnitt 7) --------------------------

    const STATES: [&str; 8] = [
        "queued",
        "running",
        "suspended",
        "succeeded",
        "failed",
        "stopped",
        "detached",
        "unknown",
    ];

    async fn marker_job(manager: &Arc<JobManager>) -> TestResult<JobStatus> {
        manager
            .start(
                StartRequest {
                    name: "marker".to_owned(),
                    command: "echo fake-SECRET-marker; sleep 30".to_owned(),
                    cwd: None,
                    env_keys: Vec::new(),
                    notify_every: Duration::ZERO,
                    owner: JobOwner::new("some-agent", Vec::new()),
                },
                sleeper(),
            )
            .await
            .map_err(ctx("start"))
    }

    fn new_manager(dir: &std::path::Path) -> TestResult<Arc<JobManager>> {
        harw_command::install_host_default(
            &std::env::temp_dir().join(format!("harw-ops-command-jobs-{}", std::process::id())),
        );
        JobManager::new(
            harw_tool_job::JobManagerConfig::new(dir.join("state")),
            Arc::new(NoopNotifier),
        )
        .map_err(ctx("manager"))
    }

    #[tokio::test]
    async fn list_data_matches_text() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let manager = new_manager(dir.path())?;
        let op_ctx = op_context(dir.path(), Some(Arc::clone(&manager)))?;
        let empty = run(&op_ctx, &[]).await.map_err(ctx("leer"))?;
        assert_eq!(
            empty.data,
            Some(serde_json::json!({ "jobs": [], "active": 0 }))
        );
        let status = marker_job(&manager).await?;
        let out = run(&op_ctx, &["ls"]).await.map_err(ctx("ls"))?;
        let data = out.data.ok_or(TestError::Missing("data fehlt"))?;
        let rows = data["jobs"]
            .as_array()
            .ok_or(TestError::Missing("jobs fehlt"))?;
        let text_rows = out.text.lines().filter(|l| l.starts_with("  job-")).count();
        assert_eq!(rows.len(), text_rows, "{}", out.text);
        assert_eq!(data["active"], 1);
        let state = rows[0]["state"]
            .as_str()
            .ok_or(TestError::Missing("state"))?;
        assert!(STATES.contains(&state), "{state}");
        assert_eq!(rows[0]["id"], status.meta.job_id.to_string());
        assert_eq!(rows[0]["terminal"], false);
        assert_eq!(rows[0]["state_label"], "läuft");
        manager
            .stop(&status.meta.job_id, Caller::Operator, JobSignal::Kill)
            .await
            .map_err(ctx("stop"))?;
        Ok(())
    }

    #[tokio::test]
    async fn show_data_has_no_command_or_paths() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let manager = new_manager(dir.path())?;
        let op_ctx = op_context(dir.path(), Some(Arc::clone(&manager)))?;
        let status = marker_job(&manager).await?;
        let id = status.meta.job_id.to_string();
        let out = run(&op_ctx, &["show", &id]).await.map_err(ctx("show"))?;
        let data = out.data.ok_or(TestError::Missing("data fehlt"))?;
        assert!(!data.to_string().contains("fake-SECRET-marker"), "{data}");
        assert!(!data.to_string().contains("state/"), "{data}");
        assert_eq!(data["job"]["location"], "host");
        assert_eq!(data["job"]["id"], id);
        manager
            .stop(&status.meta.job_id, Caller::Operator, JobSignal::Kill)
            .await
            .map_err(ctx("stop"))?;
        Ok(())
    }

    #[tokio::test]
    async fn remote_show_text_hides_command() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let manager = new_manager(dir.path())?;
        let local = op_context(dir.path(), Some(Arc::clone(&manager)))?;
        let remote = remote_context(dir.path(), Arc::clone(&manager))?;
        let status = marker_job(&manager).await?;
        let id = status.meta.job_id.to_string();
        let tui = run(&local, &["show", &id]).await.map_err(ctx("tui"))?;
        assert!(tui.text.contains("fake-SECRET-marker"), "{}", tui.text);
        assert!(tui.text.contains("PID:"), "{}", tui.text);
        let phone = run(&remote, &["show", &id]).await.map_err(ctx("remote"))?;
        assert!(!phone.text.contains("fake-SECRET-marker"), "{}", phone.text);
        assert!(!phone.text.contains("PID"), "{}", phone.text);
        assert!(!phone.text.contains("Logs:"), "{}", phone.text);
        assert!(
            phone.text.contains("Besitzer: some-agent"),
            "{}",
            phone.text
        );
        manager
            .stop(&status.meta.job_id, Caller::Operator, JobSignal::Kill)
            .await
            .map_err(ctx("stop"))?;
        Ok(())
    }

    #[tokio::test]
    async fn stop_data_names_action_and_state() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let manager = new_manager(dir.path())?;
        let op_ctx = op_context(dir.path(), Some(Arc::clone(&manager)))?;
        let status = marker_job(&manager).await?;
        let id = status.meta.job_id.to_string();
        let out = run(&op_ctx, &["stop", &id, "KILL"])
            .await
            .map_err(ctx("stop"))?;
        let data = out.data.ok_or(TestError::Missing("data fehlt"))?;
        assert_eq!(data["action"], "stop");
        assert_eq!(data["id"], id);
        assert_eq!(data["signal"], "SIGKILL");
        assert!(STATES.contains(&data["state"].as_str().ok_or(TestError::Missing("state"))?));
        Ok(())
    }

    #[test]
    fn jobs_remote_policy_shape() {
        use harw_operations::operation::RemoteCap;
        assert_eq!(REMOTE.path, "/jobs");
        assert!(REMOTE.find_verb(&toks(&["logs", "x"])).is_none());
        assert!(REMOTE.find_verb(&toks(&["work"])).is_none());
        assert!(REMOTE.find_verb(&toks(&["wait", "x"])).is_none());
        assert!(
            REMOTE
                .find_verb(&toks(&["permits", "work_driver", "4"]))
                .is_none()
        );
        assert!(REMOTE.find_verb(&toks(&["list", "x"])).is_none());
        let bare = REMOTE.find_verb(&[]).map(|v| v.cap);
        assert_eq!(bare, Some(RemoteCap::Observe));
        let show = REMOTE.find_verb(&toks(&["show", "job-1"])).map(|v| v.cap);
        assert_eq!(show, Some(RemoteCap::Observe));
        let stop = REMOTE.find_verb(&toks(&["stop", "job-1"]));
        assert_eq!(stop.map(|v| v.cap), Some(RemoteCap::Steer));
        assert_eq!(stop.map(|v| v.stepup), Some(false));
    }
}
