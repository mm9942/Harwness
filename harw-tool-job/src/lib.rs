//! `harw-tool-job` — eingebautes Job-System für lang laufende Prozesse
//! (Plan R9, Teil F): Builds, Paket-Restores, Testläufe laufen als Job statt
//! in `tmux`, und der besitzende Agent erfährt zuverlässig, was läuft, wie
//! weit es ist und wie es endete.
//!
//! # Werkzeuge ([`JobToolProvider`])
//! - `job.start {command|argv, cwd?, name, env?, notify_every_secs?}` → `job_id`
//! - `job.status {job_id}`
//! - `job.logs {job_id, stream?, tail?, since_line?, grep?}`
//! - `job.stop {job_id, signal?}` — TERM (bzw. INT/HUP/KILL) an die ganze
//!   Prozessgruppe, nach der Gnadenfrist SIGKILL (kein `ExecuteProcess`
//!   nötig: nur eigene Jobs bzw. die der Nachfahren)
//! - `job.list {kind?}` — ohne `kind` nur die Übersicht je Art mit Zählern
//!   pro Zustand; mit `kind` die Zeilen dieser Art
//! - `job.suspend {job_id, finding_id?}` / `job.resume {job_id, finding_id?}`
//!   (PL-100 WP 3.5) — friert die eigene, von der Runtime bewiesene
//!   Job-cgroup ein bzw. taut sie auf ([`JobFreezer`]); dieselbe
//!   Besitzprüfung wie `job.stop`, Nachfrage über `ALWAYS_ASK_TOOLS` der
//!   Montage; `finding_id` (UUIDv4) nur für Log und Ergebnis. Einen Freeze,
//!   den harw nicht vermerkt hat, übernimmt und hebt harw nie auf, auch
//!   keine Warden-Eindämmung, die nach harws Anhalten dazukam
//!   ([`ContainmentHolds`], geprüft vor und nach dem Auftauen, nach
//!   bestem Bemühen unter der geteilten Sperre [`ContainmentLease`]);
//!   `job.suspend` friert erst ein, wenn die Absicht dauerhaft in
//!   `meta.json` vermerkt ist (`fsync` der Datei, `rename`, danach `fsync`
//!   des Job-Verzeichnisses) und eine erneute Prüfung direkt davor keinen
//!   Freeze außerhalb von harw zeigt, und vermerkt danach ebenso
//!   dauerhaft, dass der Freeze harws eigener ist ([`SuspendPhase`]).
//!   Nur ein so belegtes
//!   Anhalten (`applied`) taut `job.resume` auf, auch nach einem Neustart;
//!   eines, von dem nur die Absicht vermerkt ist (`intent`, auch ältere
//!   Einträge ohne Phase), ist ungeklärt: `job.resume` lehnt ab
//!   ([`JobError::SuspensionUnresolved`]), ein erneutes `job.suspend` friert
//!   nur eine nicht eingefrorene cgroup selbst ein und klärt es so;
//!   `job.stop` beendet einen angehaltenen Job eingefroren (SIGKILL).
//!   Haltezeit zählt nicht als aktive Laufzeit (Wanduhr-Semantik in
//!   [`model`]).
//!
//! There is deliberately no blocking wait tool: delegated work runs only in
//! the background; progress and end arrive as notifications (see "Meldungen")
//! and `job.status` gives a non-blocking snapshot.
//!
//! # Rechte
//! `job.start` läuft über denselben Weg wie `shell.exec`
//! ([`ShellJobLauncher`] → `harw_tool_shell::ShellToolProvider::prepare_background_launch`):
//! sudo-Verbot, `ExecuteProcess`, Sandbox/Host-Lease/Permit. Steuern dürfen
//! nur Erzeuger und Vorfahren ([`JobOwner`], [`JobLineage`]).
//!
//! # Ablage
//! `<state>/jobs/<job_id>/{stdout.log, stderr.log, meta.json}`; Logs und
//! Metadaten überleben das Ende des Agenten und von harw. Beim nächsten
//! Start lädt [`JobManager::new`] frühere Jobs (`detached`, wenn der Prozess
//! noch lebt **und** seine Identität passt, sonst `unknown`; eine
//! wiederverwendete PID wird nie signalisiert).
//!
//! # Meldungen
//! [`JobEvent`]s (Start, gedrosselter Fortschritt, entprellte Fehlerzeilen,
//! Hinweise, Ende mit Exit-Code/Dauer/letzten 20 Zeilen) gehen an einen
//! [`JobNotifier`], den die Montage implementiert. Die Montage stellt das
//! Ende zu wie eine Nachricht: in das Postfach des laufenden Besitzers
//! (gelesen an seiner nächsten Runden-Grenze) bzw. an die Wurzel, wo es im
//! Leerlauf einen Auto-Turn auslöst (`harw-runtime` `job_wiring`).
//!
//! # Herkunft
//! [`JobOrigin`] (Aufruf-Id und Werkzeug des startenden Aufrufs) steht in
//! `meta.json` und im `Started`-Ereignis; `job.start` setzt sie aus dem
//! Werkzeugaufruf. Typisiert (W20-A) als [`ManagedJobOrigin`]
//! (`AgentChild`, `Tool`, `Operator`): das Kind-Backend setzt `AgentChild`;
//! [`JobMeta::resolved_origin`] liest ältere Einträge (`Tool` aus den
//! R18-Feldern, sonst unbekannt).
//!
//! # Module
//! - [`model`] — [`JobId`], [`JobState`], [`SuspendPhase`], [`JobOwner`],
//!   [`JobMeta`], [`JobStatus`]
//! - [`progress`] — reine Fortschritts-/Fehlererkennung
//! - [`throttle`] — reine Drosselung der Meldungen
//! - [`event`] — [`JobEvent`], [`JobNotifier`] und Standard-Notifier
//! - [`logs`] — Mitlesen und begrenzte Abfragen der Logdateien
//! - [`procfs`] — [`JobSignal`]; intern Prozessidentität und Signale an
//!   Prozessgruppen (Linux über `harw-job-linux`: pidfd, Wiederherstellungs-
//!   identität)
//! - [`launcher`] — [`JobLauncher`], [`ShellJobLauncher`]
//! - [`manager`] — [`JobManager`]
//! - [`freeze`] — [`JobFreezer`], [`ContainmentHolds`],
//!   [`ContainmentLease`], [`FreezeError`] (`CgroupFreezer` und
//!   `MarkerDirHolds` unter Linux) für `job.suspend`/`job.resume`
//! - [`tools`] — [`JobToolProvider`]
//!
//! Keine `tmux`-Abhängigkeit.

#![forbid(unsafe_code)]

pub mod event;
pub mod freeze;
pub mod launcher;
pub mod logs;
pub mod manager;
pub mod model;
pub mod procfs;
pub mod progress;
pub mod throttle;
pub mod tools;

pub use event::{
    ChannelNotifier, JobEvent, JobNotification, JobNotifier, NoopNotifier, RecordingNotifier,
    format_duration,
};
pub use freeze::{
    CONTAINMENT_HOLDS_DIR, CONTAINMENT_OWNER_EVIDENCE, ContainmentHolds, ContainmentLease,
    FreezeError, JobFreezer,
};
#[cfg(target_os = "linux")]
pub use freeze::{CgroupFreezer, MarkerDirHolds};
pub use launcher::{JobLauncher, LaunchFuture, PreparedJob, ShellJobLauncher};
pub use logs::{LogQuery, LogSlice};
#[cfg(target_os = "linux")]
pub use manager::WorkerProcessBinding;
pub use manager::{
    Caller, DEFAULT_MAX_PIPED_LINE_BYTES, DetachSummary, JobError, JobManager, JobManagerConfig,
    JobOrigin, PipedJob, PipedLineError, StartRequest, SuspendOutcome, SuspendTransition,
};
pub use model::{
    JobId, JobMeta, JobOwner, JobProcessIdentity, JobState, JobStatus, ManagedJobOrigin,
    SuspendPhase,
};
pub use procfs::JobSignal;
pub use progress::{
    ProgressSnapshot, ProgressSource, ProgressTracker, ProgressUpdate, Severity, detect_progress,
    detect_severity,
};
pub use throttle::{ErrorBatch, NotifyThrottle, ProgressKey, ThrottleConfig};
pub use tools::{
    FnLineage, JOB_CONTROL_TOOLS, JOB_LIST_TOOL, JOB_LOGS_TOOL, JOB_READ_TOOLS, JOB_RESUME_TOOL,
    JOB_START_TOOL, JOB_STATUS_TOOL, JOB_STOP_TOOL, JOB_SUSPEND_TOOL, JOB_TOOL_NAMES, JobLineage,
    JobToolProvider, NoLineage, job_start_command_text, job_tools, shell_quote,
};

#[cfg(test)]
mod test_support;

// Golden-Test der Provider-Oberfläche (vor/nach der `tool_provider!`-Migration).
#[cfg(test)]
mod provider_golden;
