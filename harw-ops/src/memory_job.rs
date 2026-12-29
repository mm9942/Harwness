//! `memory_maintenance` — Gedächtnis-Wartung als Job der Job-Infrastruktur.
//!
//! # Verantwortungsbereich
//! Konsolidieren, Vergessen, Promotion nach Global und der Startup-Sweep laufen
//! nie im Aufrufer-Pfad, sondern als dauerhafter Job der Art
//! [`MEMORY_MAINTENANCE_JOB_KIND`] (`JobKind::Custom`) im [`JobStore`]. Dieses
//! Modul enthält die drei Teile, die alle Verbraucher teilen:
//!
//! - [`MemoryMaintenanceSpec`] — die Job-Payload (Operation, aufgelöste
//!   absolute Wurzeln, Frist in Sekunden);
//! - [`admit_memory_maintenance`] — legt den `Ready`-Job an und gibt dessen
//!   Id sofort zurück (der `/memory`-Befehl und der Startup-Sweep der
//!   Runtime nutzen genau diese Funktion);
//! - [`execute_memory_maintenance`] — der Handler-Kern, den der Job-Worker
//!   (`harw-cli`) und der In-Prozess-Sweep der Runtime aufrufen. Er ruft die
//!   fristgebundenen Operationen von `harw-memory` auf (die ihren
//!   `ConsolidationLock` selbst halten) und meldet Fristablauf als
//!   [`MaintenanceFailure::TimedOut`].
//!
//! # Frist
//! Die Frist stammt aus der Job-Payload (`deadline_secs`, Vorgaben aus
//! `[memory]`: 30 s Konsolidieren/Vergessen/Promotion, 120 s Sweep) und
//! beginnt mit der Ausführung, nicht mit dem Einreihen. Ablauf heißt Abbruch
//! ohne Teilzustand (die Operationen prüfen vor ihrem Commit-Punkt); der Job
//! wird als `Failed` mit Grund `timed_out: …` abgeschlossen.
//!
//! # Fristablauf und Abbruch
//! Fristablauf ist ein typisierter Grund auf `Failed`
//! ([`harw_job_runtime::JobOutcome::timed_out`], Disposition `timed_out`;
//! die Drahtform bleibt `failed` + `timed_out: …`, siehe
//! [`harw_job_runtime::TIMED_OUT_REASON_PREFIX`]). Ein Operator-Abbruch ist
//! davon unterscheidbar: [`MaintenanceFailure::Cancelled`] →
//! `JobOutcome::Cancelled`. Der Abbruch ist kooperativ: ein
//! [`harw_memory::consolidation::CancelFlag`] hängt an der `Deadline` und wird
//! an jeder Prüfstelle zwischen den Schritten gelesen
//! ([`execute_memory_maintenance_with_cancel`]); [`run_memory_maintenance_job`]
//! ist der gemeinsame asynchrone Treiber (Worker und In-Prozess-Ausführer).
//!
//! # Projektgedächtnis
//! [`MemoryMaintenanceSpec::origin`] steht nur bei isolierten Projekten in der
//! Payload: [`admit_memory_maintenance`] setzt sie aus dem Datensatz des Anteils
//! und entfernt sie sonst. Ohne Angabe bleibt die Herkunft unbekannt, nie
//! allgemein. Liegt die Projekt-Wurzel im Anteil eines isolierten Projekts,
//! prüft der Handler vor jedem Schreiben den Datensatz des Anteils: er muss
//! aktiv sein und zur Herkunft passen, und der Job darf keine globale Wurzel
//! nennen. Ein inzwischen gelöschter Anteil bekommt so nichts mehr. Fehlertexte
//! nennen den Pfad des Anteils nicht.
//!
//! # Zugehörigkeit aller Jobarten zu einem Anteil
//! Der Anteil eines Jobs folgt allein aus dem Ledger, in dem er steht: Jobs
//! eines isolierten Projekts liegen unter `<anteil>/jobs`, alle anderen außerhalb
//! jedes Anteils. Kein Argument wählt ihn. Einreihen und Lauf prüfen, dass die
//! Pfade der Payload zu diesem Ledger gehören. [`JobMemory`] löst zusätzlich den
//! Kontext des Jobs neu auf und wird vor dem Start, jedem Modellaufruf und jedem
//! Schreiben gefragt.
//!
//! # Arbeit mit freigegebenem Wissen
//! Hat eine Unterhaltung einen freigegebenen Anteil gelesen, wird ihre
//! Hintergrundarbeit als [`RELEASED_SOURCE_JOB_KIND`] eingereiht: dieselbe Arbeit
//! mit Quelle, Anteil und Freigabestand ([`wrap_released_source`]). Ältere Worker
//! kennen die Art nicht und lassen den Job liegen. [`effective_job`] liefert die
//! enthaltene Arbeit.

use std::borrow::Cow;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_home::{
    MemoryRequest, ProjectMemoryContext, ProjectMemoryState, ProjectRecord, ProjectRegistry,
    ReadGrant, RegistryState, ReleasedSource, ResolvedHomeContext, SessionBinding, UiaPrincipal,
    UnavailableReason,
};
use harw_job_runtime::{
    Budget, Job, JobKind, JobOutcome, JobScope, JobState, RetryPolicy, StoredJob, WorkId,
};
use harw_memory::capture::consolidate_memories_with_origin;
use harw_memory::consolidation::{CancelFlag, ConsolidationError, Deadline};
use harw_memory::promote::{GlobalPromotionError, promote_fact_to_global};
use harw_memory::{
    FactScope, FactStore, OriginLabel, PartId, PartRecord, PartState, ProjectId, ProjectPartStore,
};
use harw_operations::{OpContext, OpError, OpOutput};
use harw_session_store::JobStore;
use harw_types::{ApprovalActor, Principal};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

/// [`JobKind::Custom`]-Name der Gedächtnis-Wartungsjobs.
pub const MEMORY_MAINTENANCE_JOB_KIND: &str = "memory_maintenance";
/// Schema-Version der Payload [`MemoryMaintenanceSpec`].
pub const MEMORY_MAINTENANCE_SCHEMA_VERSION: u32 = 1;
/// Präfix des Fehlergrunds bei Fristablauf (siehe Moduldoku).
pub const TIMED_OUT_REASON_PREFIX: &str = harw_job_runtime::TIMED_OUT_REASON_PREFIX;
/// Höchstzahl Ausführungsversuche: eine Wartung wird nie automatisch
/// wiederholt (der Aufrufer reiht sie bei Bedarf neu ein).
const MAINTENANCE_MAX_ATTEMPTS: u32 = 1;

/// Betroffene Fakt-Wurzel einer Konsolidierung.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceScope {
    /// `<projekt>/.harw/memories`.
    Project,
    /// `<profil>/memories`.
    Global,
}

impl MaintenanceScope {
    fn fact_scope(self) -> FactScope {
        match self {
            Self::Project => FactScope::Project,
            Self::Global => FactScope::Global,
        }
    }
}

/// Die Wartungsoperation eines Jobs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum MemoryMaintenanceOp {
    /// Konsolidierung (`consolidate_memories_with_origin`) einer Wurzel.
    Consolidate {
        /// Zu konsolidierende Wurzel.
        scope: MaintenanceScope,
    },
    /// Startup-Sweep: Konsolidierung der Projekt-Wurzel, liegengebliebene
    /// `_incoming`-Kandidaten nach einem Absturz nachholen.
    Sweep,
    /// Fakt `name` aus Projekt und Global löschen, wo er existiert.
    Forget {
        /// Fakt-Name.
        name: String,
    },
    /// Projekt-Fakt `name` in den globalen Scope kopieren
    /// (`promote_fact_to_global`).
    PromoteToGlobal {
        /// Fakt-Name.
        name: String,
    },
}

impl MemoryMaintenanceOp {
    /// Kurzname für Berichte und Logs.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Consolidate { .. } => "consolidate",
            Self::Sweep => "sweep",
            Self::Forget { .. } => "forget",
            Self::PromoteToGlobal { .. } => "promote_to_global",
        }
    }
}

/// Payload eines `memory_maintenance`-Jobs.
///
/// # Beschreibung
/// Alle Pfade sind beim Einreihen serverseitig aufgelöste, absolute
/// Fakt-Wurzeln; der Job-Worker kennt weder Projekt-Erkennung noch Sitzung.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryMaintenanceSpec {
    /// Siehe [`MEMORY_MAINTENANCE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Die Operation.
    pub operation: MemoryMaintenanceOp,
    /// Projekt-Fakt-Wurzel (`…/.harw/memories`), falls aufgelöst.
    pub project_root: Option<PathBuf>,
    /// Globale Fakt-Wurzel (`<profil>/memories`), falls aufgelöst.
    pub global_root: Option<PathBuf>,
    /// Herkunftsbezeichnung für `promoted_from:` (Projektname).
    pub project_label: String,
    /// Frist der Ausführung in Sekunden (aus `[memory]`).
    pub deadline_secs: u64,
    /// Verfallsfenster der Konsolidierung (`[memory] max_unused_days`).
    pub max_unused_days: i64,
    /// Projekt, dessen Herkunft neue Projekt-Fakten tragen; nur bei isolierten
    /// Projekten gesetzt ([`admit_memory_maintenance`]), sonst unbekannt.
    // Nie als `null` schreiben: ältere Worker lehnen unbekannte Felder ab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ProjectId>,
}

impl MemoryMaintenanceSpec {
    /// Spezifikation mit den Vorgaben für Label und Verfallsfenster.
    #[must_use]
    pub fn new(op: MemoryMaintenanceOp, deadline_secs: u64) -> Self {
        Self {
            schema_version: MEMORY_MAINTENANCE_SCHEMA_VERSION,
            operation: op,
            project_root: None,
            global_root: None,
            project_label: "project".to_owned(),
            deadline_secs,
            max_unused_days: harw_memory::capture::DECAY_MAX_UNUSED_DAYS,
            origin: None,
        }
    }
}

/// Grund, aus dem [`execute_memory_maintenance`] keinen Erfolg meldet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaintenanceFailure {
    /// Die Frist ist abgelaufen; der Bestand ist unverändert.
    TimedOut(String),
    /// Ein Operator hat abgebrochen; der Bestand ist unverändert.
    Cancelled(String),
    /// Jeder andere Fehlschlag (ungültige Payload, Lock, I/O, Ablehnung).
    Failed(String),
}

impl MaintenanceFailure {
    /// Der Text für den Job-Ausgang; Fristablauf beginnt mit
    /// [`TIMED_OUT_REASON_PREFIX`].
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::TimedOut(detail) => format!("{TIMED_OUT_REASON_PREFIX}: {detail}"),
            Self::Cancelled(detail) | Self::Failed(detail) => detail.clone(),
        }
    }

    /// `true` bei Fristablauf.
    #[must_use]
    pub fn is_timed_out(&self) -> bool {
        matches!(self, Self::TimedOut(_))
    }

    /// `true` bei Abbruch.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled(_))
    }

    /// Der Job-Ausgang: `timed_out` (typisiert auf `Failed`), `Cancelled`
    /// oder `Failed`.
    #[must_use]
    pub fn into_outcome(self) -> JobOutcome {
        match self {
            Self::TimedOut(detail) => JobOutcome::timed_out(detail),
            Self::Cancelled(detail) => JobOutcome::Cancelled { reason: detail },
            Self::Failed(reason) => JobOutcome::Failed { reason },
        }
    }
}

/// `true` für `JobKind::Custom("memory_maintenance")`.
#[must_use]
pub fn is_memory_maintenance_kind(kind: &JobKind) -> bool {
    matches!(kind, JobKind::Custom(name) if name == MEMORY_MAINTENANCE_JOB_KIND)
}

/// Legt einen `Ready`-Job für `spec` im `jobs`-Store an und gibt seine Id
/// zurück. Blockiert nicht und führt nichts aus.
///
/// # Beschreibung
/// Die Herkunft der Payload folgt aus dem Anteil der Projekt-Wurzel; eine
/// gewöhnliche Wurzel bekommt keine.
///
/// # Errors
/// Eine Beschreibung, wenn die Payload nicht serialisierbar ist, die Frist
/// `0` ist, eine Wurzel nicht zu diesem Ledger gehört, der Anteil nicht nutzbar
/// ist oder der Store den Job ablehnt.
pub fn admit_memory_maintenance(
    jobs: &JobStore,
    scope: JobScope,
    spec: &MemoryMaintenanceSpec,
) -> Result<WorkId, String> {
    if spec.deadline_secs == 0 {
        return Err("deadline_secs muss größer als 0 sein".to_owned());
    }
    require_own_roots(spec, jobs).map_err(|error| error.to_string())?;
    let spec = MemoryMaintenanceSpec {
        origin: own_part(spec)
            .map_err(|failure| failure.reason())?
            .map(|part| part.project),
        ..spec.clone()
    };
    let now = Timestamp::now();
    let wall = SignedDuration::from_secs(i64::try_from(spec.deadline_secs).unwrap_or(i64::MAX));
    let mut job = Job::new(
        WorkId::new(),
        JobKind::Custom(MEMORY_MAINTENANCE_JOB_KIND.to_owned()),
        Budget {
            max_tokens: None,
            max_wall: Some(wall),
            max_tool_calls: None,
        },
        RetryPolicy {
            max_attempts: MAINTENANCE_MAX_ATTEMPTS,
            base_delay: SignedDuration::from_secs(30),
            factor: 2.0,
            max_delay: SignedDuration::from_secs(300),
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now).map_err(|error| error.to_string())?;
    let input = serde_json::to_value(&spec).map_err(|error| error.to_string())?;
    let work_id = job.id.clone();
    let record = StoredJob {
        job,
        scope,
        input,
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    };
    jobs.admit(&record).map_err(|error| error.to_string())?;
    Ok(work_id)
}

/// Reiht die Operation aus dem `/memory`-Befehl ein und kehrt sofort mit der
/// Job-Id zurück (nicht blockierend). Status und Abbruch laufen über die
/// vorhandenen Job-Werkzeuge.
///
/// Im Ledger eines Anteils wird zuerst dessen Datensatz angelegt, falls er noch
/// fehlt: ein Ledger ohne ihn ließe den Anteil als beschädigt gelten.
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein Job-Store im Kontext, oder der Anteil ist
///   nicht nutzbar.
/// - [`OpError::Execution`]: der Job gehört nicht in dieses Ledger, oder der
///   Store lehnt ihn ab.
pub(crate) fn enqueue_memory_maintenance(
    ctx: &OpContext,
    spec: &MemoryMaintenanceSpec,
) -> Result<OpOutput, OpError> {
    let jobs = ctx.service::<Arc<JobStore>>().ok_or_else(|| {
        OpError::NotAvailable("kein dauerhafter Job-Store konfiguriert".to_owned())
    })?;
    let submitter = ctx.service::<Principal>().map_or_else(
        || "memory-op".to_owned(),
        |principal| principal.id().to_owned(),
    );
    let binding = ctx.sandbox().workspace();
    let scope = JobScope::new(
        binding.tenant().clone(),
        binding.workspace().clone(),
        ApprovalActor::Operator { id: submitter },
    );
    let refused = |error: String| {
        OpError::Execution(format!(
            "Gedächtnis-Job konnte nicht eingereiht werden: {error}"
        ))
    };
    if is_part_ledger(jobs) {
        require_own_roots(spec, jobs).map_err(|error| refused(error.to_string()))?;
        if let Some(memory) = crate::project_memory::resolve(ctx)? {
            memory.prepare_part()?;
        }
    }
    let work_id = admit_memory_maintenance(jobs, scope, spec).map_err(refused)?;
    let label = spec.operation.label();
    Ok(OpOutput {
        text: format!(
            "Gedächtnis-Job {work_id} ({label}) eingereiht, Frist {} s. Status und Abbruch über \
             die Job-Werkzeuge (job status / job cancel).",
            spec.deadline_secs
        ),
        data: Some(serde_json::json!({
            "job_id": work_id.as_str(),
            "kind": MEMORY_MAINTENANCE_JOB_KIND,
            "op": label,
            "deadline_secs": spec.deadline_secs,
        })),
    })
}

/// Führt die Wartungsoperation synchron bis zum Ende oder bis zur Frist aus.
///
/// # Beschreibung
/// Reiner Handler-Kern: blockierend (Dateisystem, Lock-Wartezeit bis zur
/// Frist) — der Aufrufer (Job-Worker) führt ihn in `spawn_blocking` bzw. auf
/// einem eigenen Thread aus. Die Frist beginnt hier. Jeder Fehler, der nach
/// abgelaufener Frist auftritt, zählt als [`MaintenanceFailure::TimedOut`]
/// (die zugrunde liegenden Operationen brechen vor ihrem Commit-Punkt ab und
/// lassen den Bestand unverändert).
///
/// # Errors
/// [`MaintenanceFailure`].
pub fn execute_memory_maintenance(
    spec: &MemoryMaintenanceSpec,
) -> Result<serde_json::Value, MaintenanceFailure> {
    execute_memory_maintenance_with_cancel(spec, &CancelFlag::new())
}

/// Wie [`execute_memory_maintenance`], zusätzlich kooperativ abbrechbar:
/// `cancel` wird zwischen den Schritten (und beim Warten auf den Lock)
/// geprüft. Ein Abbruch endet als [`MaintenanceFailure::Cancelled`], ein
/// Fristablauf als [`MaintenanceFailure::TimedOut`]; beide lassen den
/// Bestand unverändert (Abbruch gewinnt, wenn beides zutrifft).
///
/// # Errors
/// [`MaintenanceFailure`].
pub fn execute_memory_maintenance_with_cancel(
    spec: &MemoryMaintenanceSpec,
    cancel: &CancelFlag,
) -> Result<serde_json::Value, MaintenanceFailure> {
    if spec.schema_version != MEMORY_MAINTENANCE_SCHEMA_VERSION {
        return Err(MaintenanceFailure::Failed(format!(
            "unbekannte Payload-Version {}",
            spec.schema_version
        )));
    }
    for root in [&spec.project_root, &spec.global_root]
        .into_iter()
        .flatten()
    {
        if !root.is_absolute() {
            return Err(MaintenanceFailure::Failed(
                "Fakt-Wurzeln müssen absolute Pfade sein".to_owned(),
            ));
        }
    }
    if spec.deadline_secs == 0 {
        return Err(MaintenanceFailure::Failed(
            "deadline_secs muss größer als 0 sein".to_owned(),
        ));
    }
    let deadline =
        Deadline::after(Duration::from_secs(spec.deadline_secs)).with_cancel(cancel.clone());
    let result = run_op(spec, deadline.clone());
    match result {
        Err(MaintenanceFailure::Failed(detail)) if deadline.cancelled() => {
            Err(MaintenanceFailure::Cancelled(detail))
        }
        Err(MaintenanceFailure::Failed(detail)) if deadline.expired() => {
            Err(MaintenanceFailure::TimedOut(detail))
        }
        other => other,
    }
}

/// Wie oft der Treiber den Job-Store auf einen Abbruch abfragt.
pub(crate) const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(150);
/// Zusätzliche Wartezeit über die Frist hinaus, bevor ein hängender
/// blockierender Thread als zeitüberschritten aufgegeben wird.
pub(crate) const BLOCKING_GRACE: Duration = Duration::from_secs(5);

/// Ob der Store den Job als abgebrochen führt (Abbruch vor/während des Laufs).
pub(crate) fn store_says_cancelled(store: &JobStore, work_id: &WorkId) -> bool {
    store
        .get(work_id)
        .is_ok_and(|record| record.job.state == JobState::Cancelled)
}

/// Gemeinsamer asynchroner Treiber der Wartung: Worker (`harw serve`) und
/// In-Prozess-Ausführer der Runtime rufen genau diesen Pfad auf, beide unter
/// dem `DurableJobRunner` (ein Claim, Lease, Heartbeat, Commit).
///
/// # Beschreibung
/// Der Handler-Kern läuft in `spawn_blocking`. Ein Abbruch erreicht ihn auf
/// zwei Wegen, die beide dasselbe [`CancelFlag`] setzen: das Signal
/// `cancel_signal` (Lease-Verlust/Registry-Abbruch des Runners) und eine
/// Abfrage des Job-Stores alle 150 ms (ein Operator-`cancel` setzt den
/// Zustand `Cancelled`, bevor der Heartbeat es bemerkt). Der Kern prüft das
/// Flag zwischen den Schritten und bricht ohne Teilzustand ab.
///
/// # Rückgabe
/// `Succeeded`, `Cancelled` (Abbruch), `Failed` mit `timed_out: …`
/// (Fristablauf, auch wenn der blockierende Thread die Frist um
/// [`BLOCKING_GRACE`] überschreitet) oder `Failed`, auch wenn eine Wurzel nicht
/// zum Ledger `store` gehört.
pub async fn run_memory_maintenance_job<F>(
    spec: MemoryMaintenanceSpec,
    work_id: WorkId,
    store: Arc<JobStore>,
    cancel_signal: F,
) -> JobOutcome
where
    F: std::future::Future<Output = ()> + Send,
{
    if store_says_cancelled(&store, &work_id) {
        return JobOutcome::Cancelled {
            reason: "cancelled before the memory maintenance started".to_owned(),
        };
    }
    if let Err(error) = require_own_roots(&spec, &store) {
        return MaintenanceFailure::Failed(error.to_string()).into_outcome();
    }
    let flag = CancelFlag::new();
    let wait = Duration::from_secs(spec.deadline_secs).saturating_add(BLOCKING_GRACE);
    let label = spec.operation.label();
    let thread_flag = flag.clone();
    let blocking = tokio::task::spawn_blocking(move || {
        execute_memory_maintenance_with_cancel(&spec, &thread_flag)
    });
    let hard_stop = tokio::time::sleep(wait);
    let mut ticker = tokio::time::interval(CANCEL_POLL_INTERVAL);
    tokio::pin!(blocking, hard_stop, cancel_signal);
    let mut signal_seen = false;
    let joined = loop {
        tokio::select! {
            joined = &mut blocking => break Some(joined),
            () = &mut cancel_signal, if !signal_seen => {
                signal_seen = true;
                flag.cancel();
            }
            _ = ticker.tick() => {
                if store_says_cancelled(&store, &work_id) {
                    flag.cancel();
                }
            }
            () = &mut hard_stop => break None,
        }
    };
    match joined {
        Some(Ok(Ok(result))) => JobOutcome::Succeeded { result },
        Some(Ok(Err(failure))) => {
            tracing::warn!(work_id = %work_id.as_str(), op = label, reason = %failure.reason(), "memory maintenance ended without success");
            failure.into_outcome()
        }
        Some(Err(join_error)) => {
            tracing::warn!(work_id = %work_id.as_str(), op = label, error = %join_error, "memory maintenance task failed");
            JobOutcome::Failed {
                reason: "memory maintenance task failed".to_owned(),
            }
        }
        None => {
            flag.cancel();
            MaintenanceFailure::TimedOut("the maintenance did not finish in time".to_owned())
                .into_outcome()
        }
    }
}

/// Der Anteil eines isolierten Projekts, in dem die Projekt-Wurzel liegt.
struct OwnPart {
    dir: PathBuf,
    project: ProjectId,
}

/// Erkennt `dir` als Verzeichnis `<basis>/project-parts/<PartId>`: Speicherwurzel
/// und Kennung.
fn part_at(dir: &Path) -> Option<(&Path, PartId)> {
    let part = PartId::parse(dir.file_name()?.to_str()?).ok()?;
    let parts_root = dir.parent()?;
    let base = parts_root.parent()?;
    (harw_home::project_parts_dir(base) == parts_root).then_some((parts_root, part))
}

/// Zerlegt `<basis>/project-parts/<PartId>/<…>` in Anteil, Speicherwurzel und
/// Kennung; `None` für jede andere Fakt-Wurzel.
fn part_of(memories: &Path) -> Option<(&Path, &Path, PartId)> {
    let dir = memories.parent()?;
    let (parts_root, part) = part_at(dir)?;
    Some((dir, parts_root, part))
}

/// Ob `path` ein Anteil ist oder in beliebiger Tiefe in einem liegt.
pub(crate) fn inside_part(path: &Path) -> bool {
    let within = |path: &Path| path.ancestors().any(|dir| part_at(dir).is_some());
    // Ein neues Verzeichnis besteht noch nicht: Verknüpfungen löst der nächste
    // bestehende Ordner auf, der Rest wird angehängt.
    let resolve = |dir: &Path| {
        let rest = path.strip_prefix(dir).ok()?;
        Some(std::fs::canonicalize(dir).ok()?.join(rest))
    };
    within(path)
        || path
            .ancestors()
            .find_map(resolve)
            .is_some_and(|real| within(&real))
}

/// Ob `path` ein `..` enthält; ein solcher Pfad sagt nicht, wo er liegt.
fn climbs(path: &Path) -> bool {
    path.components()
        .any(|part| matches!(part, Component::ParentDir))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

/// Ob beide Pfade denselben Eintrag desselben Verzeichnisses nennen; der
/// Eintrag selbst muss nicht bestehen.
fn same_entry(a: &Path, b: &Path) -> bool {
    a == b
        || (a.file_name().is_some()
            && a.file_name() == b.file_name()
            && a.parent()
                .zip(b.parent())
                .is_some_and(|(a, b)| same_dir(a, b)))
}

/// Der Anteil, dessen Ledger `jobs` ist; `None` außerhalb jedes Anteils.
///
/// # Errors
/// [`JobMemoryError::WrongLedger`] für ein Ledger tiefer in einem Anteil.
fn ledger_part(jobs: &JobStore) -> Result<Option<(&Path, &Path, PartId)>, JobMemoryError> {
    match part_of(jobs.root()) {
        Some(part) => Ok(Some(part)),
        None if inside_part(jobs.root()) => Err(JobMemoryError::WrongLedger),
        None => Ok(None),
    }
}

/// Ob `jobs` in einem Anteil liegt.
pub(crate) fn is_part_ledger(jobs: &JobStore) -> bool {
    !matches!(ledger_part(jobs), Ok(None))
}

/// Prüft ohne Projektauflösung, dass `root` zum Ledger `jobs` gehört.
///
/// # Beschreibung
/// Im Ledger eines Anteils muss `root` direkt in genau diesem Anteil liegen. Ein
/// gewöhnliches Ledger nimmt jede Wurzel außerhalb aller Anteile an, auch keine.
///
/// # Errors
/// [`JobMemoryError::WrongLedger`].
pub(crate) fn require_own_ledger(
    root: Option<&Path>,
    jobs: &JobStore,
) -> Result<(), JobMemoryError> {
    let owned = match (ledger_part(jobs)?, root) {
        (_, Some(root)) if climbs(root) => false,
        (Some((ledger, _, own)), Some(root)) => {
            part_of(root).is_some_and(|(dir, _, part)| part == own && same_dir(dir, ledger))
        }
        (Some(_), None) => false,
        (None, root) => !root.is_some_and(inside_part),
    };
    if owned {
        Ok(())
    } else {
        Err(JobMemoryError::WrongLedger)
    }
}

/// [`require_own_ledger`] für beide Wurzeln einer Wartung.
fn require_own_roots(spec: &MemoryMaintenanceSpec, jobs: &JobStore) -> Result<(), JobMemoryError> {
    require_own_ledger(spec.project_root.as_deref(), jobs)?;
    match spec.global_root.as_deref() {
        Some(root) => require_own_ledger(Some(root), jobs),
        None => Ok(()),
    }
}

/// Der Datensatz des Anteils, falls er aktiv ist. Legt nie etwas an: `create`
/// nähme einen gelöschten Anteil wieder in Betrieb.
pub(crate) fn active_part(parts_root: &Path, part: &PartId) -> Option<PartRecord> {
    ProjectPartStore::new(parts_root)
        .load(part)
        .ok()
        .flatten()
        .filter(|record| record.state() == PartState::Active)
}

/// [`active_part`] für den Anteil, in dessen Ledger ein Job steht; ein
/// gewöhnliches Ledger braucht keinen.
///
/// # Errors
/// [`JobMemoryError::WrongLedger`] oder [`JobMemoryError::Unavailable`].
pub(crate) fn require_active_ledger(jobs: &JobStore) -> Result<(), JobMemoryError> {
    match ledger_part(jobs)? {
        Some((_, parts_root, part)) if active_part(parts_root, &part).is_none() => {
            Err(JobMemoryError::Unavailable)
        }
        _ => Ok(()),
    }
}

/// Speicherwurzel der Anteile, in denen die Leser der Sitzungen von `jobs`
/// verzeichnet sind.
///
/// # Errors
/// [`JobMemoryError::WrongLedger`] oder [`JobMemoryError::Unavailable`].
pub(crate) fn parts_root_of(jobs: &JobStore) -> Result<PathBuf, JobMemoryError> {
    if let Some((_, parts_root, _)) = ledger_part(jobs)? {
        return Ok(parts_root.to_path_buf());
    }
    let base = jobs.root().parent().ok_or(JobMemoryError::Unavailable)?;
    Ok(harw_home::project_parts_dir(base))
}

/// Ersetzt das Verzeichnis des Anteils, in dem `root` liegt; es enthält dessen
/// Kennung. Außerhalb eines Anteils bleibt der Text unverändert.
pub(crate) fn hide_part(root: &Path, text: String) -> String {
    match root.ancestors().find(|dir| part_at(dir).is_some()) {
        Some(dir) => text.replace(&dir.display().to_string(), "<Projektgedächtnis>"),
        None => text,
    }
}

/// Prüft den Anteil des Jobs erneut; `None` (ohne Dateizugriff) bei einem
/// gewöhnlichen Projekt.
///
/// # Errors
/// [`MaintenanceFailure::Failed`] mit festem Text, wenn der Anteil fehlt, nicht
/// aktiv oder nicht prüfbar ist, einem anderen Projekt gehört oder der Job auch
/// eine globale Wurzel nennt.
fn own_part(spec: &MemoryMaintenanceSpec) -> Result<Option<OwnPart>, MaintenanceFailure> {
    let Some((dir, parts_root, part)) = spec.project_root.as_deref().and_then(part_of) else {
        return Ok(None);
    };
    let refused = || {
        MaintenanceFailure::Failed(
            "das isolierte Projektgedächtnis ist für diesen Job nicht nutzbar".to_owned(),
        )
    };
    if spec.global_root.is_some() {
        return Err(refused());
    }
    let record = active_part(parts_root, &part)
        .filter(|record| {
            spec.origin
                .as_ref()
                .is_none_or(|origin| origin == record.project())
        })
        .ok_or_else(refused)?;
    Ok(Some(OwnPart {
        dir: dir.to_path_buf(),
        project: record.project().clone(),
    }))
}

fn run_op(
    spec: &MemoryMaintenanceSpec,
    deadline: Deadline,
) -> Result<serde_json::Value, MaintenanceFailure> {
    let Some(OwnPart { dir, project }) = own_part(spec)? else {
        return run_checked_op(spec, spec.origin.clone(), deadline);
    };
    run_checked_op(spec, Some(project), deadline).map_err(|failure| match failure {
        // Der Text geht ins Log und in den gespeicherten Job.
        MaintenanceFailure::Failed(detail) => MaintenanceFailure::Failed(hide_part(&dir, detail)),
        other => other,
    })
}

/// Führt die Operation aus; `origin` ist die Herkunft neuer Projekt-Fakten.
fn run_checked_op(
    spec: &MemoryMaintenanceSpec,
    origin: Option<ProjectId>,
    deadline: Deadline,
) -> Result<serde_json::Value, MaintenanceFailure> {
    match &spec.operation {
        MemoryMaintenanceOp::Consolidate { scope } => {
            let root = match scope {
                MaintenanceScope::Project => spec.project_root.as_deref(),
                MaintenanceScope::Global => spec.global_root.as_deref(),
            };
            consolidate(root, scope.fact_scope(), origin, spec, deadline)
        }
        MemoryMaintenanceOp::Sweep => consolidate(
            spec.project_root.as_deref(),
            FactScope::Project,
            origin,
            spec,
            deadline,
        ),
        MemoryMaintenanceOp::Forget { name } => {
            let output = crate::memory::forget_with_deadline(
                spec.project_root.clone(),
                spec.global_root.clone(),
                name,
                deadline.clone(),
            )
            .map_err(|error| MaintenanceFailure::Failed(error.to_string()))?;
            Ok(serde_json::json!({ "text": output.text }))
        }
        MemoryMaintenanceOp::PromoteToGlobal { name } => {
            let (Some(project_root), Some(global_root)) =
                (spec.project_root.as_deref(), spec.global_root.as_deref())
            else {
                return Err(MaintenanceFailure::Failed(
                    "Projekt- und globale Wurzel werden für die Promotion benötigt".to_owned(),
                ));
            };
            let store = FactStore::open(project_root, FactScope::Project)
                .map_err(|error| MaintenanceFailure::Failed(error.to_string()))?;
            let done = promote_fact_to_global(
                &store,
                global_root,
                name,
                &spec.project_label,
                time::OffsetDateTime::now_utc(),
                deadline,
            )
            .map_err(|error| match error {
                GlobalPromotionError::Deadline(detail) => interrupted(&detail),
                other => MaintenanceFailure::Failed(other.to_string()),
            })?;
            Ok(serde_json::json!({
                "fact": done.fact.name,
                "already_present": done.already_present,
                "sources": done.fact.sources,
            }))
        }
    }
}

// Abbruch oder Fristablauf einer Prüfstelle als typisierter Grund.
fn interrupted(detail: &harw_memory::consolidation::DeadlineExceeded) -> MaintenanceFailure {
    if detail.cancelled {
        MaintenanceFailure::Cancelled(detail.to_string())
    } else {
        MaintenanceFailure::TimedOut(detail.to_string())
    }
}

fn consolidate(
    root: Option<&Path>,
    scope: FactScope,
    origin: Option<ProjectId>,
    spec: &MemoryMaintenanceSpec,
    deadline: Deadline,
) -> Result<serde_json::Value, MaintenanceFailure> {
    let Some(root) = root else {
        return Err(MaintenanceFailure::Failed(format!(
            "keine Fakt-Wurzel für den Scope {scope} aufgelöst"
        )));
    };
    let label = match scope {
        FactScope::Project => origin.map(OriginLabel::Project),
        FactScope::Global => None,
    };
    consolidate_memories_with_origin(root, scope, deadline, spec.max_unused_days, label)
        .map(|report| {
            serde_json::json!({
                "merged": report.merged,
                "written": report.written,
                "deleted": report.deleted,
                "conflicts": report.conflicts,
            })
        })
        .map_err(|error| match error {
            ConsolidationError::Deadline(detail) => interrupted(&detail),
            other => MaintenanceFailure::Failed(other.to_string()),
        })
}

// -- Zugehörigkeit eines Jobs ----------------------------------------------

/// [`JobKind::Custom`]-Name von Arbeit, die freigegebenes Wissen anderer
/// isolierter Projekte enthalten kann.
pub const RELEASED_SOURCE_JOB_KIND: &str = "released_source_work";
/// Schema-Version der Payload [`ReleasedSourceWork`].
pub const RELEASED_SOURCE_SCHEMA_VERSION: u32 = 1;
/// Jobarten, die [`ReleasedSourceWork`] enthalten darf.
const WRAPPED_JOB_KINDS: [&str; 2] = [
    harw_plan_bridge::INTENT_CYCLE_JOB_KIND,
    crate::work_driver::WORK_DRIVER_JOB_KIND,
];

/// Ein freigegebener Anteil, aus dem die Unterhaltung gelesen hat.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasedSourceRef {
    /// Das Quellprojekt.
    pub project: ProjectId,
    /// Sein Anteil.
    pub part: PartId,
    /// Die Freigabe, unter der gelesen wurde.
    pub epoch: u64,
}

// Die Kennungen dürfen nicht in Logs stehen.
impl fmt::Debug for ReleasedSourceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReleasedSourceRef").finish_non_exhaustive()
    }
}

/// Payload eines [`RELEASED_SOURCE_JOB_KIND`]-Jobs: die eigentliche Arbeit und
/// die Quellen, ohne die sie nicht laufen darf.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasedSourceWork {
    /// Siehe [`RELEASED_SOURCE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// [`JobKind::Custom`]-Name der enthaltenen Arbeit.
    pub work_kind: String,
    /// Das lesende Projekt.
    pub reader: ProjectId,
    /// Die gelesenen Quellen, jede einmal.
    pub sources: Vec<ReleasedSourceRef>,
    /// Optional host stamp for same-session WorkDriver history. Neither a
    /// release nor permission to consolidate this job into model memory.
    #[serde(default, skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::work_driver::observations::decode_origin")]
    pub(crate) driver_origin: Option<crate::work_driver::observations::ReaderOrigin>,
    /// Payload der enthaltenen Arbeit.
    pub input: serde_json::Value,
}

impl fmt::Debug for ReleasedSourceWork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReleasedSourceWork")
            .field("schema_version", &self.schema_version)
            .finish_non_exhaustive()
    }
}

impl ReleasedSourceWork {
    /// Die Regeln, die beim Einreihen und bei jedem Lesen gelten.
    fn validate(&self) -> Result<(), JobMemoryError> {
        let repeated = self.sources.iter().enumerate().any(|(index, source)| {
            self.sources[..index]
                .iter()
                .any(|earlier| earlier.part == source.part)
        });
        // Persönliche Zyklen haben einen eigenen Starter und kein Gedächtnis.
        let personal = self
            .input
            .as_object()
            .is_some_and(|input| input.contains_key("personal_execution"));
        let valid = self.schema_version == RELEASED_SOURCE_SCHEMA_VERSION
            && WRAPPED_JOB_KINDS.contains(&self.work_kind.as_str())
            && (self.driver_origin.is_none() || self.work_kind == crate::work_driver::WORK_DRIVER_JOB_KIND)
            && !self.sources.is_empty()
            && !repeated
            && !self
                .sources
                .iter()
                .any(|source| source.project == self.reader)
            && !personal;
        if valid {
            Ok(())
        } else {
            Err(JobMemoryError::Malformed)
        }
    }
}

/// Warum ein Job nicht mit seinem Projektgedächtnis arbeiten darf. Die Texte
/// nennen weder Kennungen noch Pfade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobMemoryError {
    /// Ordner, Pfade und Ledger gehören nicht zum selben Gedächtnis.
    WrongLedger,
    /// Das Projektgedächtnis ist gesperrt, gelöscht oder nicht prüfbar.
    Unavailable,
    /// Rechte oder Zustand haben sich seit dem Start geändert.
    Changed,
    /// Eine gelesene Quelle ist nicht mehr unter derselben Freigabe lesbar.
    ReleaseEnded,
    /// Die Payload ist ungültig.
    Malformed,
}

impl fmt::Display for JobMemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WrongLedger => "the job does not belong to the project memory of this job ledger",
            Self::Unavailable => "the project memory of this job cannot be used",
            Self::Changed => "the project memory changed while the job was running",
            Self::ReleaseEnded => {
                "a project memory released to this conversation can no longer be read"
            }
            Self::Malformed => {
                "the job does not describe valid work with a released project memory"
            }
        })
    }
}

impl std::error::Error for JobMemoryError {}

/// `true` für `JobKind::Custom("released_source_work")`.
#[must_use]
pub fn is_released_source_kind(kind: &JobKind) -> bool {
    matches!(kind, JobKind::Custom(name) if name == RELEASED_SOURCE_JOB_KIND)
}

/// Macht aus einem noch nicht eingereihten Job Arbeit mit freigegebenem Wissen.
///
/// # Beschreibung
/// Ersetzt nur Art und Payload. Kennung, Scope, Budget, Wiederholung und Zeiten
/// bleiben, damit Speicher, die nach der Job-Id benannt sind, weiter passen.
///
/// # Errors
/// [`JobMemoryError::Malformed`] für eine nicht vorgesehene oder schon
/// umschlossene Jobart, einen persönlichen Zyklus, fehlende oder doppelte
/// Quellen und das lesende Projekt als Quelle.
pub fn wrap_released_source(
    mut record: StoredJob,
    reader: ProjectId,
    sources: Vec<ReleasedSourceRef>,
) -> Result<StoredJob, JobMemoryError> {
    let JobKind::Custom(work_kind) = record.job.kind else {
        return Err(JobMemoryError::Malformed);
    };
    let work = ReleasedSourceWork {
        schema_version: RELEASED_SOURCE_SCHEMA_VERSION,
        work_kind,
        reader,
        sources,
        driver_origin: None,
        input: record.input,
    };
    work.validate()?;
    record.input = serde_json::to_value(&work).map_err(|_| JobMemoryError::Malformed)?;
    record.job.kind = JobKind::Custom(RELEASED_SOURCE_JOB_KIND.to_owned());
    Ok(record)
}

/// Die auszuführende Arbeit eines gespeicherten Jobs und, falls er umschlossen
/// ist, seine Quellen. Jeder andere Job bleibt unverändert.
///
/// # Errors
/// [`JobMemoryError::Malformed`], wenn die Umhüllung die Regeln von
/// [`wrap_released_source`] verletzt.
pub fn effective_job(
    record: &StoredJob,
) -> Result<(Cow<'_, StoredJob>, Option<ReleasedSourceWork>), JobMemoryError> {
    if !is_released_source_kind(&record.job.kind) {
        return Ok((Cow::Borrowed(record), None));
    }
    // Serde-Meldungen können Werte der Payload zitieren.
    let work: ReleasedSourceWork =
        serde_json::from_value(record.input.clone()).map_err(|_| JobMemoryError::Malformed)?;
    work.validate()?;
    let mut inner = record.clone();
    inner.job.kind = JobKind::Custom(work.work_kind.clone());
    inner.input = work.input.clone();
    Ok((Cow::Owned(inner), Some(work)))
}

/// Die freigegebenen Quellen, die die Sitzung `session` gelesen hat, und das
/// lesende Projekt; `None`, wenn es keine gibt.
///
/// # Beschreibung
/// Maßgeblich sind die Leserlisten der Anteile, nicht die aktuelle Auswahl. Der
/// Freigabestand stammt aus dem gebundenen Kontext.
///
/// # Errors
/// [`JobMemoryError::ReleaseEnded`], wenn eine gelesene Quelle nicht mehr
/// ausgewählt und freigegeben ist oder die Sitzung für ein anderes Projekt
/// gelesen hat; [`JobMemoryError::Unavailable`], wenn die Listen nicht lesbar
/// sind.
pub fn released_sources_of(
    home: &ResolvedHomeContext,
    session: &str,
) -> Result<Option<(ProjectId, Vec<ReleasedSourceRef>)>, JobMemoryError> {
    let readable = &home.memory.reads().sources;
    let mut parts_roots = vec![harw_home::project_parts_dir(&home.profile_dir)];
    let own = home.memory.part_layout().map(|layout| layout.root);
    for part_root in own.iter().chain(readable.iter().map(|source| &source.root)) {
        let parts_root = part_root.parent().ok_or(JobMemoryError::Unavailable)?;
        if !parts_roots.iter().any(|known| known == parts_root) {
            parts_roots.push(parts_root.to_path_buf());
        }
    }
    let reader = home
        .memory
        .project()
        .and_then(|id| ProjectId::parse(id.as_str()).ok());
    let mut sources: Vec<ReleasedSourceRef> = Vec::new();
    for parts_root in parts_roots {
        let records = ProjectPartStore::new(parts_root)
            .list()
            .map_err(|_| JobMemoryError::Unavailable)?;
        for record in &records {
            for entry in record.readers().iter().filter(|r| r.session() == session) {
                if reader.as_ref() != Some(entry.project()) {
                    return Err(JobMemoryError::ReleaseEnded);
                }
                let source = readable
                    .iter()
                    .find(|source| {
                        source.project.as_str() == record.project().as_str()
                            && source.part.as_str() == record.part().as_str()
                    })
                    .ok_or(JobMemoryError::ReleaseEnded)?;
                if !sources.iter().any(|known| known.part == *record.part()) {
                    sources.push(ReleasedSourceRef {
                        project: record.project().clone(),
                        part: record.part().clone(),
                        epoch: source.epoch,
                    });
                }
            }
        }
    }
    Ok(reader
        .filter(|_| !sources.is_empty())
        .map(|reader| (reader, sources)))
}

/// Wohin Arbeit mit freigegebenem Wissen lernen darf: bei einem gewöhnlichen
/// Projekt mit genau einer Quelle in deren Bereich für das lesende Projekt,
/// sonst nirgends.
///
/// # Errors
/// [`JobMemoryError::ReleaseEnded`], wenn die Quelle nicht mehr lesbar ist;
/// [`JobMemoryError::Unavailable`], wenn ihr Bereich nicht nutzbar ist.
pub(crate) fn released_learning_root(
    home: &ResolvedHomeContext,
    reader: &ProjectId,
    sources: &[ReleasedSourceRef],
) -> Result<Option<PathBuf>, JobMemoryError> {
    let [wanted] = sources else {
        return Ok(None);
    };
    if home.memory.state() != ProjectMemoryState::Ordinary {
        return Ok(None);
    }
    let source = home
        .memory
        .reads()
        .sources
        .iter()
        .find(|source| is_source(source, wanted))
        .ok_or(JobMemoryError::ReleaseEnded)?;
    reader_memories(source, reader).map(Some)
}

/// Das neu aufgelöste Projektgedächtnis eines geclaimten Jobs.
///
/// # Beschreibung
/// Der Anteil folgt aus dem Ledger, nie aus der Payload. Das Leserecht ist auf
/// die Quellen begrenzt, die der Job selbst nennt: das Abwählen einer anderen
/// Quelle hält ihn nicht an.
pub struct JobMemory {
    context: ProjectMemoryContext,
    /// Speicherwurzel, Kennung und Projekt des eigenen Anteils.
    part: Option<(PathBuf, PartId, ProjectId)>,
    /// Das lesende Projekt, wenn der Job freigegebenes Wissen enthält.
    reader: Option<ProjectId>,
}

// Kontext und Kennungen gehören nicht in Logs.
impl fmt::Debug for JobMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobMemory")
            .field("isolated", &self.is_isolated())
            .field("released", &self.reader.is_some())
            .finish_non_exhaustive()
    }
}

impl JobMemory {
    /// Löst das Projektgedächtnis des Jobs `record` aus `jobs` auf.
    ///
    /// # Argumente
    /// - `record` — der gespeicherte Job, nicht das Ergebnis von
    ///   [`effective_job`].
    /// - `cwd` — der schon geprüfte Arbeitsordner des Jobs.
    ///
    /// # Errors
    /// [`JobMemoryError`]; [`JobMemoryError::WrongLedger`] in beide Richtungen,
    /// auch wenn der Ordner erst nach dem Einreihen isoliert wurde.
    pub fn open(
        jobs: &JobStore,
        home: &Path,
        cwd: &Path,
        record: &StoredJob,
    ) -> Result<Self, JobMemoryError> {
        Self::open_for(jobs, home, cwd, record, None)
    }

    /// Wie [`Self::open`], mit dem schon bestimmten Besitzer des Anteils.
    ///
    /// Ein lokaler Assistent ohne gespeicherte Regeln steht nicht in der
    /// Registry. `owner` gilt nur, wenn die Kennung des Anteils zu ihm gehört.
    ///
    /// # Errors
    /// Wie [`Self::open`].
    pub fn open_for(
        jobs: &JobStore,
        home: &Path,
        cwd: &Path,
        record: &StoredJob,
        owner: Option<&UiaPrincipal>,
    ) -> Result<Self, JobMemoryError> {
        let (_, released) = effective_job(record)?;
        let ledger = ledger_part(jobs)?;
        let request = match &ledger {
            Some((_, parts_root, part)) => part_request(home, cwd, parts_root, part, owner)?,
            None => ordinary_request(jobs, home, cwd, released.as_ref())?,
        };
        let context =
            harw_home::resolve_project_memory(&request).map_err(|_| JobMemoryError::Unavailable)?;
        let part = match (ledger, context.state()) {
            (Some((dir, parts_root, part)), ProjectMemoryState::Isolated) => {
                let same = context.part().map(harw_home::PartId::as_str) == Some(part.as_str())
                    && context.write_root().is_some_and(|root| same_dir(root, dir));
                let project = context
                    .project()
                    .and_then(|id| ProjectId::parse(id.as_str()).ok())
                    .filter(|_| same)
                    .ok_or(JobMemoryError::WrongLedger)?;
                Some((parts_root.to_path_buf(), part, project))
            }
            (
                Some(_),
                ProjectMemoryState::Unavailable(UnavailableReason::SessionFolderMismatch),
            )
            | (None, ProjectMemoryState::Isolated) => return Err(JobMemoryError::WrongLedger),
            (None, _) if context.allows_turn() => None,
            _ => return Err(JobMemoryError::Unavailable),
        };
        let mut sources = Vec::new();
        if let Some(work) = &released {
            if context.project().map(harw_home::ProjectId::as_str) != Some(work.reader.as_str()) {
                return Err(JobMemoryError::ReleaseEnded);
            }
            for wanted in &work.sources {
                let source = context
                    .reads()
                    .sources
                    .iter()
                    .find(|source| is_source(source, wanted))
                    .ok_or(JobMemoryError::ReleaseEnded)?;
                sources.push(source.clone());
            }
        }
        let context = context.narrowed(&ReadGrant {
            general: true,
            include_unknown_origin: true,
            project_entries: true,
            sources,
        });
        let memory = Self {
            context,
            part,
            reader: released.map(|work| work.reader),
        };
        if memory.part_is_active() {
            Ok(memory)
        } else {
            Err(JobMemoryError::Unavailable)
        }
    }

    /// Prüft erneut, dass der Job noch arbeiten darf: vor dem Start, vor jedem
    /// Modellaufruf und vor jedem Schreiben.
    ///
    /// # Errors
    /// [`JobMemoryError::ReleaseEnded`] bei Arbeit mit freigegebenem Wissen,
    /// sonst [`JobMemoryError::Changed`].
    pub fn check(&self) -> Result<(), JobMemoryError> {
        if self.context.recheck().is_ok() && self.part_is_active() {
            Ok(())
        } else if self.reader.is_some() {
            Err(JobMemoryError::ReleaseEnded)
        } else {
            Err(JobMemoryError::Changed)
        }
    }

    /// `true`, wenn der Job im Ledger eines Anteils steht.
    #[must_use]
    pub fn is_isolated(&self) -> bool {
        self.part.is_some()
    }

    /// Herkunft neuer Fakten; `None` (unbekannt) ohne Projektkennung, nie
    /// allgemein.
    #[must_use]
    pub fn fact_origin(&self) -> Option<OriginLabel> {
        self.context
            .project()
            .and_then(|id| ProjectId::parse(id.as_str()).ok())
            .map(OriginLabel::Project)
    }

    /// Prüft das Lernverzeichnis aus der Payload des Jobs.
    ///
    /// # Beschreibung
    /// Ein isoliertes Projekt lernt nur in seinen Anteil, ein gewöhnliches in
    /// keinen. Arbeit mit freigegebenem Wissen lernt nur, wenn es genau eine
    /// Quelle gibt, und dann nur in deren Bereich für das lesende Projekt.
    ///
    /// # Rückgabe
    /// `None`, wenn der Job nichts lernen soll oder das Projektgedächtnis kein
    /// Schreibziel hat.
    ///
    /// # Errors
    /// [`JobMemoryError::WrongLedger`] für jedes andere Verzeichnis,
    /// [`JobMemoryError::Unavailable`], wenn der Bereich der Quelle nicht nutzbar
    /// ist.
    pub fn learning_root<'a>(
        &self,
        stored: Option<&'a Path>,
    ) -> Result<Option<&'a Path>, JobMemoryError> {
        let Some(stored) = stored else {
            return Ok(None);
        };
        let allowed = match (&self.reader, self.context.part_layout()) {
            (None, Some(layout)) => same_entry(stored, &layout.root.join("memories")),
            (Some(_), Some(_)) => false,
            (None, None) => {
                if climbs(stored) || inside_part(stored) {
                    return Err(JobMemoryError::WrongLedger);
                }
                if self.context.write_root().is_none() {
                    return Ok(None);
                }
                true
            }
            (Some(reader), None) => match self.context.reads().sources.as_slice() {
                [source] => same_entry(stored, &reader_memories(source, reader)?),
                _ => false,
            },
        };
        if allowed {
            Ok(Some(stored))
        } else {
            Err(JobMemoryError::WrongLedger)
        }
    }

    fn part_is_active(&self) -> bool {
        self.part
            .as_ref()
            .is_none_or(|(parts_root, part, project)| {
                active_part(parts_root, part).is_some_and(|record| record.project() == project)
            })
    }
}

/// Das Lernverzeichnis von `reader` im Anteil der Quelle; legt nur den Bereich
/// des Lesers an.
///
/// # Errors
/// [`JobMemoryError::Unavailable`], wenn der Anteil nicht aktiv ist oder das
/// Projekt nicht als Leser führt.
fn reader_memories(source: &ReleasedSource, reader: &ProjectId) -> Result<PathBuf, JobMemoryError> {
    let part = PartId::parse(source.part.as_str()).map_err(|_| JobMemoryError::Unavailable)?;
    let parts_root = source.root.parent().ok_or(JobMemoryError::Unavailable)?;
    ProjectPartStore::new(parts_root)
        .reader_area(&part, reader)
        .map(|area| area.join("memories"))
        .map_err(|_| JobMemoryError::Unavailable)
}

/// Ob `source` genau die beim Einreihen gelesene Freigabe ist.
fn is_source(source: &ReleasedSource, wanted: &ReleasedSourceRef) -> bool {
    source.epoch == wanted.epoch
        && source.project.as_str() == wanted.project.as_str()
        && source.part.as_str() == wanted.part.as_str()
}

/// Das Profil, dessen Verzeichnis `base` ist.
fn profile_of(home: &Path, base: &Path) -> Option<String> {
    let name = base.file_name()?.to_str()?;
    let dir = harw_home::profile_dir(home, name).ok()?;
    same_dir(&dir, base).then(|| name.to_owned())
}

/// Die Projekt-Registry; `None`, wenn es keine gibt.
fn registry(home: &Path, base: &Path) -> Result<Option<ProjectRegistry>, JobMemoryError> {
    match ProjectRegistry::load_with_part_bases(home, &[base.to_path_buf()]) {
        Ok(RegistryState::Present(registry)) => Ok(Some(registry)),
        Ok(RegistryState::Missing) => Ok(None),
        Err(_) => Err(JobMemoryError::Unavailable),
    }
}

fn memory_request(
    home: &Path,
    cwd: &Path,
    part_base: PathBuf,
    principal: UiaPrincipal,
    session: SessionBinding,
) -> Result<MemoryRequest, JobMemoryError> {
    Ok(MemoryRequest {
        home: home.to_path_buf(),
        principal,
        part_base,
        cwd: cwd.to_path_buf(),
        project: harw_home::discover_project(cwd, &[]).map_err(|_| JobMemoryError::Unavailable)?,
        session,
    })
}

/// Anfrage für einen Job im Ledger des Anteils `part`. Den Assistenten bestimmt
/// die Kennung des Anteils; ein Profil ohne gespeicherte Regeln hat auch einen.
fn part_request(
    home: &Path,
    cwd: &Path,
    parts_root: &Path,
    part: &PartId,
    given: Option<&UiaPrincipal>,
) -> Result<MemoryRequest, JobMemoryError> {
    let base = parts_root.parent().ok_or(JobMemoryError::Unavailable)?;
    let registry = registry(home, base)?.ok_or(JobMemoryError::Unavailable)?;
    let name = profile_of(home, base);
    // Nur ein lokaler Assistent desselben Profils kann hier Besitzer sein.
    let given = given.filter(|principal| {
        matches!(principal, UiaPrincipal::LocalDefinition { profile, .. }
            if Some(profile) == name.as_ref())
    });
    let profile = name.and_then(|name| UiaPrincipal::profile_root(name).ok());
    let owner = |record: &ProjectRecord| {
        record
            .policies
            .iter()
            .map(|policy| &policy.principal)
            .chain(profile.as_ref())
            .chain(given)
            .find(|principal| record.part_id(principal).as_str() == part.as_str())
            .cloned()
    };
    let principal = registry
        .records()
        .iter()
        .filter(|record| record.is_isolated())
        .find_map(owner)
        .ok_or(JobMemoryError::WrongLedger)?;
    let session = part
        .as_str()
        .parse::<harw_home::PartId>()
        .map_err(|_| JobMemoryError::Unavailable)?;
    memory_request(
        home,
        cwd,
        base.to_path_buf(),
        principal,
        SessionBinding::Part(session),
    )
}

/// Anfrage für einen Job außerhalb aller Anteile. Bei freigegebenem Wissen ist
/// der Assistent der, für den das lesende Projekt genau diese Quellen gewählt
/// hat.
fn ordinary_request(
    jobs: &JobStore,
    home: &Path,
    cwd: &Path,
    released: Option<&ReleasedSourceWork>,
) -> Result<MemoryRequest, JobMemoryError> {
    let base = jobs.root().parent().ok_or(JobMemoryError::Unavailable)?;
    let Some(work) = released else {
        // Tests und `--config-dir` führen ihr Ledger außerhalb der Profile.
        let name = profile_of(home, base).unwrap_or_else(|| harw_home::active_profile_name(home));
        let part_base =
            harw_home::profile_dir(home, &name).map_err(|_| JobMemoryError::Unavailable)?;
        let principal =
            UiaPrincipal::profile_root(name).map_err(|_| JobMemoryError::Unavailable)?;
        return memory_request(home, cwd, part_base, principal, SessionBinding::New);
    };
    let registry = registry(home, base)?.ok_or(JobMemoryError::ReleaseEnded)?;
    let record = |id: &ProjectId| {
        registry
            .records()
            .iter()
            .find(|record| record.id.as_str() == id.as_str())
    };
    let principal = record(&work.reader)
        .into_iter()
        .flat_map(|reader| &reader.policies)
        .find(|policy| {
            work.sources.iter().all(|wanted| {
                policy.selected.iter().any(|selected| {
                    selected.epoch == wanted.epoch
                        && selected.project.as_str() == wanted.project.as_str()
                }) && record(&wanted.project).is_some_and(|source| {
                    source.part_id(&policy.principal).as_str() == wanted.part.as_str()
                })
            })
        })
        .map(|policy| policy.principal.clone())
        .ok_or(JobMemoryError::ReleaseEnded)?;
    memory_request(
        home,
        cwd,
        base.to_path_buf(),
        principal,
        SessionBinding::New,
    )
}

/// Ein gewöhnliches Projekt, das die Freigabe eines isolierten ausgewählt hat.
#[cfg(test)]
pub(crate) mod released_fixture {
    use super::*;
    use crate::project_memory::fixture::{IsolatedProject, Reads};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, PolicyChange, SessionInventory, activate_create,
        begin_create, deselect_source, prepare_create, register_ordinary, select_source,
        update_policy,
    };
    use harw_home::{ProjectKind, ProjectRoot};

    pub(crate) struct Released {
        /// Das freigegebene Projekt.
        pub(crate) source: IsolatedProject,
        /// Ordner des lesenden Projekts.
        pub(crate) folder: PathBuf,
        /// Das lesende Projekt.
        pub(crate) reader: harw_home::ProjectId,
    }

    fn principal() -> TestResult<UiaPrincipal> {
        UiaPrincipal::profile_root("default").map_err(ctx("principal"))
    }

    impl Released {
        pub(crate) fn new() -> TestResult<Self> {
            let source = IsolatedProject::new(Reads::default())?;
            source
                .parts()
                .create(&source.part()?, &source.project()?)
                .map_err(ctx("create part"))?;
            let folder = source
                .folder
                .parent()
                .ok_or(TestError::Missing("work folder"))?
                .join("meadow");
            std::fs::create_dir_all(&folder).map_err(ctx("create reading folder"))?;
            let reader = register_ordinary(&source.home, &folder, "Meadow")
                .map_err(ctx("register ordinary"))?
                .id;
            let id = source.record.id.clone();
            let released = Self {
                source,
                folder,
                reader,
            };
            released.set_released(&id, true)?;
            released.select(&id)?;
            Ok(released)
        }

        fn record(&self, id: &harw_home::ProjectId) -> TestResult<ProjectRecord> {
            let state = ProjectRegistry::load(&self.source.home).map_err(ctx("load registry"))?;
            let RegistryState::Present(registry) = state else {
                return Err(TestError::Missing("registry"));
            };
            registry
                .get(id)
                .cloned()
                .ok_or(TestError::Missing("project record"))
        }

        pub(crate) fn set_released(&self, id: &harw_home::ProjectId, value: bool) -> TestResult {
            let change = PolicyChange {
                released: Some(value),
                ..PolicyChange::default()
            };
            let revision = self.record(id)?.revision;
            update_policy(&self.source.home, id, &principal()?, revision, change)
                .map(|_| ())
                .map_err(ctx("change release"))
        }

        pub(crate) fn select(&self, id: &harw_home::ProjectId) -> TestResult {
            let revision = self.record(&self.reader)?.revision;
            select_source(&self.source.home, &self.reader, &principal()?, revision, id)
                .map(|_| ())
                .map_err(ctx("select source"))
        }

        pub(crate) fn deselect(&self, id: &harw_home::ProjectId) -> TestResult {
            let revision = self.record(&self.reader)?.revision;
            deselect_source(&self.source.home, &self.reader, &principal()?, revision, id)
                .map(|_| ())
                .map_err(ctx("deselect source"))
        }

        /// Ein zweites isoliertes Projekt, freigegeben und ausgewählt.
        pub(crate) fn add_source(&self, name: &str) -> TestResult<ProjectRecord> {
            let home = &self.source.home;
            let folder = self.folder.with_file_name(name);
            std::fs::create_dir_all(&folder).map_err(ctx("create source folder"))?;
            let request = CreateIsolated {
                folder,
                name: name.to_owned(),
                request_id: format!("request-{name}"),
                principal: principal()?,
                read_general: false,
                include_unknown_origin: false,
                read_projects: false,
                released: true,
                part_base: self.source.profile_dir(),
            };
            let begun = begin_create(home, &request, &SessionInventory::complete(Vec::new()))
                .map_err(ctx("begin create"))?;
            let Some(PendingOperation::Create { operation, .. }) = &begun.pending else {
                return Err(TestError::Missing("open creation"));
            };
            prepare_create(home, &begun.id, operation).map_err(ctx("prepare create"))?;
            let (part, project) = Self::ids(&begun)?;
            self.source
                .parts()
                .create(&part, &project)
                .map_err(ctx("create part"))?;
            let record =
                activate_create(home, &begun.id, operation).map_err(ctx("activate create"))?;
            self.select(&record.id)?;
            Ok(record)
        }

        /// Anteil und Projekt von `record`, wie `harw-memory` sie führt.
        pub(crate) fn ids(record: &ProjectRecord) -> TestResult<(PartId, ProjectId)> {
            Ok((
                PartId::parse(record.part_id(&principal()?).as_str()).map_err(ctx("part id"))?,
                ProjectId::parse(record.id.as_str()).map_err(ctx("project id"))?,
            ))
        }

        pub(crate) fn reader(&self) -> TestResult<ProjectId> {
            ProjectId::parse(self.reader.as_str()).map_err(ctx("reader id"))
        }

        /// Verzeichnet `session` als Leserin des Anteils von `source`.
        pub(crate) fn read(&self, source: &ProjectRecord, session: &str) -> TestResult {
            let (part, _) = Self::ids(source)?;
            self.source
                .parts()
                .record_reader(&part, session, &self.reader()?)
                .map(|_| ())
                .map_err(ctx("record reader"))
        }

        /// Der jetzt aufgelöste Root-Space des lesenden Projekts.
        pub(crate) fn context(&self) -> TestResult<Arc<ResolvedHomeContext>> {
            let project = ProjectRoot {
                trust_key: self.folder.clone(),
                root: self.folder.clone(),
                kind: ProjectKind::Directory,
            };
            ResolvedHomeContext::new(&self.source.home, "default".to_owned(), project)
                .map(Arc::new)
                .map_err(ctx("bind reading project"))
        }

        /// Das Ledger des Profils.
        pub(crate) fn jobs(&self) -> Arc<JobStore> {
            Arc::new(JobStore::new(&self.source.profile_dir()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_job_runtime::JobState;
    use harw_memory::{Fact, FactType};
    use harw_operations::context::ServiceMap;
    use harw_types::{TenantId, WorkspaceId};

    fn fact(name: &str, scope: FactScope) -> Fact {
        let now = time::OffsetDateTime::now_utc();
        Fact {
            name: name.to_owned(),
            description: "d".to_owned(),
            fact_type: FactType::Fact,
            scope,
            created: now,
            updated: now,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: "inhalt".to_owned(),
        }
    }

    fn scope() -> JobScope {
        JobScope::new(
            TenantId::from_str("test-tenant"),
            WorkspaceId::from_str("ws"),
            ApprovalActor::Operator {
                id: "tester".to_owned(),
            },
        )
    }

    fn spec_with_roots(
        op: MemoryMaintenanceOp,
        project: &Path,
        global: &Path,
        deadline_secs: u64,
    ) -> MemoryMaintenanceSpec {
        let mut spec = MemoryMaintenanceSpec::new(op, deadline_secs);
        spec.project_root = Some(project.to_path_buf());
        spec.global_root = Some(global.to_path_buf());
        spec
    }

    #[test]
    fn enqueue_returns_the_job_id_immediately_and_leaves_the_job_ready() -> TestResult {
        let state = tempfile::tempdir().map_err(ctx("state"))?;
        let project = tempfile::tempdir().map_err(ctx("project"))?;
        let global = tempfile::tempdir().map_err(ctx("global"))?;
        let store = FactStore::open(project.path(), FactScope::Project).map_err(ctx("open"))?;
        store
            .write(&fact("kurz", FactScope::Project))
            .map_err(ctx("seed"))?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&jobs));
        let context = crate::knowledge_test_support::op_context(services)?;

        let spec = spec_with_roots(
            MemoryMaintenanceOp::Forget {
                name: "kurz".to_owned(),
            },
            project.path(),
            global.path(),
            30,
        );
        let started = std::time::Instant::now();
        let out = enqueue_memory_maintenance(&context, &spec).map_err(ctx("enqueue"))?;
        assert!(started.elapsed() < Duration::from_secs(5));

        let data = out.data.ok_or(TestError::Missing("data"))?;
        let id = data["job_id"]
            .as_str()
            .ok_or(TestError::Missing("job_id"))?;
        assert_eq!(data["kind"], MEMORY_MAINTENANCE_JOB_KIND);
        let record = jobs
            .get(&WorkId::from_str(id))
            .map_err(ctx("get enqueued job"))?;
        assert_eq!(record.job.state, JobState::Ready);
        assert!(is_memory_maintenance_kind(&record.job.kind));
        // Nichts wurde ausgeführt: der Fakt existiert noch.
        assert!(store.read("kurz").map_err(ctx("read"))?.is_some());
        Ok(())
    }

    #[test]
    fn enqueue_without_a_job_store_is_not_available() -> TestResult {
        let context = crate::knowledge_test_support::op_context(ServiceMap::new())?;
        let spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        let result = enqueue_memory_maintenance(&context, &spec);
        assert!(
            matches!(result, Err(OpError::NotAvailable(_))),
            "{result:?}"
        );
        Ok(())
    }

    #[test]
    fn payload_round_trips_and_rejects_unknown_fields() -> TestResult {
        let spec = MemoryMaintenanceSpec::new(
            MemoryMaintenanceOp::Consolidate {
                scope: MaintenanceScope::Global,
            },
            30,
        );
        let value = serde_json::to_value(&spec).map_err(ctx("to_value"))?;
        assert_eq!(value["operation"]["op"], "consolidate");
        let back: MemoryMaintenanceSpec = serde_json::from_value(value).map_err(ctx("back"))?;
        assert_eq!(back, spec);
        let bad = serde_json::json!({
            "schema_version": 1, "operation": {"op": "sweep"}, "project_root": null, "global_root": null,
            "project_label": "p", "deadline_secs": 1, "max_unused_days": 90, "bogus": 1
        });
        assert!(serde_json::from_value::<MemoryMaintenanceSpec>(bad).is_err());
        Ok(())
    }

    #[test]
    fn execute_forget_deletes_in_both_roots() -> TestResult {
        let project = tempfile::tempdir().map_err(ctx("project"))?;
        let global = tempfile::tempdir().map_err(ctx("global"))?;
        let ps = FactStore::open(project.path(), FactScope::Project).map_err(ctx("p"))?;
        let gs = FactStore::open(global.path(), FactScope::Global).map_err(ctx("g"))?;
        ps.write(&fact("kurz", FactScope::Project))
            .map_err(ctx("pw"))?;
        gs.write(&fact("kurz", FactScope::Global))
            .map_err(ctx("gw"))?;
        let spec = spec_with_roots(
            MemoryMaintenanceOp::Forget {
                name: "kurz".to_owned(),
            },
            project.path(),
            global.path(),
            30,
        );
        execute_memory_maintenance(&spec).map_err(|e| TestError::Unexpected(e.reason()))?;
        assert!(ps.read("kurz").map_err(ctx("r1"))?.is_none());
        assert!(gs.read("kurz").map_err(ctx("r2"))?.is_none());
        Ok(())
    }

    #[test]
    fn execute_promote_copies_the_fact_to_global() -> TestResult {
        let project = tempfile::tempdir().map_err(ctx("project"))?;
        let global = tempfile::tempdir().map_err(ctx("global"))?;
        let ps = FactStore::open(project.path(), FactScope::Project).map_err(ctx("p"))?;
        ps.write(&fact("kurz", FactScope::Project))
            .map_err(ctx("pw"))?;
        let spec = spec_with_roots(
            MemoryMaintenanceOp::PromoteToGlobal {
                name: "kurz".to_owned(),
            },
            project.path(),
            global.path(),
            30,
        );
        let value =
            execute_memory_maintenance(&spec).map_err(|e| TestError::Unexpected(e.reason()))?;
        assert_eq!(value["already_present"], false);
        let gs = FactStore::open(global.path(), FactScope::Global).map_err(ctx("g"))?;
        assert!(gs.read("kurz").map_err(ctx("read"))?.is_some());
        Ok(())
    }

    #[test]
    fn expired_deadline_aborts_without_touching_the_stores() -> TestResult {
        // Frist 0 ist über `execute_memory_maintenance` nicht zulässig; die
        // Operationen werden daher mit abgelaufener Frist direkt geprüft.
        let project = tempfile::tempdir().map_err(ctx("project"))?;
        let global = tempfile::tempdir().map_err(ctx("global"))?;
        let ps = FactStore::open(project.path(), FactScope::Project).map_err(ctx("p"))?;
        ps.write(&fact("kurz", FactScope::Project))
            .map_err(ctx("pw"))?;
        let expired = Deadline::after(Duration::ZERO);

        let promote = spec_with_roots(
            MemoryMaintenanceOp::PromoteToGlobal {
                name: "kurz".to_owned(),
            },
            project.path(),
            global.path(),
            30,
        );
        let result = run_op(&promote, expired.clone());
        assert!(
            matches!(result, Err(MaintenanceFailure::TimedOut(_))),
            "{result:?}"
        );
        let gs = FactStore::open(global.path(), FactScope::Global).map_err(ctx("g"))?;
        assert!(gs.list().map_err(ctx("list"))?.is_empty());

        let forget = spec_with_roots(
            MemoryMaintenanceOp::Forget {
                name: "kurz".to_owned(),
            },
            project.path(),
            global.path(),
            30,
        );
        let result = run_op(&forget, expired.clone());
        assert!(result.is_err());
        assert!(ps.read("kurz").map_err(ctx("read"))?.is_some());
        // Kein Lock bleibt zurück.
        assert!(!project.path().join("consolidation.lock").exists());
        assert!(!global.path().join("consolidation.lock").exists());
        Ok(())
    }

    #[test]
    fn admit_rejects_a_zero_deadline_and_admits_nothing() -> TestResult {
        let state = tempfile::tempdir().map_err(ctx("state"))?;
        let jobs = JobStore::new(state.path());
        let spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 0);
        assert!(admit_memory_maintenance(&jobs, scope(), &spec).is_err());
        let page = jobs
            .list(&harw_session_store::JobListQuery::default())
            .map_err(ctx("list"))?;
        assert!(page.jobs.is_empty());
        Ok(())
    }

    // -- Abbruch (kooperativ) vs. Fristablauf ------------------------------

    use harw_job_runtime::JobDisposition;
    use harw_session_store::{CancelRequest, ClaimRequest};

    // Job-Store mit einem zugelassenen und geclaimten Forget-Job; die globale
    // Wurzel ist gesperrt, der Lauf wartet also auf den Lock.
    struct Fixture {
        _state: tempfile::TempDir,
        _project: tempfile::TempDir,
        global: tempfile::TempDir,
        store: Arc<JobStore>,
        spec: MemoryMaintenanceSpec,
        id: WorkId,
        fact_store: FactStore,
        held: Option<harw_memory::consolidation::ConsolidationLock>,
    }

    fn fixture(deadline_secs: u64) -> TestResult<Fixture> {
        let state = tempfile::tempdir().map_err(ctx("state"))?;
        let project = tempfile::tempdir().map_err(ctx("project"))?;
        let global = tempfile::tempdir().map_err(ctx("global"))?;
        let gs = FactStore::open(global.path(), FactScope::Global).map_err(ctx("g"))?;
        gs.write(&fact("kurz", FactScope::Global))
            .map_err(ctx("seed"))?;
        let held = harw_memory::consolidation::ConsolidationLock::try_acquire(global.path())
            .map_err(ctx("hold lock"))?;
        let store = Arc::new(JobStore::new(state.path()));
        let spec = spec_with_roots(
            MemoryMaintenanceOp::Forget {
                name: "kurz".to_owned(),
            },
            project.path(),
            global.path(),
            deadline_secs,
        );
        let id = admit_memory_maintenance(&store, scope(), &spec).map_err(ctx("admit"))?;
        Ok(Fixture {
            _state: state,
            _project: project,
            global,
            store,
            spec,
            id,
            fact_store: gs,
            held: Some(held),
        })
    }

    fn claim(store: &JobStore, id: &WorkId) -> TestResult {
        store
            .claim(
                id,
                &ClaimRequest {
                    worker_id: "test-worker".to_owned(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("claim"))?;
        Ok(())
    }

    fn cancel(store: &JobStore, id: &WorkId) -> TestResult {
        store
            .cancel(
                id,
                &CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by: ApprovalActor::Operator {
                        id: "tester".to_owned(),
                    },
                    reason: "test cancel".to_owned(),
                },
            )
            .map_err(ctx("cancel"))?;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_during_a_run_ends_cancelled_not_timed_out_and_keeps_the_fact() -> TestResult {
        let mut fx = fixture(30)?;
        claim(&fx.store, &fx.id)?;
        let run = tokio::spawn(run_memory_maintenance_job(
            fx.spec.clone(),
            fx.id.clone(),
            Arc::clone(&fx.store),
            std::future::pending::<()>(),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!run.is_finished(), "waits on the held lock");
        cancel(&fx.store, &fx.id)?; // operator cancel: store flag only
        let outcome = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .map_err(ctx("run observes the cancel"))?
            .map_err(ctx("join"))?;
        assert!(
            matches!(outcome, JobOutcome::Cancelled { .. }),
            "{outcome:?}"
        );
        assert_eq!(outcome.disposition(), JobDisposition::Cancelled);
        assert!(fx.fact_store.read("kurz").map_err(ctx("read"))?.is_some());
        let record = fx.store.get(&fx.id).map_err(ctx("get"))?;
        assert_eq!(record.job.state, JobState::Cancelled);
        drop(fx.held.take());
        Ok(())
    }

    #[tokio::test]
    async fn the_cancel_signal_alone_also_stops_the_run() -> TestResult {
        let mut fx = fixture(30)?;
        claim(&fx.store, &fx.id)?;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(run_memory_maintenance_job(
            fx.spec.clone(),
            fx.id.clone(),
            Arc::clone(&fx.store),
            async move {
                let _ = rx.await;
            },
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = tx.send(());
        let outcome = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .map_err(ctx("run observes the signal"))?
            .map_err(ctx("join"))?;
        assert!(
            matches!(outcome, JobOutcome::Cancelled { .. }),
            "{outcome:?}"
        );
        assert!(fx.fact_store.read("kurz").map_err(ctx("read"))?.is_some());
        drop(fx.held.take());
        Ok(())
    }

    #[tokio::test]
    async fn deadline_expiry_is_timed_out_and_distinct_from_cancel() -> TestResult {
        let mut fx = fixture(1)?;
        claim(&fx.store, &fx.id)?;
        let outcome = run_memory_maintenance_job(
            fx.spec.clone(),
            fx.id.clone(),
            Arc::clone(&fx.store),
            std::future::pending::<()>(),
        )
        .await;
        assert!(outcome.is_timed_out(), "{outcome:?}");
        assert_eq!(outcome.disposition(), JobDisposition::TimedOut);
        assert!(!matches!(outcome, JobOutcome::Cancelled { .. }));
        assert!(fx.fact_store.read("kurz").map_err(ctx("read"))?.is_some());
        drop(fx.held.take());
        Ok(())
    }

    #[tokio::test]
    async fn cancel_before_the_run_starts_touches_nothing() -> TestResult {
        let mut fx = fixture(30)?;
        cancel(&fx.store, &fx.id)?; // Ready -> Cancelled, never claimed
        let outcome = run_memory_maintenance_job(
            fx.spec.clone(),
            fx.id.clone(),
            Arc::clone(&fx.store),
            std::future::pending::<()>(),
        )
        .await;
        assert!(
            matches!(outcome, JobOutcome::Cancelled { .. }),
            "{outcome:?}"
        );
        assert!(fx.fact_store.read("kurz").map_err(ctx("read"))?.is_some());
        assert!(
            fx.global.path().join("consolidation.lock").exists(),
            "only our own lock"
        );
        drop(fx.held.take());
        Ok(())
    }

    #[tokio::test]
    async fn cancel_after_the_job_finished_is_rejected_and_keeps_the_result() -> TestResult {
        let fx = fixture(30)?;
        let Fixture {
            store,
            spec,
            id,
            mut held,
            ..
        } = fx;
        drop(held.take()); // no lock contention: the forget runs through
        claim(&store, &id)?;
        let outcome = run_memory_maintenance_job(
            spec,
            id.clone(),
            Arc::clone(&store),
            std::future::pending::<()>(),
        )
        .await;
        assert!(
            matches!(outcome, JobOutcome::Succeeded { .. }),
            "{outcome:?}"
        );
        let record = store.get(&id).map_err(ctx("get"))?;
        let token = record
            .lease
            .as_ref()
            .ok_or(TestError::Missing("lease"))?
            .token();
        store
            .complete(
                &id,
                &harw_session_store::CompleteRequest {
                    token,
                    completed_at: Timestamp::now(),
                    outcome,
                },
            )
            .map_err(ctx("complete"))?;
        let late = store.cancel(
            &id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "tester".to_owned(),
                },
                reason: "too late".to_owned(),
            },
        );
        assert!(late.is_err(), "a finished job cannot be cancelled");
        assert_eq!(
            store.get(&id).map_err(ctx("get"))?.job.state,
            JobState::Completed
        );
        Ok(())
    }

    #[test]
    fn failure_kinds_map_to_distinct_outcomes() {
        let timed = MaintenanceFailure::TimedOut("d".to_owned()).into_outcome();
        assert!(timed.is_timed_out());
        let cancelled = MaintenanceFailure::Cancelled("c".to_owned());
        assert!(cancelled.is_cancelled() && !cancelled.is_timed_out());
        assert!(matches!(
            cancelled.into_outcome(),
            JobOutcome::Cancelled { .. }
        ));
        let failed = MaintenanceFailure::Failed("f".to_owned()).into_outcome();
        assert_eq!(failed.disposition(), JobDisposition::Failed);
    }

    #[test]
    fn timed_out_reason_carries_the_prefix() {
        let failure = MaintenanceFailure::TimedOut("frist".to_owned());
        assert!(failure.is_timed_out());
        assert!(failure.reason().starts_with(TIMED_OUT_REASON_PREFIX));
        assert_eq!(MaintenanceFailure::Failed("x".to_owned()).reason(), "x");
    }

    #[test]
    fn execute_rejects_relative_roots_and_unknown_versions() {
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        spec.project_root = Some(PathBuf::from("relative/memories"));
        assert!(matches!(
            execute_memory_maintenance(&spec),
            Err(MaintenanceFailure::Failed(_))
        ));
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        spec.schema_version = 99;
        assert!(matches!(
            execute_memory_maintenance(&spec),
            Err(MaintenanceFailure::Failed(_))
        ));
    }

    // -- Projektgedächtnis --------------------------------------------------

    use crate::project_memory::fixture::{IsolatedProject, Reads};
    use harw_memory::{IncomingStore, Origin};

    /// Text jeder Ablehnung durch [`own_part`].
    const REFUSED: &str = "das isolierte Projektgedächtnis ist für diesen Job nicht nutzbar";

    fn project_id(digit: &str) -> TestResult<ProjectId> {
        ProjectId::parse(&digit.repeat(32)).map_err(ctx("project id"))
    }

    /// Der angelegte Anteil des Projekts und ein Konsolidierungs-Job darin.
    fn part_job(project: &IsolatedProject) -> TestResult<(PathBuf, MemoryMaintenanceSpec)> {
        project
            .parts()
            .create(&project.part()?, &project.project()?)
            .map_err(ctx("create part"))?;
        let part = project.layout()?.root;
        let mut spec = MemoryMaintenanceSpec::new(
            MemoryMaintenanceOp::Consolidate {
                scope: MaintenanceScope::Project,
            },
            30,
        );
        spec.project_root = Some(part.join("memories"));
        Ok((part, spec))
    }

    fn write_candidate(root: &Path) -> TestResult {
        IncomingStore::open(root)
            .map_err(ctx("open incoming"))?
            .write_candidates(&[fact("tomaten", FactScope::Project)])
            .map_err(ctx("write candidate"))
    }

    fn consolidated(root: &Path, origin: ProjectId) -> TestResult<Origin> {
        let store = FactStore::open(root, FactScope::Project)
            .map_err(ctx("open facts"))?
            .with_origin(OriginLabel::Project(origin));
        let fact = store
            .read("tomaten")
            .map_err(ctx("read fact"))?
            .ok_or(TestError::Missing("consolidated fact"))?;
        Ok(store.origin_of(&fact, |_| false))
    }

    #[test]
    fn a_missing_origin_is_left_out_and_an_invalid_one_is_rejected() -> TestResult {
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        let old = serde_json::to_value(&spec).map_err(ctx("to_value"))?;
        assert!(old.get("origin").is_none(), "{old}");
        let back: MemoryMaintenanceSpec = serde_json::from_value(old).map_err(ctx("old job"))?;
        assert_eq!(back, spec);

        spec.origin = Some(project_id("a")?);
        let mut value = serde_json::to_value(&spec).map_err(ctx("to_value"))?;
        assert_eq!(value["origin"], "a".repeat(32));
        let back: MemoryMaintenanceSpec =
            serde_json::from_value(value.clone()).map_err(ctx("back"))?;
        assert_eq!(back, spec);
        value["origin"] = serde_json::json!("none");
        assert!(serde_json::from_value::<MemoryMaintenanceSpec>(value).is_err());
        Ok(())
    }

    #[test]
    fn an_ordinary_job_labels_facts_only_with_the_given_origin() -> TestResult {
        for origin in [None, Some(project_id("a")?)] {
            let root = tempfile::tempdir().map_err(ctx("project"))?;
            write_candidate(root.path())?;
            let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
            spec.project_root = Some(root.path().to_path_buf());
            spec.origin = origin.clone();
            execute_memory_maintenance(&spec).map_err(|e| TestError::Unexpected(e.reason()))?;
            let found = consolidated(root.path(), project_id("a")?)?;
            let expected = match origin {
                Some(id) => Origin::Project(Some(id)),
                None => Origin::Unknown,
            };
            assert_eq!(found, expected);
        }
        Ok(())
    }

    #[test]
    fn an_isolated_job_labels_facts_with_the_project_of_the_part() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, spec) = part_job(&project)?;
        write_candidate(&part.join("memories"))?;
        execute_memory_maintenance(&spec).map_err(|e| TestError::Unexpected(e.reason()))?;
        let own = project.project()?;
        assert_eq!(
            consolidated(&part.join("memories"), own.clone())?,
            Origin::Project(Some(own))
        );
        Ok(())
    }

    #[test]
    fn a_deleted_part_gets_nothing_from_a_late_job() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, spec) = part_job(&project)?;
        write_candidate(&part.join("memories"))?;
        let parts = project.parts();
        parts
            .begin_delete(&project.part()?, &project.project()?)
            .map_err(ctx("begin delete"))?;
        assert_eq!(
            execute_memory_maintenance(&spec),
            Err(MaintenanceFailure::Failed(REFUSED.to_owned()))
        );
        assert!(!part.join("memories/facts/tomaten.md").exists());
        parts
            .finish_delete(&project.part()?)
            .map_err(ctx("finish delete"))?;
        assert_eq!(
            execute_memory_maintenance(&spec),
            Err(MaintenanceFailure::Failed(REFUSED.to_owned()))
        );
        assert!(!part.join("memories").exists());
        Ok(())
    }

    #[test]
    fn a_part_job_needs_its_record_its_own_origin_and_no_global_root() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, spec) = part_job(&project)?;
        write_candidate(&part.join("memories"))?;
        let global = project.profile_dir().join("memories");

        let mut foreign = spec.clone();
        foreign.origin = Some(project_id("a")?);
        let mut promote = spec.clone();
        promote.operation = MemoryMaintenanceOp::PromoteToGlobal {
            name: "tomaten".to_owned(),
        };
        promote.global_root = Some(global.clone());
        let mut unrecorded = spec;
        let missing = PartId::parse(&"c".repeat(64)).map_err(ctx("other part"))?;
        let missing = project.parts().part_dir(&missing);
        unrecorded.project_root = Some(missing.join("memories"));
        for refused in [foreign, promote, unrecorded] {
            assert_eq!(
                execute_memory_maintenance(&refused),
                Err(MaintenanceFailure::Failed(REFUSED.to_owned()))
            );
        }
        assert!(!part.join("memories/facts/tomaten.md").exists());
        assert!(!global.exists());
        assert!(!missing.exists());
        Ok(())
    }

    #[test]
    fn the_failure_of_a_part_job_hides_the_part() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, spec) = part_job(&project)?;
        // Eine Datei an Stelle des Verzeichnisses lässt den Store scheitern.
        std::fs::write(part.join("memories"), "x").map_err(ctx("block memories"))?;
        let Err(failure) = execute_memory_maintenance(&spec) else {
            return Err(TestError::Missing("storage failure"));
        };
        let reason = failure.reason();
        assert_ne!(reason, REFUSED);
        assert!(!reason.contains(project.part()?.as_str()), "{reason}");
        Ok(())
    }

    // -- Ledger und Anteil ----------------------------------------------------

    use super::released_fixture::Released;

    fn listed(jobs: &JobStore) -> TestResult<usize> {
        jobs.list(&harw_session_store::JobListQuery::default())
            .map(|page| page.jobs.len())
            .map_err(ctx("list jobs"))
    }

    fn origin_of(jobs: &JobStore, id: &WorkId) -> TestResult<Option<serde_json::Value>> {
        let record = jobs.get(id).map_err(ctx("get job"))?;
        Ok(record.input.get("origin").cloned())
    }

    #[test]
    fn admission_takes_the_origin_from_the_part_and_nowhere_else() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, spec) = part_job(&project)?;
        let jobs = JobStore::new(&part);
        let id = admit_memory_maintenance(&jobs, scope(), &spec).map_err(ctx("admit"))?;
        assert_eq!(
            origin_of(&jobs, &id)?,
            Some(serde_json::json!(project.project()?.as_str()))
        );

        let state = tempfile::tempdir().map_err(ctx("state"))?;
        let ordinary = tempfile::tempdir().map_err(ctx("project"))?;
        let jobs = JobStore::new(state.path());
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        spec.project_root = Some(ordinary.path().to_path_buf());
        spec.origin = Some(project_id("a")?);
        let id = admit_memory_maintenance(&jobs, scope(), &spec).map_err(ctx("admit"))?;
        assert_eq!(origin_of(&jobs, &id)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_root_of_another_ledger_is_refused_at_admission_and_at_run() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, own) = part_job(&project)?;
        write_candidate(&part.join("memories"))?;
        let ordinary = project.folder.with_file_name("meadow").join("memories");
        write_candidate(&ordinary)?;
        let with_root = |root: PathBuf| MemoryMaintenanceSpec {
            project_root: Some(root),
            ..own.clone()
        };
        let other = PartId::parse(&"c".repeat(64)).map_err(ctx("other part"))?;
        let other = project.parts().part_dir(&other);
        let rootless = MemoryMaintenanceSpec {
            project_root: None,
            ..own.clone()
        };
        let profile = Arc::new(JobStore::new(&project.profile_dir()));
        let isolated = Arc::new(JobStore::new(&part));
        for (jobs, spec) in [
            (&profile, own.clone()),
            (&profile, with_root(part.join("readers/x/memories"))),
            (&profile, with_root(ordinary.join("../memories"))),
            (&isolated, with_root(ordinary.clone())),
            (&isolated, with_root(other.join("memories"))),
            (&isolated, with_root(part.join("readers/memories"))),
            (&isolated, rootless),
        ] {
            let refused = JobMemoryError::WrongLedger.to_string();
            assert_eq!(
                admit_memory_maintenance(jobs, scope(), &spec),
                Err(refused.clone())
            );
            let outcome = run_memory_maintenance_job(
                spec,
                WorkId::new(),
                Arc::clone(jobs),
                std::future::pending::<()>(),
            )
            .await;
            assert_eq!(outcome, JobOutcome::Failed { reason: refused });
        }
        assert_eq!((listed(&profile)?, listed(&isolated)?), (0, 0));
        assert!(!part.join("memories/facts/tomaten.md").exists());
        assert!(!ordinary.join("facts/tomaten.md").exists());
        assert!(!other.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_a_part_is_recognised_before_the_root_exists() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, _) = part_job(&project)?;
        let to_part = project.home.join("notes");
        std::os::unix::fs::symlink(&part, &to_part).map_err(ctx("link part"))?;
        let to_parts = project.home.join("shelf");
        std::os::unix::fs::symlink(
            harw_home::project_parts_dir(&project.profile_dir()),
            &to_parts,
        )
        .map_err(ctx("link parts"))?;
        let jobs = JobStore::new(&project.profile_dir());
        for root in [
            to_part.join("missing/memories"),
            to_parts.join("c".repeat(64)).join("memories"),
        ] {
            assert!(!root.exists());
            assert_eq!(
                require_own_ledger(Some(&root), &jobs),
                Err(JobMemoryError::WrongLedger)
            );
        }
        let ordinary = project.home.join("missing/memories");
        assert_eq!(require_own_ledger(Some(&ordinary), &jobs), Ok(()));
        Ok(())
    }

    #[test]
    fn enqueuing_in_a_new_part_creates_its_record_before_the_ledger() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let part = project.layout()?.root;
        let mut services = project.services();
        services.insert(Arc::new(JobStore::new(&part)));
        let op = crate::knowledge_test_support::op_context(services)?;
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        spec.project_root = Some(part.join("memories"));
        enqueue_memory_maintenance(&op, &spec).map_err(ctx("enqueue"))?;
        let parts_root = harw_home::project_parts_dir(&project.profile_dir());
        assert!(active_part(&parts_root, &project.part()?).is_some());
        Ok(())
    }

    // -- Umhüllte Arbeit --------------------------------------------------------

    fn stored(kind: &str, input: serde_json::Value) -> TestResult<StoredJob> {
        let now = Timestamp::now();
        let mut job = Job::new(
            WorkId::new(),
            JobKind::Custom(kind.to_owned()),
            Budget {
                max_tokens: Some(7),
                max_wall: None,
                max_tool_calls: None,
            },
            RetryPolicy {
                max_attempts: 2,
                base_delay: SignedDuration::from_secs(30),
                factor: 2.0,
                max_delay: SignedDuration::from_secs(300),
                jitter: 0.0,
            },
            now,
        );
        job.mark_ready(now).map_err(ctx("ready"))?;
        Ok(StoredJob {
            job,
            scope: scope(),
            input,
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
    }

    fn cycle() -> TestResult<StoredJob> {
        stored("intent_cycle", serde_json::json!({ "objective": "beds" }))
    }

    fn source_ref(project: &str, part: &str) -> TestResult<ReleasedSourceRef> {
        Ok(ReleasedSourceRef {
            project: project_id(project)?,
            part: PartId::parse(&part.repeat(64)).map_err(ctx("part id"))?,
            epoch: 3,
        })
    }

    #[test]
    fn wrapping_changes_only_kind_and_input_and_can_be_undone() -> TestResult {
        let plain = cycle()?;
        let sources = vec![source_ref("a", "1")?, source_ref("b", "2")?];
        let wrapped = wrap_released_source(plain.clone(), project_id("c")?, sources.clone())
            .map_err(ctx("wrap"))?;
        assert!(is_released_source_kind(&wrapped.job.kind));
        assert_eq!(wrapped.job.id, plain.job.id);
        let (inner, work) = effective_job(&wrapped).map_err(ctx("unwrap"))?;
        assert_eq!(*inner, plain);
        let work = work.ok_or(TestError::Missing("released work"))?;
        assert_eq!((work.reader, work.sources), (project_id("c")?, sources));

        for kind in ["intent_cycle", "anything_else"] {
            let record = stored(kind, serde_json::json!({ "released": true }))?;
            let (same, work) = effective_job(&record).map_err(ctx("plain"))?;
            assert!(matches!(same, Cow::Borrowed(_)));
            assert!(work.is_none());
        }
        Ok(())
    }

    #[test]
    fn invalid_wrappers_are_refused_when_written_and_when_read() -> TestResult {
        let reader = project_id("c")?;
        let source = source_ref("a", "1")?;
        let wrapped = wrap_released_source(cycle()?, reader.clone(), vec![source.clone()])
            .map_err(ctx("wrap"))?;
        let personal = stored(
            "intent_cycle",
            serde_json::json!({ "personal_execution": null }),
        )?;
        for (record, sources) in [
            (wrapped.clone(), vec![source.clone()]),
            (
                stored("dream_run", serde_json::json!({}))?,
                vec![source.clone()],
            ),
            (personal, vec![source.clone()]),
            (cycle()?, Vec::new()),
            (cycle()?, vec![source.clone(), source.clone()]),
            (cycle()?, vec![source_ref("c", "1")?]),
        ] {
            assert_eq!(
                wrap_released_source(record, reader.clone(), sources).err(),
                Some(JobMemoryError::Malformed)
            );
        }
        for (field, value) in [
            ("schema_version", serde_json::json!(2)),
            ("work_kind", serde_json::json!(RELEASED_SOURCE_JOB_KIND)),
            ("sources", serde_json::json!([])),
            ("input", serde_json::json!({ "personal_execution": null })),
            ("unknown", serde_json::json!(1)),
        ] {
            let mut record = wrapped.clone();
            record.input[field] = value;
            assert_eq!(
                effective_job(&record).err(),
                Some(JobMemoryError::Malformed),
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn debug_output_and_errors_name_no_ids() -> TestResult {
        let released = Released::new()?;
        let record = wrapped_cycle(&released, "session-1")?;
        let (_, work) = effective_job(&record).map_err(ctx("unwrap"))?;
        let work = work.ok_or(TestError::Missing("released work"))?;
        let memory = open(&released, &record).map_err(ctx("open"))?;
        let texts = format!("{work:?} {:?} {memory:?}", work.sources);
        for secret in [
            work.reader.as_str(),
            work.sources[0].part.as_str(),
            work.sources[0].project.as_str(),
            "beds",
        ] {
            assert!(!texts.contains(secret), "{texts}");
        }
        Ok(())
    }

    // -- Prüfung vor jeder Jobart ------------------------------------------------

    fn open_plain(
        project: &IsolatedProject,
        ledger: &Path,
        cwd: &Path,
    ) -> TestResult<Result<JobMemory, JobMemoryError>> {
        Ok(JobMemory::open(
            &JobStore::new(ledger),
            &project.home,
            cwd,
            &cycle()?,
        ))
    }

    #[test]
    fn a_part_job_opens_only_in_its_own_ledger_and_folder() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, _) = part_job(&project)?;
        let elsewhere = project.folder.with_file_name("meadow");
        std::fs::create_dir_all(&elsewhere).map_err(ctx("other folder"))?;

        let memory = open_plain(&project, &part, &project.folder)?.map_err(ctx("open"))?;
        memory.check().map_err(ctx("check"))?;
        assert!(memory.is_isolated());
        assert_eq!(
            memory.fact_origin(),
            Some(OriginLabel::Project(project.project()?))
        );
        let own = part.join("memories");
        assert_eq!(memory.learning_root(Some(&own)), Ok(Some(own.as_path())));
        assert_eq!(memory.learning_root(None), Ok(None));
        for foreign in [elsewhere.join("memories"), part.join("readers/x/memories")] {
            assert_eq!(
                memory.learning_root(Some(&foreign)),
                Err(JobMemoryError::WrongLedger)
            );
        }

        let profile = project.profile_dir();
        for (ledger, cwd) in [(&part, &elsewhere), (&profile, &project.folder)] {
            assert_eq!(
                open_plain(&project, ledger, cwd)?.err(),
                Some(JobMemoryError::WrongLedger)
            );
        }
        let memory = open_plain(&project, &profile, &elsewhere)?.map_err(ctx("ordinary"))?;
        assert!(!memory.is_isolated());
        assert_eq!(
            memory.learning_root(Some(&own)),
            Err(JobMemoryError::WrongLedger)
        );
        let any = project.home.join("project-memories");
        assert_eq!(memory.learning_root(Some(&any)), Ok(Some(any.as_path())));
        Ok(())
    }

    #[test]
    fn a_deleted_part_stops_running_jobs_and_admits_no_new_ones() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let (part, _) = part_job(&project)?;
        let running = open_plain(&project, &part, &project.folder)?.map_err(ctx("open"))?;
        project
            .parts()
            .begin_delete(&project.part()?, &project.project()?)
            .map_err(ctx("begin delete"))?;
        assert_eq!(running.check(), Err(JobMemoryError::Changed));
        assert_eq!(
            open_plain(&project, &part, &project.folder)?.err(),
            Some(JobMemoryError::Unavailable)
        );
        Ok(())
    }

    #[test]
    fn a_withdrawn_right_stops_a_running_job() -> TestResult {
        let project = IsolatedProject::new(Reads {
            general: true,
            ..Reads::default()
        })?;
        let (part, _) = part_job(&project)?;
        let running = open_plain(&project, &part, &project.folder)?.map_err(ctx("open"))?;
        project.withdraw_general()?;
        assert_eq!(running.check(), Err(JobMemoryError::Changed));
        Ok(())
    }

    /// Ein Zyklus der Sitzung `session`, die den freigegebenen Anteil gelesen hat.
    fn wrapped_cycle(released: &Released, session: &str) -> TestResult<StoredJob> {
        released.read(&released.source.record, session)?;
        let context = released.context()?;
        let (reader, sources) = released_sources_of(&context, session)
            .map_err(ctx("released sources"))?
            .ok_or(TestError::Missing("released sources"))?;
        wrap_released_source(cycle()?, reader, sources).map_err(ctx("wrap"))
    }

    fn open(released: &Released, record: &StoredJob) -> Result<JobMemory, JobMemoryError> {
        JobMemory::open(
            &released.jobs(),
            &released.source.home,
            &released.folder,
            record,
        )
    }

    #[test]
    fn a_reading_session_names_its_sources_and_others_have_none() -> TestResult {
        let released = Released::new()?;
        let home = released.context()?;
        assert_eq!(released_sources_of(&home, "session-1"), Ok(None));
        released.read(&released.source.record, "session-1")?;
        let expected = ReleasedSourceRef {
            project: released.source.project()?,
            part: released.source.part()?,
            epoch: home
                .memory
                .reads()
                .sources
                .first()
                .ok_or(TestError::Missing("selected source"))?
                .epoch,
        };
        assert_eq!(
            released_sources_of(&home, "session-1"),
            Ok(Some((released.reader()?, vec![expected])))
        );
        assert_eq!(released_sources_of(&home, "session-2"), Ok(None));

        released.deselect(&released.source.record.id)?;
        let context = released.context()?;
        assert_eq!(
            released_sources_of(&context, "session-1"),
            Err(JobMemoryError::ReleaseEnded)
        );
        Ok(())
    }

    #[test]
    fn released_work_learns_only_into_the_area_of_its_reader() -> TestResult {
        let released = Released::new()?;
        let memory = open(&released, &wrapped_cycle(&released, "session-1")?)
            .map_err(ctx("open released work"))?;
        assert!(!memory.is_isolated());
        assert_eq!(
            memory.fact_origin(),
            Some(OriginLabel::Project(released.reader()?))
        );
        let part = released.source.layout()?.root;
        let area = part
            .join("readers")
            .join(released.reader.as_str())
            .join("memories");
        assert_eq!(memory.learning_root(Some(&area)), Ok(Some(area.as_path())));
        for foreign in [
            part.join("memories"),
            released.folder.join(".harw/memories"),
        ] {
            assert_eq!(
                memory.learning_root(Some(&foreign)),
                Err(JobMemoryError::WrongLedger)
            );
        }
        Ok(())
    }

    #[test]
    fn released_work_ends_with_its_release_and_is_not_revived_by_the_next() -> TestResult {
        let released = Released::new()?;
        let record = wrapped_cycle(&released, "session-1")?;
        let running = open(&released, &record).map_err(ctx("open"))?;
        running.check().map_err(ctx("check"))?;
        let id = &released.source.record.id;

        released.set_released(id, false)?;
        assert_eq!(running.check(), Err(JobMemoryError::ReleaseEnded));
        assert_eq!(
            open(&released, &record).err(),
            Some(JobMemoryError::ReleaseEnded)
        );
        released.set_released(id, true)?;
        released.select(id)?;
        assert_eq!(running.check(), Err(JobMemoryError::ReleaseEnded));
        assert_eq!(
            open(&released, &record).err(),
            Some(JobMemoryError::ReleaseEnded)
        );
        Ok(())
    }

    #[test]
    fn only_deselecting_a_source_of_the_job_stops_it() -> TestResult {
        let released = Released::new()?;
        let unrelated = released.add_source("orchard")?;
        let record = wrapped_cycle(&released, "session-1")?;
        let running = open(&released, &record).map_err(ctx("open"))?;
        released.deselect(&unrelated.id)?;
        running.check().map_err(ctx("unrelated source"))?;
        released.deselect(&released.source.record.id)?;
        assert_eq!(running.check(), Err(JobMemoryError::ReleaseEnded));
        assert_eq!(
            open(&released, &record).err(),
            Some(JobMemoryError::ReleaseEnded)
        );
        Ok(())
    }

    #[test]
    fn work_with_several_sources_learns_nothing() -> TestResult {
        let released = Released::new()?;
        let second = released.add_source("orchard")?;
        released.read(&second, "session-1")?;
        let memory = open(&released, &wrapped_cycle(&released, "session-1")?)
            .map_err(ctx("open released work"))?;
        let area = released
            .source
            .layout()?
            .root
            .join("readers")
            .join(released.reader.as_str())
            .join("memories");
        assert_eq!(memory.learning_root(None), Ok(None));
        assert_eq!(
            memory.learning_root(Some(&area)),
            Err(JobMemoryError::WrongLedger)
        );
        Ok(())
    }
}
