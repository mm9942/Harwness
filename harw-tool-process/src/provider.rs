//! `ProcessToolProvider` — die Werkzeuge `process.list` und `process.kill`
//! über `harw_killer::api`.
//!
//! # Verantwortung
//! - `process.list` — Snapshot plus Auswahl über `harw_killer::api::preview`;
//!   liefert die getroffenen Prozesse als JSON (`pid`, `ppid`, `uid`, `name`,
//!   `command`, `argc`, `start_ticks`). Sendet **nie** ein Signal.
//! - `process.kill` — dieselbe Auswahl, dann `harw_killer::api::kill_own_until`:
//!   SIGKILL, Warten bis `timeout_secs`, zweites SIGKILL an Überlebende über
//!   denselben pidfd, Warten bis `kill_wait_secs`. Fremde Prozesse (anderer
//!   effektiver Benutzer) werden nur berichtet, nie über sudo beendet.
//!   Jeder angeforderte Selektor ohne Ziel steht mit Grund in `unhandled`. Ein
//!   Aufruf, nach dem kein Prozess beendet ist, ist ein Tool-Fehler, der den
//!   Bericht als JSON-Text enthält. `expected` (`pid` plus `start_ticks` aus
//!   `process.list`) ist Pflicht und begrenzt jeden Aufruf auf bereits
//!   gesehene Instanzen.
//!
//! # Abbruch
//! Vor jedem Signal prüft der Arbeits-Thread das Abbruch-Token des Kontexts und ob
//! das Future verworfen wurde; danach sendet er keines mehr. Nach einem
//! Nutzer-Stopp wartet der Turn-Loop kurz (1,5 s) auf das Ergebnis; bei anderen
//! Abbruchgründen oder nach Ablauf verwirft er das Future. Deshalb schreibt der
//! Thread das Ergebnis bereits gesendeter Signale zusätzlich selbst ins Log
//! (`info`) und hält den Lifetime-Guard bis zu seinem Ende.
//! Wurde noch kein Prozess signalisiert, endet der Aufruf als `Cancelled`. Steht
//! für ein Ziel trotzdem schon etwas anderes fest (fremder Prozess, Fehler,
//! bereits beendet), kommt stattdessen der Bericht mit `cancelled: true`.
//!
//! # Sicherheitskontrakt
//! - Permission: [`harw_authority::Permission::ExecuteProcess`] für **beide**
//!   Werkzeuge, vom Prolog von `#[harw_macros::tool]` geprüft, bevor
//!   Argumente deserialisiert werden. Auch `process.list` bekommt nicht
//!   `ReadWorkspace`: es liest Host-Zustand außerhalb des Workspace, und
//!   Kommandozeilen fremder Prozesse können Geheimnisse enthalten. Die
//!   Werkzeuge erscheinen damit nur in Profilen, die ohnehin Prozesse
//!   ausführen dürfen (wie `shell.exec`).
//! - Freigabe: keines der beiden Werkzeuge gehört in
//!   `AUTO_APPROVED_TOOLS`; `process.kill` ist destruktiv und gehört in
//!   `ALWAYS_ASK_TOOLS` (`harw-registry-defaults`), damit es unter
//!   `ask`/`auto` trotz passender Allow-Regel immer rückfragt. Unter
//!   `FullAccess` fragt es wie alles andere nicht (Nutzerentscheidung
//!   2026-09-24).
//! - Eine leere Auswahl (weder `names` noch `pids`) wird abgewiesen, bevor
//!   `harw-killer` überhaupt aufgerufen wird — nie „alles“ auswählen. `uid`
//!   allein ist kein Selektor, sondern nur ein Filter.
//! - Ein `process.kill` ohne `expected` wird abgewiesen, bevor `harw-killer`
//!   aufgerufen wird. Ein Aufruf, der etwas beenden kann, nennt damit schon in
//!   den Argumenten der Freigabe die konkreten Prozesse (PID plus Startzeit).
//!   Die Prüfung läuft erst nach der Freigabe und gilt auch unter `FullAccess`.
//! - PID 1, der eigene Prozess und seine Vorfahren schützt `harw-killer`
//!   selbst; dieses Crate lockert keine dieser Regeln.
//! - Jede Antwort ist auf [`MAX_OUTPUT_BYTES`] begrenzt; Kürzungen werden
//!   im Ergebnis vermerkt.
//!
//! # Plattform
//! Nur Linux. Auf anderen Zielen ist `harw-killer` keine Abhängigkeit; beide
//! Werkzeuge validieren ihre Argumente trotzdem und liefern dann einen
//! Tool-Fehler.
//!
//! # Nebenläufigkeit
//! Zustandslos. `process.list` ist `parallel_safe`, `process.kill` nicht
//! (Nebenwirkung). Die blockierenden Aufrufe laufen in
//! `tokio::task::spawn_blocking`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use harw_tools::{ToolOutput, ToolsError, executor::ToolExecutionContext};
use serde::Deserialize;
use serde_json::Value;

/// Namen beider Prozess-Werkzeuge (in Registrierungsreihenfolge).
pub const PROCESS_TOOL_NAMES: [&str; 2] = ["process.list", "process.kill"];

/// Obergrenze einer einzelnen Tool-Antwort (≈ 64 KiB).
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Standard-Wartezeit nach dem ersten SIGKILL (Sekunden).
pub const DEFAULT_TIMEOUT_SECS: u64 = 5;

/// Höchste erlaubte Wartezeit nach dem ersten SIGKILL (Sekunden).
pub const MAX_TIMEOUT_SECS: u64 = 60;

/// Standard-Wartezeit nach dem zweiten SIGKILL (Sekunden).
pub const DEFAULT_KILL_WAIT_SECS: u64 = 2;

/// Höchste erlaubte Wartezeit nach dem zweiten SIGKILL (Sekunden).
pub const MAX_KILL_WAIT_SECS: u64 = 30;

/// Höchstzahl Prozessnamen pro Aufruf.
pub const MAX_NAMES: usize = 32;

/// Höchstzahl PIDs pro Aufruf.
pub const MAX_PIDS: usize = 256;

/// Höchstlänge eines Prozessnamens in Bytes.
pub const MAX_NAME_BYTES: usize = 256;

/// Budget für Listenelemente: Gesamtbudget abzüglich Reserve für Kopfdaten.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const ITEM_BUDGET: usize = MAX_OUTPUT_BYTES - 4 * 1024;

// ---------------------------------------------------------------------------
// Argumente
// ---------------------------------------------------------------------------

/// Argumente für `process.list`.
#[derive(Debug, Deserialize, harw_macros::Tool)]
pub struct ProcessListArgs {
    /// Process names to select: the exact executable file name, i.e. the basename of /proc/PID/exe (the kernel's short name only when that link is unreadable). It can differ from the name ps shows; a script runs under its interpreter's name. At least one of 'names' or 'pids' is required.
    pub names: Option<Vec<String>>,
    /// Process IDs to select (positive integers). At least one of 'names' or 'pids' is required.
    pub pids: Option<Vec<i64>>,
    /// Optional filter: only processes owned by this numeric user ID. Not a selector on its own.
    pub uid: Option<u32>,
}

/// Argumente für `process.kill`.
#[derive(Debug, Deserialize, harw_macros::Tool)]
pub struct ProcessKillArgs {
    /// Process names to kill: the exact executable file name, i.e. the basename of /proc/PID/exe (the kernel's short name only when that link is unreadable). It can differ from the name ps shows; a script runs under its interpreter's name. At least one of 'names' or 'pids' is required.
    pub names: Option<Vec<String>>,
    /// Process IDs to kill (positive integers). At least one of 'names' or 'pids' is required.
    pub pids: Option<Vec<i64>>,
    /// Optional filter: only processes owned by this numeric user ID. Not a selector on its own.
    pub uid: Option<u32>,
    /// Seconds to wait after the first SIGKILL before retrying survivors (1-60, default 5).
    pub timeout_secs: Option<u64>,
    /// Seconds to wait after the second SIGKILL (1-30, default 2).
    pub kill_wait_secs: Option<u64>,
    /// Required binding to processes already seen: 'PID:START_TICKS' values (pid and start_ticks of each target returned by process.list). Only these process instances are killed; any other match, such as a process started later, is reported and left alive.
    // Im Schema Pflicht; `default` nur, damit ein fehlendes Feld den Hinweis aus
    // `validate_expected` bekommt statt eines bloßen Serde-Fehlers.
    #[serde(default)]
    pub expected: Vec<String>,
}

// ---------------------------------------------------------------------------
// Validierung (plattformunabhängig)
// ---------------------------------------------------------------------------

/// Geprüfte, plattformunabhängige Form einer Prozessauswahl.
///
/// Garantiert: mindestens ein Name oder eine PID; Namen getrimmt, nicht leer
/// und dedupliziert; PIDs positiv und in `i32`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct SelectorSpec {
    names: Vec<String>,
    pids: Vec<i32>,
    uid: Option<u32>,
}

/// Geprüfte Wartezeiten für `process.kill` (Sekunden).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct KillTimings {
    timeout_secs: u64,
    kill_wait_secs: u64,
}

/// Prüft die Selektorfelder und baut daraus eine [`SelectorSpec`].
///
/// Eine leere Auswahl (keine Namen, keine PIDs) ist ein Fehler — `uid` allein
/// würde sonst alle Prozesse eines Benutzers treffen.
fn validate_selector(
    names: Option<Vec<String>>,
    pids: Option<Vec<i64>>,
    uid: Option<u32>,
) -> Result<SelectorSpec, String> {
    let raw_names = names.unwrap_or_default();
    let raw_pids = pids.unwrap_or_default();
    if raw_names.len() > MAX_NAMES {
        return Err(format!("too many names (max {MAX_NAMES})"));
    }
    if raw_pids.len() > MAX_PIDS {
        return Err(format!("too many pids (max {MAX_PIDS})"));
    }

    let mut names = Vec::with_capacity(raw_names.len());
    for raw in raw_names {
        let name = raw.trim();
        if name.is_empty() {
            return Err("process names must not be empty".to_owned());
        }
        if name.len() > MAX_NAME_BYTES {
            return Err(format!(
                "process name longer than {MAX_NAME_BYTES} bytes: {}…",
                name.chars().take(32).collect::<String>()
            ));
        }
        if name.contains('\0') {
            return Err("process names must not contain NUL bytes".to_owned());
        }
        if !names.iter().any(|known: &String| known == name) {
            names.push(name.to_owned());
        }
    }

    let mut pids = Vec::with_capacity(raw_pids.len());
    for raw in raw_pids {
        let pid = i32::try_from(raw)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| format!("invalid pid {raw}: must be a positive process ID"))?;
        if !pids.contains(&pid) {
            pids.push(pid);
        }
    }

    if names.is_empty() && pids.is_empty() {
        return Err(
            "at least one selector is required: give 'names' and/or 'pids' ('uid' alone only filters)"
                .to_owned(),
        );
    }
    Ok(SelectorSpec { names, pids, uid })
}

/// Prüft eine optionale Sekundenangabe gegen `1..=max` und setzt den Standard.
fn validate_secs(value: Option<u64>, default: u64, max: u64, field: &str) -> Result<u64, String> {
    match value {
        None => Ok(default),
        Some(secs) if (1..=max).contains(&secs) => Ok(secs),
        Some(secs) => Err(format!(
            "{field} must be between 1 and {max} seconds, got {secs}"
        )),
    }
}

/// Prüft beide Wartezeiten von `process.kill`.
fn validate_timings(
    timeout_secs: Option<u64>,
    kill_wait_secs: Option<u64>,
) -> Result<KillTimings, String> {
    Ok(KillTimings {
        timeout_secs: validate_secs(
            timeout_secs,
            DEFAULT_TIMEOUT_SECS,
            MAX_TIMEOUT_SECS,
            "timeout_secs",
        )?,
        kill_wait_secs: validate_secs(
            kill_wait_secs,
            DEFAULT_KILL_WAIT_SECS,
            MAX_KILL_WAIT_SECS,
            "kill_wait_secs",
        )?,
    })
}

/// Prüft die Bindung an gesehene Prozessinstanzen (`PID:START_TICKS`).
///
/// Die Bindung ist Pflicht: fehlt sie oder ist sie leer, wird der Aufruf
/// abgewiesen, damit die Argumente der Freigabe die konkreten Prozesse nennen.
/// Die Fehlertexte nennen die Position, nie den Inhalt.
fn validate_expected(raw: Vec<String>) -> Result<Vec<(i32, u64)>, String> {
    if raw.is_empty() {
        return Err(
            "'expected' is required: call process.list with the same selection first, then pass \
             'PID:START_TICKS' (pid and start_ticks) of every process to kill; no signal was sent"
                .to_owned(),
        );
    }
    if raw.len() > MAX_PIDS {
        return Err(format!("too many expected entries (max {MAX_PIDS})"));
    }
    let mut identities = Vec::with_capacity(raw.len());
    for (index, entry) in raw.iter().enumerate() {
        let identity = entry.trim().split_once(':').and_then(|(pid, ticks)| {
            let pid = pid.parse::<i32>().ok().filter(|pid| *pid > 0)?;
            Some((pid, ticks.parse::<u64>().ok()?))
        });
        identities.push(identity.ok_or_else(|| {
            format!(
                "invalid 'expected' entry {}: use 'PID:START_TICKS' from process.list",
                index + 1
            )
        })?);
    }
    Ok(identities)
}

// ---------------------------------------------------------------------------
// Hilfsfunktionen
// ---------------------------------------------------------------------------

/// Meldet dem Arbeits-Thread, dass das Future des Aufrufs nicht mehr existiert.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Tool-Fehler für einen Lauf ohne beendeten Prozess; trägt den Bericht als JSON.
///
/// Bewusst nicht über [`error_output`]: der Bericht gehört nicht ins Log.
fn nothing_terminated(tool: &str, report: &Value) -> ToolOutput {
    tracing::warn!(tool, "process-Werkzeug hat keinen Prozess beendet");
    ToolOutput::error(format!(
        "{tool}: no process was terminated; report: {report}"
    ))
}

/// Was ein beendeter `process.kill`-Lauf dem Aufrufer sagt.
#[derive(Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum KillAnswer {
    /// Mindestens ein Ziel ist beendet; der Bericht nennt auch den Rest.
    Report(Value),
    /// Kein Prozess ist beendet, obwohl etwas angefordert war.
    NothingTerminated(Value),
    /// Abgebrochen, bevor ein Signal gesendet wurde oder ein Ziel ein Ergebnis hatte.
    Cancelled,
}

/// Nimmt Elemente auf, solange ihre serialisierte Größe in das Budget passt.
///
/// Liefert die aufgenommenen Werte und die Zahl der ausgelassenen Elemente.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn bounded_items(items: impl IntoIterator<Item = Value>, budget: usize) -> (Vec<Value>, usize) {
    let mut used = 0usize;
    let mut kept = Vec::new();
    let mut omitted = 0usize;
    for item in items {
        if omitted > 0 {
            omitted += 1;
            continue;
        }
        let size = item.to_string().len() + 1;
        if used + size > budget {
            omitted += 1;
            continue;
        }
        used += size;
        kept.push(item);
    }
    (kept, omitted)
}

/// Einheitliche Fehlerausgabe mit strukturiertem Log.
fn error_output(tool: &str, message: &str) -> ToolOutput {
    tracing::warn!(tool, error = %message, "process-Werkzeug abgebrochen");
    ToolOutput::error(format!("{tool}: {message}"))
}

// ---------------------------------------------------------------------------
// Plattformanbindung
// ---------------------------------------------------------------------------

/// Linux-Anbindung an `harw_killer::api`.
#[cfg(target_os = "linux")]
mod platform {
    use std::time::Duration;

    use harw_killer::api::{
        self, KillOptions, KillReport, KillResult, KillRun, ProcessIdentity, Selection, SkipReason,
        TargetInfo,
    };
    use harw_tools::ToolLifetimeGuard;
    use serde_json::{Value, json};

    use super::{ITEM_BUDGET, KillAnswer, KillTimings, SelectorSpec, bounded_items};

    /// Übersetzt die geprüfte Auswahl in die `harw-killer`-Form.
    fn selection(spec: SelectorSpec) -> Selection {
        Selection {
            names: spec.names,
            pids: spec.pids,
            uid: spec.uid,
        }
    }

    /// Führt eine blockierende Arbeit außerhalb des Executors aus.
    async fn blocking<T, F>(work: F) -> Result<T, String>
    where
        F: FnOnce() -> Result<T, harw_killer::Error> + Send + 'static,
        T: Send + 'static,
    {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|error| format!("background task failed: {error}"))?
            .map_err(|error| error.to_string())
    }

    /// JSON-Liste der Ziele, auf das Ausgabebudget begrenzt.
    fn targets_json(targets: &[TargetInfo]) -> Result<Value, String> {
        let mut items = Vec::with_capacity(targets.len());
        for target in targets {
            items.push(serde_json::to_value(target).map_err(|error| error.to_string())?);
        }
        let total = items.len();
        let (kept, omitted) = bounded_items(items, ITEM_BUDGET);
        let mut value = json!({
            "targets": kept,
            "count": total,
            "truncated": omitted > 0,
        });
        if omitted > 0 {
            value["note"] = json!(format!(
                "{omitted} targets omitted (output limit ~64 KiB); narrow the selection"
            ));
        }
        Ok(value)
    }

    /// `process.list`: Vorschau ohne Signal.
    pub(super) async fn list(spec: SelectorSpec) -> Result<Value, String> {
        let selection = selection(spec);
        let targets = blocking(move || api::preview(&selection)).await?;
        tracing::info!(targets = targets.len(), "process.list");
        targets_json(&targets)
    }

    /// `process.kill`: KILL/Warten/KILL für eigene Prozesse.
    ///
    /// Das Verwerfen dieses Futures beendet den Arbeits-Thread nicht. Er fragt
    /// deshalb selbst `should_stop`, hält `guard` bis zu seiner letzten Wirkung
    /// und protokolliert das Ergebnis, auch wenn es niemand mehr abholt.
    pub(super) async fn kill(
        spec: SelectorSpec,
        timings: KillTimings,
        expected: Vec<(i32, u64)>,
        guard: Option<ToolLifetimeGuard>,
        should_stop: impl Fn() -> bool + Send + 'static,
    ) -> Result<KillAnswer, String> {
        let selection = selection(spec);
        let options = KillOptions {
            timeout: Duration::from_secs(timings.timeout_secs),
            kill_wait: Duration::from_secs(timings.kill_wait_secs),
        };
        let expected: Vec<ProcessIdentity> = expected
            .into_iter()
            .map(|(pid, start_ticks)| ProcessIdentity { pid, start_ticks })
            .collect();
        let span = tracing::Span::current();
        let run = blocking(move || {
            let _guard = guard;
            let _entered = span.enter();
            let run = api::kill_own_until(
                &selection,
                Some(expected.as_slice()),
                &options,
                &should_stop,
            )?;
            log_run(&run);
            Ok(run)
        })
        .await?;
        answer(&run)
    }

    /// Zahl der Berichte je Ergebnisart.
    #[derive(Default)]
    struct Counts {
        killed: usize,
        already_exited: usize,
        survived: usize,
        errors: usize,
        not_signalled: usize,
    }

    impl Counts {
        /// Zählt jeden Bericht genau einmal.
        fn of(reports: &[KillReport]) -> Self {
            let mut counts = Self::default();
            for report in reports {
                match &report.result {
                    KillResult::Killed | KillResult::KilledAfterRetry => counts.killed += 1,
                    KillResult::AlreadyExited => counts.already_exited += 1,
                    KillResult::Survived => counts.survived += 1,
                    KillResult::Error(_) => counts.errors += 1,
                    KillResult::NotSignalled => counts.not_signalled += 1,
                }
            }
            counts
        }

        /// Ziele, deren Ende beobachtet wurde.
        fn gone(&self) -> usize {
            self.killed + self.already_exited
        }
    }

    /// Zusammenfassung ohne Namen; die einzelnen PIDs protokolliert `harw-killer`.
    fn log_run(run: &KillRun) {
        let counts = Counts::of(&run.reports);
        tracing::info!(
            targets = run.reports.len(),
            killed = counts.killed,
            already_exited = counts.already_exited,
            survived = counts.survived,
            errors = counts.errors,
            not_signalled = counts.not_signalled,
            unhandled = run.unhandled.len(),
            cancelled = run.cancelled,
            "process.kill"
        );
    }

    /// Wählt die Antwortart nach dem, was wirklich geschehen ist.
    fn answer(run: &KillRun) -> Result<KillAnswer, String> {
        let untouched = run
            .reports
            .iter()
            .all(|report| report.result == KillResult::NotSignalled);
        if run.cancelled && untouched {
            return Ok(KillAnswer::Cancelled);
        }
        let value = reports_json(run)?;
        Ok(if Counts::of(&run.reports).gone() == 0 {
            KillAnswer::NothingTerminated(value)
        } else {
            KillAnswer::Report(value)
        })
    }

    /// JSON-Form der Berichte plus Zusammenfassung je Ergebnisart.
    fn reports_json(run: &KillRun) -> Result<Value, String> {
        let counts = Counts::of(&run.reports);
        let all_terminated = !run.reports.is_empty()
            && counts.survived == 0
            && counts.errors == 0
            && counts.not_signalled == 0
            && run
                .unhandled
                .iter()
                .all(|entry| entry.reason == SkipReason::AlreadyExited);
        let outcome = if all_terminated {
            "all"
        } else if counts.gone() == 0 {
            "none"
        } else {
            "partial"
        };

        let mut entries = Vec::with_capacity(run.unhandled.len());
        for entry in &run.unhandled {
            entries.push(serde_json::to_value(entry).map_err(|error| error.to_string())?);
        }
        let mut items = Vec::with_capacity(run.reports.len());
        for report in &run.reports {
            items.push(serde_json::to_value(report).map_err(|error| error.to_string())?);
        }
        // Beide Listen teilen sich ein Budget; `unhandled` belegt höchstens die Hälfte.
        let (unhandled, unhandled_omitted) = bounded_items(entries, ITEM_BUDGET / 2);
        let used: usize = unhandled
            .iter()
            .map(|entry| entry.to_string().len() + 1)
            .sum();
        let (kept, omitted) = bounded_items(items, ITEM_BUDGET.saturating_sub(used));
        let mut value = json!({
            "reports": kept,
            "count": run.reports.len(),
            "summary": {
                "killed": counts.killed,
                "already_exited": counts.already_exited,
                "survived": counts.survived,
                "errors": counts.errors,
                "not_signalled": counts.not_signalled,
            },
            "unhandled": unhandled,
            "unhandled_count": run.unhandled.len(),
            "all_terminated": all_terminated,
            "outcome": outcome,
            "cancelled": run.cancelled,
            "truncated": omitted > 0 || unhandled_omitted > 0,
        });
        let mut notes = Vec::new();
        if omitted > 0 {
            notes.push(format!("{omitted} reports omitted"));
        }
        if unhandled_omitted > 0 {
            notes.push(format!("{unhandled_omitted} unhandled entries omitted"));
        }
        if !notes.is_empty() {
            value["note"] = json!(format!("{} (output limit ~64 KiB)", notes.join(", ")));
        }
        Ok(value)
    }

    #[cfg(test)]
    mod tests {
        //! Reine Tests der Antwortwahl; keine Prozesse, keine Signale.
        use harw_killer::api::Unhandled;

        use super::*;

        fn report(pid: i32, result: KillResult) -> KillReport {
            KillReport {
                target: TargetInfo {
                    pid,
                    ppid: 1,
                    uid: 1000,
                    name: "sleep".to_owned(),
                    command: "sleep <redacted: 1 args>".to_owned(),
                    argc: 1,
                    start_ticks: 7,
                },
                result,
            }
        }

        fn unhandled(pid: i32, reason: SkipReason) -> Unhandled {
            Unhandled {
                pid: Some(pid),
                name: None,
                reason,
            }
        }

        fn run(reports: Vec<KillReport>, unhandled: Vec<Unhandled>, cancelled: bool) -> KillRun {
            KillRun {
                reports,
                unhandled,
                cancelled,
            }
        }

        fn report_value(run: &KillRun) -> Result<Value, String> {
            match answer(run)? {
                KillAnswer::Report(value) => Ok(value),
                other => Err(format!("Bericht erwartet: {other:?}")),
            }
        }

        fn failure_value(run: &KillRun) -> Result<Value, String> {
            match answer(run)? {
                KillAnswer::NothingTerminated(value) => Ok(value),
                other => Err(format!("Fehlschlag erwartet: {other:?}")),
            }
        }

        #[test]
        fn test_no_target_is_a_failure_with_reason() -> Result<(), String> {
            let value = failure_value(&run(
                Vec::new(),
                vec![unhandled(4242, SkipReason::NotFound)],
                false,
            ))?;
            assert_eq!(value["all_terminated"], false);
            assert_eq!(value["outcome"], "none");
            assert_eq!(value["count"], 0);
            assert_eq!(value["unhandled_count"], 1);
            assert_eq!(
                value["unhandled"][0],
                json!({"pid": 4242, "reason": "not_found"})
            );
            // Auch ohne jeden Eintrag ist eine leere Auswahl kein Erfolg.
            let empty = failure_value(&run(Vec::new(), Vec::new(), false))?;
            assert_eq!(empty["all_terminated"], false);
            Ok(())
        }

        #[test]
        fn test_protected_request_makes_the_result_partial() -> Result<(), String> {
            let value = report_value(&run(
                vec![report(42, KillResult::Killed)],
                vec![unhandled(1, SkipReason::Protected)],
                false,
            ))?;
            assert_eq!(value["outcome"], "partial");
            assert_eq!(value["all_terminated"], false);
            assert_eq!(value["summary"]["killed"], 1);
            assert_eq!(
                value["unhandled"],
                json!([{"pid": 1, "reason": "protected"}])
            );
            Ok(())
        }

        #[test]
        fn test_only_survivors_is_a_failure() -> Result<(), String> {
            let value = failure_value(&run(
                vec![
                    report(42, KillResult::Survived),
                    report(43, KillResult::Error("x".to_owned())),
                ],
                Vec::new(),
                false,
            ))?;
            assert_eq!(value["summary"]["survived"], 1);
            assert_eq!(value["summary"]["errors"], 1);
            assert_eq!(value["outcome"], "none");
            Ok(())
        }

        #[test]
        fn test_everything_terminated() -> Result<(), String> {
            let value = report_value(&run(
                vec![
                    report(42, KillResult::Killed),
                    report(43, KillResult::AlreadyExited),
                ],
                vec![unhandled(44, SkipReason::AlreadyExited)],
                false,
            ))?;
            assert_eq!(value["all_terminated"], true);
            assert_eq!(value["outcome"], "all");
            assert_eq!(value["cancelled"], false);
            assert_eq!(value["truncated"], false);
            Ok(())
        }

        #[test]
        fn test_cancellation_keeps_results_of_sent_signals() -> Result<(), String> {
            for reports in [Vec::new(), vec![report(42, KillResult::NotSignalled)]] {
                let answer = answer(&run(reports, Vec::new(), true))?;
                assert!(matches!(answer, KillAnswer::Cancelled), "{answer:?}");
            }
            // Ein schon feststehender Fehler geht auch ohne Signal nicht verloren.
            let foreign = run(
                vec![
                    report(42, KillResult::NotSignalled),
                    report(43, KillResult::Error("x".to_owned())),
                ],
                Vec::new(),
                true,
            );
            assert_eq!(failure_value(&foreign)?["cancelled"], true);
            let value = report_value(&run(
                vec![
                    report(42, KillResult::Killed),
                    report(43, KillResult::NotSignalled),
                ],
                Vec::new(),
                true,
            ))?;
            assert_eq!(value["cancelled"], true);
            assert_eq!(value["outcome"], "partial");
            assert_eq!(value["summary"]["not_signalled"], 1);
            // Ein Überlebender hat ein Signal erhalten: das ist kein reiner Abbruch.
            let survived = run(vec![report(42, KillResult::Survived)], Vec::new(), true);
            assert_eq!(failure_value(&survived)?["cancelled"], true);
            Ok(())
        }

        #[test]
        fn test_both_lists_share_the_output_budget() -> Result<(), String> {
            let reports = (1..=2000).map(|pid| report(pid, KillResult::Killed));
            let missing = (3000..=6000).map(|pid| unhandled(pid, SkipReason::NotFound));
            let value = report_value(&run(reports.collect(), missing.collect(), false))?;
            assert!(value.to_string().len() <= super::super::MAX_OUTPUT_BYTES);
            assert_eq!(value["truncated"], true);
            assert_eq!(value["count"], 2000);
            assert_eq!(value["unhandled_count"], 3001);
            let note = value["note"].as_str().unwrap_or_default();
            assert!(note.contains("reports omitted"), "{note}");
            assert!(note.contains("unhandled entries omitted"), "{note}");
            Ok(())
        }
    }
}

/// Ersatz auf Nicht-Linux-Zielen: jeder Aufruf ist ein klarer Tool-Fehler.
#[cfg(not(target_os = "linux"))]
mod platform {
    use harw_tools::ToolLifetimeGuard;
    use serde_json::Value;

    use super::{KillAnswer, KillTimings, SelectorSpec};

    /// Fehlermeldung für nicht unterstützte Plattformen.
    const UNSUPPORTED: &str =
        "process tools are only supported on Linux (pidfd-based process identity)";

    /// `process.list` ist außerhalb von Linux nicht verfügbar.
    pub(super) async fn list(_spec: SelectorSpec) -> Result<Value, String> {
        Err(UNSUPPORTED.to_owned())
    }

    /// `process.kill` ist außerhalb von Linux nicht verfügbar.
    pub(super) async fn kill(
        _spec: SelectorSpec,
        _timings: KillTimings,
        _expected: Vec<(i32, u64)>,
        _guard: Option<ToolLifetimeGuard>,
        _should_stop: impl Fn() -> bool + Send + 'static,
    ) -> Result<KillAnswer, String> {
        Err(UNSUPPORTED.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// Zeigt, welche Prozesse eine Auswahl treffen würde, ohne zu signalisieren.
#[harw_macros::tool(
    name = "process.list",
    model_description = "Read-only preview of processes matching exact executable file names (not always the name ps shows) and/or pids (at least one required; uid only filters). Never selects PID 1, the agent or its ancestors. Returns escaped names, argc and start_ticks, never argument values. Use before process.kill. Linux only.",
    description = "Lists the processes a selection would match, without sending any signal. \
                   Select by 'names' and/or 'pids'; at least one of the two is required. A name \
                   is the exact executable file name, i.e. the basename of /proc/PID/exe, or \
                   the kernel's short name only when that link is unreadable; it can differ \
                   from the name ps shows, and a script runs under its interpreter's name. \
                   Optional 'uid' only keeps processes of that user. PID 1, the agent's own \
                   process and its ancestors are never selected. Returns JSON \
                   {targets:[{pid, ppid, uid, name, command, argc}], count, truncated}. 'name' \
                   is the escaped executable name; 'command' is that name plus \
                   '<redacted: N args>' (or the name alone without arguments) and never \
                   contains argument values; 'argc' is the number of arguments; each target \
                   also has 'start_ticks', its kernel start time, for the required 'expected' \
                   argument of process.kill. Use this before process.kill to confirm the targets. \
                   Linux only. Read-only.",
    permission = "execute_process",
    parallel_safe
)]
async fn process_list(
    _context: &ToolExecutionContext,
    args: ProcessListArgs,
) -> Result<ToolOutput, ToolsError> {
    const TOOL: &str = "process.list";

    let spec = match validate_selector(args.names, args.pids, args.uid) {
        Ok(spec) => spec,
        Err(message) => return Ok(error_output(TOOL, &message)),
    };
    match platform::list(spec).await {
        Ok(value) => Ok(ToolOutput::json(value)),
        Err(message) => Ok(error_output(TOOL, &message)),
    }
}

/// Beendet ausgewählte eigene Prozesse mit SIGKILL (zweiter Versuch nach Timeout).
#[harw_macros::tool(
    name = "process.kill",
    model_description = "DESTRUCTIVE: SIGKILLs processes matching exact executable file names (not always the name ps shows) and/or pids (at least one required; uid only filters), retrying survivors after timeout_secs (1-60, default 5), then waiting kill_wait_secs (1-30, default 2). Current user only, no sudo; PID 1, the agent and its ancestors are protected. Requests without a target are listed in unhandled; if nothing was terminated the call is an error with the report. Run process.list first and pass PID:START_TICKS of every target as expected (required; a call without it is refused and kills nothing); other matches are left alive. Linux only. Requires user approval.",
    description = "DESTRUCTIVE: terminates the selected processes with SIGKILL (no graceful \
                   shutdown). Select by 'names' and/or 'pids'; at least one of the two is \
                   required. A name is the exact executable file name, i.e. the basename of \
                   /proc/PID/exe, or the kernel's short name only when that link is unreadable; \
                   it can differ from the name ps shows, and a script runs under its \
                   interpreter's name. Optional 'uid' only filters. Survivors get a second \
                   SIGKILL after 'timeout_secs' (1-60, default 5); the tool then waits \
                   'kill_wait_secs' (1-30, default 2). Only processes of the current user are \
                   killed; processes of other users are reported as errors and never killed \
                   (no sudo). PID 1, the agent's own process and its ancestors are protected. \
                   'expected' is required: run process.list first and pass 'PID:START_TICKS' \
                   (pid and start_ticks) of every confirmed target. Only these instances are \
                   killed, processes started later under the same name are left alive, and a \
                   call without 'expected' is refused before any signal. Returns JSON \
                   {reports:[{target, result}], count, summary, unhandled, \
                   all_terminated, outcome, cancelled}. 'unhandled' lists every requested pid \
                   or name without a target as {pid?, name?, reason}, for example not_found, \
                   protected, uid_mismatch or not_expected; 'outcome' is all, partial or none; \
                   'cancelled' means the call was cancelled and no further signals were sent. \
                   A call that terminated nothing is an error containing this report. Linux \
                   only. Requires user approval.",
    permission = "execute_process"
)]
async fn process_kill(
    context: &ToolExecutionContext,
    args: ProcessKillArgs,
) -> Result<ToolOutput, ToolsError> {
    const TOOL: &str = "process.kill";

    let spec = match validate_selector(args.names, args.pids, args.uid) {
        Ok(spec) => spec,
        Err(message) => return Ok(error_output(TOOL, &message)),
    };
    let timings = match validate_timings(args.timeout_secs, args.kill_wait_secs) {
        Ok(timings) => timings,
        Err(message) => return Ok(error_output(TOOL, &message)),
    };
    let expected = match validate_expected(args.expected) {
        Ok(expected) => expected,
        Err(message) => return Ok(error_output(TOOL, &message)),
    };
    tracing::info!(
        names = ?spec.names,
        pids = ?spec.pids,
        uid = ?spec.uid,
        timeout_secs = timings.timeout_secs,
        kill_wait_secs = timings.kill_wait_secs,
        expected = expected.len(),
        "process.kill angefordert"
    );
    let dropped = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = StopOnDrop(Arc::clone(&dropped));
    let cancel = context.cancel().cloned();
    let should_stop = move || {
        dropped.load(Ordering::SeqCst) || cancel.as_ref().is_some_and(|token| token.is_cancelled())
    };
    let guard = context.lifetime_guard().cloned();
    // Kein vorzeitiges Ende bei Abbruch: wer das Future behält, bekommt das
    // wirkliche Ergebnis der schon gesendeten Signale.
    match platform::kill(spec, timings, expected, guard, should_stop).await {
        Ok(KillAnswer::Report(value)) => Ok(ToolOutput::json(value)),
        Ok(KillAnswer::NothingTerminated(value)) => Ok(nothing_terminated(TOOL, &value)),
        Ok(KillAnswer::Cancelled) => Err(ToolsError::Cancelled),
        Err(message) => Ok(error_output(TOOL, &message)),
    }
}

harw_tools::tool_provider! {
    /// Stellt die Prozess-Werkzeuge bereit: `process.list` (lesend) und
    /// `process.kill` (destruktiv, freigabepflichtig).
    pub struct ProcessToolProvider {
        ProcessListTool,
        ProcessKillTool,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_extension_api::contributors::ToolProvider as _;
    use harw_tools::{ToolCall, ToolName};
    use harw_types::{SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
    use serde_json::json;
    use std::fmt;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Test-Fehlertyp: ersetzt panic!/unwrap/expect in Tests.
    enum TestError {
        Missing(&'static str),
        Unexpected(String),
        Context {
            context: &'static str,
            source: String,
        },
    }

    type TestResult<T = ()> = Result<T, TestError>;

    impl fmt::Debug for TestError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Missing(what) => write!(f, "erwarteter Wert fehlt: {what}"),
                Self::Unexpected(message) => write!(f, "unerwartetes Ergebnis: {message}"),
                Self::Context { context, source } => write!(f, "{context}: {source}"),
            }
        }
    }

    /// Übersetzt `.expect("…")` in `.map_err(ctx("…"))?`.
    fn ctx<E: fmt::Display>(context: &'static str) -> impl FnOnce(E) -> TestError {
        move |error| TestError::Context {
            context,
            source: error.to_string(),
        }
    }

    /// Ausführungskontext mit Workspace `<harness>/ws`.
    fn sandbox_context(
        harness_root: &Path,
        permissions: Vec<Permission>,
    ) -> TestResult<ToolExecutionContext> {
        fs::create_dir_all(harness_root.join("ws")).map_err(ctx("Workspace anlegen"))?;
        let registry = WorkspaceRegistry::build(
            harness_root,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("t"),
                workspace: WorkspaceId::from_str("w"),
                root: PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("Workspace-Registry bauen"))?;
        let binding = registry
            .resolve(&TenantId::from_str("t"), &WorkspaceId::from_str("w"))
            .map_err(ctx("Workspace auflösen"))?;
        let sandbox = SandboxSpec::from_resolved(binding, PermissionSet::from_policy(permissions));
        Ok(ToolExecutionContext::new(
            SessionId::new(),
            TurnId::new(),
            sandbox,
        ))
    }

    /// Führt ein Tool über den Provider aus.
    fn run(context: &ToolExecutionContext, name: &str, arguments: Value) -> TestResult<ToolOutput> {
        let provider = ProcessToolProvider::new();
        let executor = provider
            .executor(&ToolName::new(name))
            .ok_or(TestError::Missing("Executor vorhanden"))?;
        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(name),
            arguments,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(ctx("Tokio-Runtime bauen"))?;
        runtime
            .block_on(executor.execute(context, &call))
            .map_err(ctx("Tool läuft"))
    }

    fn expect_error(output: ToolOutput) -> TestResult<String> {
        match output {
            ToolOutput::Error { message } => Ok(message),
            other => Err(TestError::Unexpected(format!("Fehler erwartet: {other:?}"))),
        }
    }

    #[test]
    fn test_provider_lists_both_tools_in_order() {
        assert_eq!(
            ProcessToolProvider::TOOL_NAMES,
            PROCESS_TOOL_NAMES.as_slice()
        );
        let provider = ProcessToolProvider::new();
        let tools = provider.tools();
        let names: Vec<&str> = tools.iter().map(harw_tools::ToolSpec::name).collect();
        assert_eq!(names, PROCESS_TOOL_NAMES.to_vec());
    }

    #[test]
    fn authored_help_is_concise_and_keeps_the_callable_contract() -> TestResult {
        let provider = ProcessToolProvider::new();
        for spec in provider.tools() {
            let projected = provider
                .model_tool_spec(&ToolName::new(spec.name()))
                .ok_or(TestError::Missing("authored projection"))?;
            harw_tools::model_schema::authored_model_spec(&spec, projected.clone())
                .map_err(ctx("same callable contract"))?;
            let (harw_tools::ToolSpec::Function(full), harw_tools::ToolSpec::Function(concise)) =
                (spec, projected);
            assert!(concise.description.len() < full.description.len());
            assert!(concise.description.contains("Linux only"));
            if full.name.as_str() == "process.kill" {
                assert!(concise.description.contains("DESTRUCTIVE"));
                assert!(concise.description.contains("Requires user approval"));
            }
        }
        Ok(())
    }

    // PL-100 Phase 4: die Beschreibung nennt die maskierte Form von
    // `command` und das Feld `argc` (siehe `harw_killer::TargetInfo`).
    #[test]
    fn test_process_list_description_documents_redacted_command_and_argc() -> TestResult {
        let provider = ProcessToolProvider::new();
        let tools = provider.tools();
        let description = tools
            .iter()
            .find(|spec| spec.name() == "process.list")
            .map(|spec| match spec {
                harw_tools::ToolSpec::Function(function) => function.description.as_str(),
            })
            .ok_or(TestError::Missing("process.list spec"))?;
        assert!(
            description.contains("{pid, ppid, uid, name, command, argc}"),
            "{description}"
        );
        assert!(description.contains("<redacted: N args>"), "{description}");
        assert!(
            description.contains("never contains argument values"),
            "{description}"
        );
        Ok(())
    }

    /// Das Schema verlangt nur `expected`; beide Beschreibungen nennen den Weg
    /// über `process.list`.
    #[test]
    fn test_kill_schema_requires_expected() -> TestResult {
        let provider = ProcessToolProvider::new();
        for harw_tools::ToolSpec::Function(full) in provider.tools() {
            if full.name.as_str() != "process.kill" {
                assert_eq!(full.parameters.required, None);
                continue;
            }
            assert_eq!(full.parameters.required, Some(vec!["expected".to_owned()]));
            let harw_tools::ToolSpec::Function(concise) = provider
                .model_tool_spec(&full.name)
                .ok_or(TestError::Missing("authored projection"))?;
            for description in [&full.description, &concise.description] {
                assert!(description.contains("expected"), "{description}");
                assert!(description.contains("process.list"), "{description}");
            }
        }
        Ok(())
    }

    #[test]
    fn test_provider_permissions_and_parallel_safety() {
        let provider = ProcessToolProvider::new();
        for permission in ProcessToolProvider::TOOL_PERMISSIONS {
            assert_eq!(*permission, Some(Permission::ExecuteProcess));
        }
        assert!(provider.parallel_safe(&ToolName::new("process.list")));
        assert!(!provider.parallel_safe(&ToolName::new("process.kill")));
        assert!(!provider.parallel_safe(&ToolName::new("process.unknown")));
        assert!(
            provider
                .executor(&ToolName::new("process.unknown"))
                .is_none()
        );
    }

    #[test]
    fn test_validate_selector_requires_names_or_pids() {
        assert!(validate_selector(None, None, None).is_err());
        assert!(validate_selector(Some(Vec::new()), Some(Vec::new()), None).is_err());
        // `uid` allein ist nur ein Filter, kein Selektor.
        assert!(validate_selector(None, None, Some(1000)).is_err());
    }

    #[test]
    fn test_validate_selector_normalizes_and_dedups() -> TestResult {
        let spec = validate_selector(
            Some(vec![" sleep ".to_owned(), "sleep".to_owned()]),
            Some(vec![42, 42, 7]),
            Some(1000),
        )
        .map_err(ctx("gültige Auswahl"))?;
        assert_eq!(
            spec,
            SelectorSpec {
                names: vec!["sleep".to_owned()],
                pids: vec![42, 7],
                uid: Some(1000),
            }
        );
        let only_pid = validate_selector(None, Some(vec![1234]), None).map_err(ctx("nur PID"))?;
        assert!(only_pid.names.is_empty());
        Ok(())
    }

    #[test]
    fn test_validate_selector_rejects_bad_values() {
        assert!(validate_selector(Some(vec!["  ".to_owned()]), None, None).is_err());
        assert!(validate_selector(Some(vec!["a\0b".to_owned()]), None, None).is_err());
        assert!(validate_selector(Some(vec!["x".repeat(MAX_NAME_BYTES + 1)]), None, None).is_err());
        assert!(validate_selector(None, Some(vec![0]), None).is_err());
        assert!(validate_selector(None, Some(vec![-1]), None).is_err());
        assert!(validate_selector(None, Some(vec![i64::from(i32::MAX) + 1]), None).is_err());
        let too_many_names = (0..=MAX_NAMES).map(|i| format!("p{i}")).collect();
        assert!(validate_selector(Some(too_many_names), None, None).is_err());
        let too_many_pids = (1..=(MAX_PIDS as i64 + 1)).collect();
        assert!(validate_selector(None, Some(too_many_pids), None).is_err());
    }

    #[test]
    fn test_validate_timings_defaults_and_bounds() -> TestResult {
        let defaults = validate_timings(None, None).map_err(ctx("Standardwerte"))?;
        assert_eq!(
            defaults,
            KillTimings {
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                kill_wait_secs: DEFAULT_KILL_WAIT_SECS,
            }
        );
        let edges = validate_timings(Some(1), Some(MAX_KILL_WAIT_SECS)).map_err(ctx("Grenzen"))?;
        assert_eq!(edges.timeout_secs, 1);
        assert_eq!(edges.kill_wait_secs, MAX_KILL_WAIT_SECS);
        assert!(validate_timings(Some(MAX_TIMEOUT_SECS), Some(1)).is_ok());

        assert!(validate_timings(Some(0), None).is_err());
        assert!(validate_timings(Some(MAX_TIMEOUT_SECS + 1), None).is_err());
        assert!(validate_timings(None, Some(0)).is_err());
        assert!(validate_timings(None, Some(MAX_KILL_WAIT_SECS + 1)).is_err());
        Ok(())
    }

    #[test]
    fn test_validate_expected_accepts_only_pid_and_start_ticks() -> TestResult {
        let good = validate_expected(vec!["42:98765".to_owned(), " 7:0 ".to_owned()])
            .map_err(ctx("gültige Bindung"))?;
        assert_eq!(good, vec![(42, 98765), (7, 0)]);
        // Ohne Bindung gibt es keinen Aufruf; der Fehler nennt den Weg dorthin.
        let Err(message) = validate_expected(Vec::new()) else {
            return Err(TestError::Unexpected("leere Bindung akzeptiert".to_owned()));
        };
        assert!(message.contains("process.list"), "{message}");
        assert!(message.contains("PID:START_TICKS"), "{message}");
        for entry in [
            "", "42", "42:", ":7", "0:7", "-1:7", "42:-7", "42:7:9", "a:b",
        ] {
            let Err(message) = validate_expected(vec![entry.to_owned()]) else {
                return Err(TestError::Unexpected(format!("{entry} akzeptiert")));
            };
            assert!(message.contains("entry 1"), "{message}");
        }
        let too_many = (1..=MAX_PIDS + 1).map(|pid| format!("{pid}:1")).collect();
        assert!(validate_expected(too_many).is_err());
        Ok(())
    }

    /// Der Bericht bleibt aus der Fehlermeldung vollständig lesbar.
    #[test]
    fn test_nothing_terminated_error_carries_the_report() -> TestResult {
        let report = json!({ "outcome": "none", "unhandled": [{ "pid": 1 }] });
        let message = expect_error(nothing_terminated("process.kill", &report))?;
        let (_, text) = message
            .split_once("report: ")
            .ok_or(TestError::Missing("Bericht in der Meldung"))?;
        let parsed: Value = serde_json::from_str(text).map_err(ctx("Bericht lesen"))?;
        assert_eq!(parsed, report);
        Ok(())
    }

    #[test]
    fn test_bounded_items_counts_omitted() {
        let items = (0..100).map(|i| json!({ "i": i, "pad": "x".repeat(50) }));
        let (kept, omitted) = bounded_items(items, 700);
        assert!(!kept.is_empty());
        assert_eq!(kept.len() + omitted, 100);
        assert!(omitted > 0);
    }

    /// Ohne Selektor bricht jedes Werkzeug ab, bevor `harw-killer` läuft.
    #[test]
    fn test_tools_reject_missing_selector() -> TestResult {
        let harness = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = sandbox_context(harness.path(), vec![Permission::ExecuteProcess])?;
        for name in PROCESS_TOOL_NAMES {
            let message = expect_error(run(&context, name, json!({}))?)?;
            assert!(
                message.contains("at least one selector"),
                "{name}: {message}"
            );
            let message = expect_error(run(&context, name, json!({ "uid": 0 }))?)?;
            assert!(
                message.contains("at least one selector"),
                "{name}: {message}"
            );
        }
        Ok(())
    }

    /// Ungültige Wartezeiten brechen `process.kill` ab, bevor ein Signal
    /// gesendet werden könnte (die PID würde sonst tatsächlich getroffen).
    #[test]
    fn test_kill_rejects_out_of_range_timeouts() -> TestResult {
        let harness = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = sandbox_context(harness.path(), vec![Permission::ExecuteProcess])?;
        let pid = i64::from(i32::MAX);
        for arguments in [
            json!({ "pids": [pid], "timeout_secs": 0 }),
            json!({ "pids": [pid], "timeout_secs": 61 }),
            json!({ "pids": [pid], "kill_wait_secs": 0 }),
            json!({ "pids": [pid], "kill_wait_secs": 31 }),
        ] {
            let message = expect_error(run(&context, "process.kill", arguments.clone())?)?;
            assert!(message.contains("seconds"), "{arguments}: {message}");
        }
        Ok(())
    }

    /// Eine fehlerhafte Bindung wird nie als „keine Bindung“ ausgeführt.
    #[test]
    fn test_kill_rejects_malformed_expected() -> TestResult {
        let harness = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = sandbox_context(harness.path(), vec![Permission::ExecuteProcess])?;
        let pid = i64::from(i32::MAX);
        for expected in [json!([]), json!(["12"])] {
            let arguments = json!({ "pids": [pid], "expected": expected });
            let message = expect_error(run(&context, "process.kill", arguments)?)?;
            assert!(message.contains("'expected'"), "{message}");
        }
        Ok(())
    }

    /// Ohne Bindung endet `process.kill` vor jeder Auswahl mit dem Hinweis auf
    /// `process.list`.
    #[test]
    fn test_kill_requires_expected() -> TestResult {
        let harness = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = sandbox_context(harness.path(), vec![Permission::ExecuteProcess])?;
        for arguments in [
            json!({ "pids": [i32::MAX] }),
            json!({ "names": ["harw-test-no-such-process"] }),
            json!({ "pids": [i32::MAX], "expected": [] }),
        ] {
            let message = expect_error(run(&context, "process.kill", arguments.clone())?)?;
            for part in ["'expected'", "process.list", "PID:START_TICKS"] {
                assert!(message.contains(part), "{arguments}: {message}");
            }
        }
        Ok(())
    }

    /// Ein schon abgebrochener Turn wählt nichts aus und meldet `Cancelled`.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_kill_with_cancelled_turn_reports_cancelled() -> TestResult {
        use harw_types::cancel::{CancelReason, CancelToken};

        let harness = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let token = CancelToken::new();
        token.cancel(CancelReason::User);
        let context =
            sandbox_context(harness.path(), vec![Permission::ExecuteProcess])?.with_cancel(token);
        let arguments = json!({
            "pids": [i32::MAX],
            "expected": [format!("{}:1", i32::MAX)],
        });
        match run(&context, "process.kill", arguments) {
            Err(TestError::Context { source, .. }) => {
                assert_eq!(source, ToolsError::Cancelled.to_string());
                Ok(())
            }
            other => Err(TestError::Unexpected(format!(
                "Abbruch erwartet: {other:?}"
            ))),
        }
    }

    /// Das Verwerfen des Futures erreicht den Arbeits-Thread als Stoppsignal.
    #[test]
    fn test_stop_on_drop_sets_the_flag() {
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = StopOnDrop(Arc::clone(&dropped));
        assert!(!dropped.load(Ordering::SeqCst));
        drop(guard);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn test_tools_deny_without_execute_process() -> TestResult {
        let harness = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = sandbox_context(harness.path(), vec![Permission::ReadWorkspace])?;
        for name in PROCESS_TOOL_NAMES {
            let message = expect_error(run(&context, name, json!({ "pids": [1] }))?)?;
            assert!(message.contains("ExecuteProcess"), "{name}: {message}");
        }
        Ok(())
    }
}
