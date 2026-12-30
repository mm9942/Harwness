//! Verdrahtung des Projektgedächtnisses (Addendum B) in die Runtime-Montage.
//!
//! # Verantwortungsbereich
//! Dieses Modul kennt zwei Nähte zwischen `harw-core`/`harw-memory` und der
//! Montage in [`crate::assembly`]:
//!
//! - [`MemoryCaptureObserver`] implementiert
//!   [`harw_core::capture::ToolOutcomeObserver`] und leitet jedes
//!   Werkzeugergebnis der Wurzelsitzung an
//!   [`harw_memory::capture::ProjectMemoryCapture::record_tool_outcome`]
//!   weiter — die Erfassungsseite von „Erfassen → Konsolidieren → Abrufen“.
//! - [`MemoryConsolidationHook`] implementiert
//!   [`crate::assembly::SessionLifecycleHook`] und löst beim Ende einer
//!   Sitzung **synchron** den Flush und die Konsolidierung des
//!   Projektgedächtnisses aus (Addendum B, Präzisierung
//!   Konsolidierungszeitpunkt: kein `std::thread::spawn`, weil der Prozess
//!   sonst vor dem Thread enden kann, etwa bei einem TUI-Quit).
//!
//! Zusätzlich baut [`spawn_startup_sweep_job`] beim Aufbau der Wurzelsitzung
//! einen `memory_maintenance`-Job (Art des Job-Systems, Frist aus
//! `[memory]`), den ein Hintergrund-Thread ausführt, der liegengebliebene
//! `_incoming`-Kandidaten nach einem Absturz nachholt — dieser Fall läuft bewusst **nicht**
//! synchron, weil er den Start eines Laufs nicht verzögern darf.
//!
//! # Aufgelöster Gedächtniskontext
//! [`open_session_fact_stores`] und [`start_memory_jobs`] sowie die
//! `with_home_context`-Builder nehmen den einmal aufgelösten
//! [`ResolvedHomeContext`] (siehe [`crate::project_memory`]). Vor jedem
//! Schreiben wird er erneut geprüft; passt er nicht mehr, schreibt niemand.
//! Die älteren Funktionen ohne Kontext bedienen nur gewöhnliche Projekte.
//!
//! # Freigegebene Quellen
//! Hat der Chat aus dem freigegebenen Anteil eines anderen Projekts gelesen
//! ([`ReleasedReads::is_reader`]), gehen Werkzeugergebnisse nur noch in seinen
//! Leserbereich dort; ohne Leserbereich wird nichts erfasst. Rückmeldungen und
//! Digests entfallen in beiden Fällen.
//!
//! # Nebenläufigkeit
//! Beide Beobachter-Typen sind `Send + Sync` (sie halten nur ein geteiltes
//! `Arc<ProjectMemoryCapture>`, keine eigene innere Veränderlichkeit).
//! [`MemoryConsolidationHook::on_session_closed`] blockiert den aufrufenden
//! Thread bewusst (reine Dateioperationen); [`spawn_startup_sweep`] öffnet
//! stattdessen einen eigenen `std::thread`, benannt `"harw-memory-sweep"`.
//!
//! # Fehler
//! Kein eigener Fehlertyp: jeder Fehlschlag (Erfassung, Konsolidierung) wird
//! ausschließlich über `tracing::warn!` gemeldet — ein Problem im
//! Projektgedächtnis darf weder einen Tool-Aufruf noch das Ende einer
//! Sitzung scheitern lassen.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_core::capture::{ToolOutcome, ToolOutcomeObserver, ToolOutcomeStatus};
use harw_core::{DurableJobRunner, ExecutionControl, JobExecutionRegistry};
use harw_home::{
    MemoryRequest, ProjectMemoryState, ResolvedHomeContext, SessionBinding, UiaPrincipal,
};
use harw_job_runtime::{JobScope, WorkId};
use harw_memory::capture::{
    DECAY_MAX_UNUSED_DAYS, ProjectMemoryCapture, consolidate_memories_with_origin,
    consolidate_project_memories,
};
use harw_memory::consolidation::Deadline;
use harw_memory::{FactScope, FactStore};
use harw_ops::memory_job::{
    MemoryMaintenanceOp, MemoryMaintenanceSpec, admit_memory_maintenance,
    execute_memory_maintenance, run_memory_maintenance_job,
};
use harw_session_store::{ClaimRequest, JobStore};
use harw_types::{ApprovalActor, SessionId, TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};

use crate::assembly::SessionLifecycleHook;
use crate::project_memory::{
    self, ReleasedReads, SharedFactReader, fact_label, ledger_matches, loggable, may_create,
    may_write, write_origin,
};

/// Ob die Erfassungsfläche `capture` jetzt schreiben darf.
///
/// Mit Kontext muss er noch gelten, und `capture` muss an seiner Schreibwurzel
/// geöffnet sein. `None` ist ein noch nicht umgestellter Aufrufer.
fn may_capture(
    context: Option<&ResolvedHomeContext>,
    capture: &ProjectMemoryCapture,
    what: &'static str,
) -> bool {
    if context.is_some_and(|context| capture.memories_root() != context.project_home.memories_dir())
    {
        tracing::warn!(what, "memory.capture.foreign_root");
        return false;
    }
    may_write(context, what)
}

/// Leitet Werkzeugergebnisse der Wurzelsitzung in das Projektgedächtnis
/// weiter (Addendum B, „Erfassen“).
///
/// # Beschreibung
/// Hält nur eine geteilte [`ProjectMemoryCapture`] — die eigentliche
/// Erfassungslogik (Redaktion, Geheimnis-Pfade, episodischer Puffer) lebt
/// dort, dieser Typ ist ausschließlich die Naht zu
/// [`harw_core::capture::ToolOutcomeObserver`].
pub struct MemoryCaptureObserver {
    /// Die geteilte Erfassungsfläche des Projekts.
    capture: Arc<ProjectMemoryCapture>,
    /// Rückmeldungs-Tracker für gelieferte Fakten (optional).
    feedback: Option<Arc<harw_memory::feedback::FeedbackTracker>>,
    /// Digest-Schreiber der LLM-Extraktion (nur mit `[memory] llm_extraction`).
    digest: Option<harw_memory::llm_extract::DigestWriter>,
    /// Aufgelöster Gedächtniskontext; vor jedem Schreiben erneut geprüft.
    home_context: Option<Arc<ResolvedHomeContext>>,
    /// Was der Chat aus freigegebenen Quellen gelesen hat.
    released: Option<Arc<ReleasedReads>>,
}

impl MemoryCaptureObserver {
    /// Baut einen Beobachter für die gegebene Erfassungsfläche.
    ///
    /// # Argumente
    /// - `capture` (`Arc<ProjectMemoryCapture>`): die geteilte
    ///   Erfassungsfläche des Projekts, wie sie
    ///   [`crate::assembly::RuntimeAssemblyBuilder::build`] beim Öffnen des
    ///   Projekt-Homes best-effort anlegt.
    ///
    /// # Rückgabe
    /// Einen einsatzbereiten [`MemoryCaptureObserver`].
    #[must_use]
    pub fn new(capture: Arc<ProjectMemoryCapture>) -> Self {
        Self {
            capture,
            feedback: None,
            digest: None,
            home_context: None,
            released: None,
        }
    }

    /// Lenkt die Erfassung um, sobald der Chat aus einer freigegebenen Quelle
    /// gelesen hat.
    #[must_use]
    pub fn with_released_reads(mut self, reads: Option<Arc<ReleasedReads>>) -> Self {
        self.released = reads;
        self
    }

    fn reader(&self) -> Option<&ReleasedReads> {
        self.released.as_deref().filter(|reads| reads.is_reader())
    }

    /// Bindet den Gedächtniskontext der Sitzung. Danach schreibt der Beobachter
    /// nur, solange der Kontext gilt.
    #[must_use]
    pub fn with_home_context(mut self, context: Arc<ResolvedHomeContext>) -> Self {
        self.home_context = Some(context);
        self
    }

    /// Hängt den Digest-Schreiber der LLM-Extraktion an.
    #[must_use]
    pub fn with_digest(mut self, digest: Option<harw_memory::llm_extract::DigestWriter>) -> Self {
        self.digest = digest;
        self
    }

    /// Hängt den Rückmeldungs-Tracker an.
    #[must_use]
    pub fn with_feedback(
        mut self,
        feedback: Option<Arc<harw_memory::feedback::FeedbackTracker>>,
    ) -> Self {
        self.feedback = feedback;
        self
    }
}

impl ToolOutcomeObserver for MemoryCaptureObserver {
    /// Meldet das Ergebnis eines ausgeführten Werkzeugaufrufs an das
    /// Projektgedächtnis.
    ///
    /// # Beschreibung
    /// Übersetzt [`ToolOutcomeStatus::Error`] in `is_error = true` (jeder
    /// andere Status, derzeit nur [`ToolOutcomeStatus::Success`], in
    /// `false`) und ruft
    /// [`ProjectMemoryCapture::record_tool_outcome`] synchron auf. Ein
    /// Fehlschlag der Erfassung selbst wird von `record_tool_outcome`
    /// bereits nur geloggt (siehe dessen eigene Dokumentation) — dieser
    /// Aufrufer propagiert ohnehin nichts, die Methode gibt nichts zurück.
    ///
    /// # Nebenläufigkeit
    /// Wird synchron aus dem Turn-Loop-Pfad heraus aufgerufen; muss billig
    /// bleiben und darf nicht blockieren.
    fn on_tool_outcome(&self, session_id: &SessionId, outcome: &ToolOutcome<'_>) {
        let is_error = matches!(outcome.status, ToolOutcomeStatus::Error);
        if let Some(reads) = self.reader() {
            if let Some(area) = reads.area_capture() {
                area.record_tool_outcome(
                    session_id.as_str(),
                    outcome.tool_name,
                    outcome.arguments,
                    is_error,
                    outcome.output_text,
                );
            }
            return;
        }
        if !may_capture(self.home_context.as_deref(), &self.capture, "capture") {
            return;
        }
        if let Some(feedback) = &self.feedback {
            feedback.on_tool_outcome(session_id.as_str(), is_error);
        }
        self.capture.record_tool_outcome(
            session_id.as_str(),
            outcome.tool_name,
            outcome.arguments,
            is_error,
            outcome.output_text,
        );
    }

    /// Meldet eine Nutzernachricht an den Rückmeldungs-Tracker (Korrekturen).
    fn on_user_message(&self, session_id: &SessionId, text: &str) {
        if self.reader().is_some()
            || !may_capture(self.home_context.as_deref(), &self.capture, "digest")
        {
            return;
        }
        if let Some(feedback) = &self.feedback {
            feedback.on_user_message(session_id.as_str(), text);
        }
        if let Some(digest) = &self.digest {
            digest.append(
                session_id.as_str(),
                harw_memory::extraction::EntryRole::User,
                text,
            );
        }
    }

    /// Meldet eine Assistentenantwort an den Rückmeldungs-Tracker (Nutzung).
    fn on_assistant_message(&self, session_id: &SessionId, text: &str) {
        if self.reader().is_some()
            || !may_capture(self.home_context.as_deref(), &self.capture, "digest")
        {
            return;
        }
        if let Some(feedback) = &self.feedback {
            feedback.on_assistant_message(session_id.as_str(), text);
        }
        if let Some(digest) = &self.digest {
            digest.append(
                session_id.as_str(),
                harw_memory::extraction::EntryRole::Assistant,
                text,
            );
        }
    }

    fn on_turn_finished(&self, session_id: &SessionId) {
        if let Some(tracker) = &self.feedback {
            if self.reader().is_some()
                || !may_capture(self.home_context.as_deref(), &self.capture, "feedback close")
            {
                tracker.forget_session(session_id.as_str());
            } else {
                tracker.finish_turn(session_id.as_str());
            }
        }
    }
}

/// Löst beim Ende einer Sitzung Flush und Konsolidierung des
/// Projektgedächtnisses aus (Addendum B, „Konsolidieren“).
///
/// # Beschreibung
/// Siehe die „Präzisierung Konsolidierungszeitpunkt“ in Addendum B: beide
/// Schritte laufen **synchron** in [`Self::on_session_closed`], nicht in
/// einem eigenen Thread — ein `std::thread::spawn` könnte den Prozess
/// überleben (TUI-Quit, `OneShot`-Ende) und würde die Konsolidierung dann
/// nie zu Ende bringen.
pub struct MemoryConsolidationHook {
    /// Die geteilte Erfassungsfläche des Projekts.
    capture: Arc<ProjectMemoryCapture>,
    /// Aufgelöster Gedächtniskontext; vor dem Schreiben erneut geprüft.
    home_context: Option<Arc<ResolvedHomeContext>>,
    /// Was der Chat aus freigegebenen Quellen gelesen hat.
    released: Option<Arc<ReleasedReads>>,
}

impl MemoryConsolidationHook {
    /// Baut einen Haken für die gegebene Erfassungsfläche.
    ///
    /// # Argumente
    /// - `capture` (`Arc<ProjectMemoryCapture>`): dieselbe Erfassungsfläche
    ///   wie bei [`MemoryCaptureObserver::new`] — beide teilen sich einen
    ///   `Arc`, damit der Flush denselben Sitzungszustand sieht, den die
    ///   Erfassung zuvor befüllt hat.
    ///
    /// # Rückgabe
    /// Einen einsatzbereiten [`MemoryConsolidationHook`].
    #[must_use]
    pub fn new(capture: Arc<ProjectMemoryCapture>) -> Self {
        Self {
            capture,
            home_context: None,
            released: None,
        }
    }

    /// Schließt zusätzlich den Leserbereich ab, in dem der Chat gelernt hat.
    #[must_use]
    pub fn with_released_reads(mut self, reads: Option<Arc<ReleasedReads>>) -> Self {
        self.released = reads;
        self
    }

    /// Bindet den Gedächtniskontext der Sitzung. Danach läuft die
    /// Konsolidierung nur, solange er gilt, und neue Fakten tragen seine
    /// Herkunft.
    #[must_use]
    pub fn with_home_context(mut self, context: Arc<ResolvedHomeContext>) -> Self {
        self.home_context = Some(context);
        self
    }

    /// Flush und Konsolidierung einer Erfassungsfläche. Der Aufrufer hat
    /// geprüft, dass dorthin geschrieben werden darf; `shown` macht aus einem
    /// Fehler den Text für das Protokoll.
    fn close(
        &self,
        id: &SessionId,
        capture: &ProjectMemoryCapture,
        shown: impl Fn(&dyn std::fmt::Display) -> String,
    ) {
        capture.flush_session(id.as_str());

        let root = capture.memories_root();
        let result = match self.home_context.as_deref() {
            Some(bound) => consolidate_memories_with_origin(
                root,
                FactScope::Project,
                Deadline::default_deletion(),
                DECAY_MAX_UNUSED_DAYS,
                fact_label(&write_origin(bound)),
            )
            .map_err(|error| shown(&error)),
            None => consolidate_project_memories(root).map_err(|error| shown(&error)),
        };
        match result {
            Ok(report) => {
                tracing::info!(
                    session_id = %id,
                    merged = report.merged,
                    written = report.written,
                    deleted = report.deleted,
                    conflicts = report.conflicts,
                    "memory.consolidation.completed"
                );
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %id,
                    error = %error,
                    "memory.consolidation.failed"
                );
            }
        }
    }
}

impl SessionLifecycleHook for MemoryConsolidationHook {
    /// Schließt die Erfassung dieser Sitzung ab und konsolidiert das
    /// Projektgedächtnis synchron.
    ///
    /// # Beschreibung
    /// Ruft zuerst [`ProjectMemoryCapture::flush_session`] (schreibt den in
    /// dieser Sitzung gesammelten Zustand in den episodischen Puffer), dann
    /// [`consolidate_project_memories`] auf derselben Projekt-Wurzel. Beide
    /// Schritte sind reine Dateioperationen; ein interner
    /// `ConsolidationLock`-Konflikt (eine andere Sitzung konsolidiert
    /// gerade) wird von `consolidate_project_memories` selbst nur mit
    /// `tracing::debug!` übersprungen, nie propagiert — kein Ergebnis dieser
    /// Methode hängt davon ab.
    ///
    /// Mit gebundenem Kontext ([`Self::with_home_context`]) geschieht nichts
    /// davon, wenn er nicht mehr gilt. Hat der Chat aus einer freigegebenen
    /// Quelle gelernt, wird danach sein Leserbereich ebenso abgeschlossen.
    ///
    /// # Argumente
    /// - `id` (`&SessionId`): die beendete Sitzung (Wurzel oder Kind).
    ///
    /// # Fehler
    /// Kein propagierter Fehler: ein Fehlschlag der Konsolidierung wird nur
    /// mit `tracing::warn!` gemeldet, das Ende der Sitzung bleibt davon
    /// unberührt.
    fn on_session_closed(&self, id: &SessionId) {
        let context = self.home_context.as_deref();
        if may_capture(context, &self.capture, "consolidation") {
            self.close(id, &self.capture, |error| loggable(context, error));
        }
        if let Some(area) = self
            .released
            .as_ref()
            .filter(|reads| reads.is_reader())
            .and_then(|reads| reads.area_capture())
        {
            // Der Fehlertext könnte den Pfad des fremden Anteils nennen.
            self.close(id, &area, |_| {
                "details withheld for a released project".to_owned()
            });
        }
    }
}

/// Holt beim Start liegengebliebene `_incoming`-Kandidaten nach (Addendum B,
/// „Präzisierung Konsolidierungszeitpunkt“).
///
/// # Beschreibung
/// Öffnet einen eigenen, mit `"harw-memory-sweep"` benannten Thread, der die
/// Projekt-Konsolidierung einmal ausführt (ohne Ledger-Eintrag; mit Ledger
/// siehe [`spawn_startup_sweep_job`]). Anders als
/// [`MemoryConsolidationHook::on_session_closed`] läuft dieser Aufruf
/// **nicht** synchron: er hängt am Aufbau der Wurzelsitzung und darf deren
/// Start nicht verzögern — ein liegengebliebener Kandidat aus einem
/// abgestürzten vorherigen Lauf ist nicht dringend, nur „sollte irgendwann
/// nachgeholt werden“.
///
/// # Argumente
/// - `capture` (`Arc<ProjectMemoryCapture>`): die geteilte Erfassungsfläche,
///   deren Projekt-Wurzel ([`ProjectMemoryCapture::memories_root`]) der
///   Sweep konsolidiert.
///
/// # Nebenläufigkeit
/// Spawnt genau einen `std::thread`; der `JoinHandle` wird bewusst nicht
/// aufbewahrt — der Aufrufer (Montage) muss nicht auf den Sweep warten, und
/// ein Panic im Sweep-Thread bleibt lokal (kein `.join()`, das ihn
/// propagieren könnte).
pub fn spawn_startup_sweep(capture: Arc<ProjectMemoryCapture>) {
    let _ = spawn_startup_sweep_job(capture, None, &harw_config::MemorySection::default());
}

/// Werthalter der In-Prozess-Ausführung des Startup-Sweeps (Worker-Id beim
/// Claim im Job-Store).
pub const MEMORY_SWEEP_WORKER_ID: &str = "harw-runtime-memory-sweep";

/// Reiht den Startup-Sweep als echten Job der Art
/// [`harw_ops::memory_job::MEMORY_MAINTENANCE_JOB_KIND`] im Job-Store ein und
/// führt ihn ohne Verzögerung der Montage aus — [`spawn_startup_sweep`] mit
/// Ledger und Konfiguration.
///
/// # Beschreibung
/// Es gibt keine eigene Job-Mechanik und keine eigene Claim-Schleife: Der
/// Eintrag ist ein gewöhnlicher `memory_maintenance`-Job
/// (`harw_ops::memory_job::admit_memory_maintenance`), die Frist kommt aus
/// `[memory] sweep_deadline_secs` (Vorgabe 120 s). Weil Einstiege wie die TUI
/// keinen Job-Worker betreiben, führt der Thread `harw-memory-sweep` den Job
/// über die Executor-API des Job-Systems aus (`DurableJobRunner`: ein
/// atomarer Claim unter [`MEMORY_SWEEP_WORKER_ID`], Lease-Heartbeat, Commit)
/// mit demselben Handler-Treiber wie der Job-Worker von `harw serve`
/// (`run_memory_maintenance_job`). Der Job ist damit über die Job-Werkzeuge
/// abbrech- und einsehbar (`/ps work`, `/stop`); Abbruch erreicht den Handler
/// kooperativ. Fristablauf endet typisiert als `timed_out`, Abbruch als
/// `cancelled`. Läuft zugleich ein Worker, gewinnt, wer den Job zuerst
/// claimt; der Verlierer tut nichts.
///
/// Ohne Ledger (`jobs == None`) läuft dieselbe Arbeit unprotokolliert auf dem
/// Thread. Scheitert die Zulassung bei vorhandenem Ledger, läuft die Arbeit
/// **nicht** (fail closed: kein unprotokolliertes Aufräumen). Mit
/// `settings.enabled == false` geschieht nichts.
///
/// # Rückgabe
/// Der `JoinHandle` des Threads (Tests joinen ihn; die Montage nicht), oder
/// `None`, wenn nichts gestartet wurde.
pub fn spawn_startup_sweep_job(
    capture: Arc<ProjectMemoryCapture>,
    jobs: Option<Arc<JobStore>>,
    settings: &harw_config::MemorySection,
) -> Option<std::thread::JoinHandle<()>> {
    if !settings.enabled {
        return None;
    }
    let mut spec = MemoryMaintenanceSpec::new(
        MemoryMaintenanceOp::Sweep,
        settings.sweep_deadline_secs.max(1),
    );
    spec.project_root = Some(capture.memories_root().to_path_buf());
    spec.max_unused_days = i64::from(settings.max_unused_days);

    let ledger = match jobs {
        Some(jobs) => {
            let scope = JobScope::new(
                TenantId::from_str("local"),
                WorkspaceId::from_str("memory"),
                ApprovalActor::Operator {
                    id: MEMORY_JOB_HOLDER.to_owned(),
                },
            );
            match admit_memory_maintenance(&jobs, scope, &spec) {
                Ok(work_id) => Some((jobs, work_id)),
                Err(error) => {
                    tracing::warn!(%error, "memory.sweep.admit_failed");
                    return None;
                }
            }
        }
        None => None,
    };
    let builder = std::thread::Builder::new().name("harw-memory-sweep".to_owned());
    match builder.spawn(move || run_sweep(&spec, ledger)) {
        Ok(handle) => Some(handle),
        Err(error) => {
            tracing::warn!(%error, "memory.sweep.spawn_failed");
            None
        }
    }
}

/// Frist des Extraktionsjobs in Sekunden (ein Modellaufruf je Sitzung).
const LEARNING_EXTRACT_DEADLINE_SECS: u64 = 300;

/// Reiht – nur mit `[memory] llm_extraction` und vorhandenen Digests – einen
/// `learning_extract`-Job ein. Die Runtime führt ihn **nicht** selbst aus: ein
/// Job-Worker mit Modell-Provider (`harw serve`) claimt ihn; ohne Worker bleibt
/// er `Ready` und die (begrenzten) Digests liegen weiter. Nicht blockierend;
/// Fehler werden nur geloggt.
pub fn enqueue_learning_extract(
    memories_root: &std::path::Path,
    jobs: Option<&JobStore>,
    settings: &harw_config::MemorySection,
) {
    let Some(jobs) = jobs else { return };
    if !settings.enabled
        || !settings.llm_extraction
        || harw_memory::llm_extract::pending_sessions(memories_root).is_empty()
        || !memories_root.is_absolute()
    {
        return;
    }
    let spec = harw_ops::learning_job::LearningExtractSpec::new(
        memories_root.to_path_buf(),
        LEARNING_EXTRACT_DEADLINE_SECS,
    );
    let scope = JobScope::new(
        TenantId::from_str("local"),
        WorkspaceId::from_str("memory"),
        ApprovalActor::Operator {
            id: MEMORY_JOB_HOLDER.to_owned(),
        },
    );
    match harw_ops::learning_job::admit_learning_extract(jobs, scope, &spec) {
        Ok(work_id) => tracing::info!(%work_id, "memory.learning_extract.enqueued"),
        Err(error) => tracing::warn!(%error, "memory.learning_extract.admit_failed"),
    }
}

/// Startet die Gedächtnisjobs beim Aufbau der Wurzelsitzung: zuerst
/// [`enqueue_learning_extract`], dann [`spawn_startup_sweep_job`].
///
/// # Beschreibung
/// Nichts geschieht, wenn der Kontext nicht mehr gilt, `capture` nicht an seiner
/// Schreibwurzel geöffnet ist oder das Ledger nicht zu ihm gehört
/// ([`ledger_matches`]): Jobs eines isolierten Projekts stehen nur im Ledger
/// seines Teils.
///
/// # Rückgabe
/// Wie [`spawn_startup_sweep_job`].
pub fn start_memory_jobs(
    context: &ResolvedHomeContext,
    capture: Arc<ProjectMemoryCapture>,
    jobs: Option<Arc<JobStore>>,
    settings: &harw_config::MemorySection,
) -> Option<std::thread::JoinHandle<()>> {
    if !may_capture(Some(context), &capture, "memory jobs") {
        return None;
    }
    if jobs
        .as_ref()
        .is_some_and(|jobs| !ledger_matches(context, jobs))
    {
        tracing::warn!("memory.jobs.foreign_ledger");
        return None;
    }
    enqueue_learning_extract(capture.memories_root(), jobs.as_deref(), settings);
    spawn_startup_sweep_job(capture, jobs, settings)
}

/// Werthalter (Submitter) der Wartungsjobs der Runtime.
const MEMORY_JOB_HOLDER: &str = "memory-maintenance";

// Steuerung der In-Prozess-Ausführung unter dem `DurableJobRunner`: der
// Abbruch erreicht den Handler über das Job-Token des Runners, das
// Abschlusssignal setzt der Handler-Wrapper.
struct SweepControl {
    completion: tokio::sync::watch::Receiver<bool>,
}

impl ExecutionControl for SweepControl {
    fn request_graceful_cancel(&self) {}

    fn force_abort(&self) {}

    fn completion(&self) -> tokio::sync::watch::Receiver<bool> {
        self.completion.clone()
    }
}

// Führt den zugelassenen Sweep-Job über die Executor-API des Job-Systems
// (`DurableJobRunner`: Claim, Registry-Bindung, Heartbeat, Commit) aus —
// derselbe Handler-Treiber wie im Job-Worker. Es gibt hier keine eigene
// Claim-Schleife: der Runner claimt atomar; ein Worker, der den Job zuerst
// bekommt, gewinnt, der Verlierer tut nichts.
async fn run_through_executor(spec: MemoryMaintenanceSpec, jobs: Arc<JobStore>, work_id: WorkId) {
    let ttl = SignedDuration::from_secs(
        i64::try_from(spec.deadline_secs.saturating_add(60)).unwrap_or(i64::MAX),
    );
    let request = ClaimRequest {
        worker_id: MEMORY_SWEEP_WORKER_ID.to_owned(),
        lease_ttl: ttl,
        now: Timestamp::now(),
    };
    let runner = DurableJobRunner::new(Arc::clone(&jobs), Arc::new(JobExecutionRegistry::new()));
    let store = Arc::clone(&jobs);
    let id = work_id.clone();
    let result = runner
        .run_with_cancel(&work_id, &request, move |_claim, token| {
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            let control: Arc<dyn ExecutionControl> = Arc::new(SweepControl {
                completion: done_rx,
            });
            let operation = async move {
                let outcome = run_memory_maintenance_job(spec, id, store, async move {
                    token.cancelled().await;
                })
                .await;
                let _ = done_tx.send(true);
                outcome
            };
            (control, operation)
        })
        .await;
    match result {
        Ok(completion) => tracing::info!(
            %work_id,
            disposition = %completion.outcome.disposition(),
            "memory.startup_sweep.committed"
        ),
        Err(error) => {
            // Ein anderer Claimer (Job-Worker) war schneller, oder der Job
            // wurde abgebrochen: nichts zu tun.
            tracing::debug!(%error, %work_id, "memory.sweep.not_run");
        }
    }
}

// Thread-Körper des Sweeps. Mit Ledger läuft der Job über die Executor-API
// des Job-Systems; ohne Ledger läuft dieselbe Arbeit unprotokolliert.
fn run_sweep(spec: &MemoryMaintenanceSpec, ledger: Option<(Arc<JobStore>, WorkId)>) {
    let Some((jobs, work_id)) = ledger else {
        match execute_memory_maintenance(spec) {
            Ok(result) => tracing::info!(%result, "memory.startup_sweep.completed"),
            Err(failure) => {
                tracing::warn!(reason = %failure.reason(), "memory.startup_sweep.failed");
            }
        }
        return;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::warn!(%error, "memory.sweep.runtime_failed");
            return;
        }
    };
    runtime.block_on(run_through_executor(spec.clone(), jobs, work_id));
}

// ---------------------------------------------------------------------
// Fakten-Stores für jeden Einstieg
// ---------------------------------------------------------------------

/// Local source custody for the actual isolated project store of one root
/// runtime. This is intentionally not an authenticated network node or a
/// general MemoryReview grant. No selected fact or private bytes leave here.
pub(crate) struct LocalProjectFactSource {
    context: Arc<ResolvedHomeContext>,
    sessions_root: PathBuf,
    session: SessionId,
    generation: harw_types::ItemId,
    phase: std::sync::atomic::AtomicU8,
    mount: harw_memory::routing::mounted_facts::LocalFactMountCustody,
}
impl LocalProjectFactSource {
    const PREPARED: u8 = 0;
    const LIVE: u8 = 1;
    const CLOSED: u8 = 2;
    #[cfg(target_os = "linux")]
    pub(crate) fn pin(
        context: Arc<ResolvedHomeContext>,
        sessions_root: PathBuf,
        session: SessionId,
        store: Arc<FactStore>,
    ) -> Option<Self> {
        context.memory.recheck_pinned_policy().ok()?;
        let origin = fact_label(&write_origin(&context))?;
        let mount = harw_memory::routing::mounted_facts::LocalFactMountCustody::pin(
            store, &context.project_home.memories_dir(), &origin,
        )?;
        let source = Self {
            context, sessions_root, session, mount,
            generation: harw_types::ItemId::new(),
            phase: std::sync::atomic::AtomicU8::new(Self::PREPARED),
        };
        source.checked_revision()?;
        Some(source)
    }

    /// The actual root was successfully issued. Closing wins even if it
    /// races this activation. A failed or closed assembly cannot reopen it.
    pub(crate) fn activate(&self) {
        use std::sync::atomic::Ordering;
        if self.checked_revision().is_some() {
            let _ = self.phase.compare_exchange(
                Self::PREPARED, Self::LIVE, Ordering::AcqRel, Ordering::Acquire,
            );
        }
    }

    /// Seal before calling potentially blocking lifecycle hooks.
    pub(crate) fn close(&self) {
        self.phase.store(Self::CLOSED, std::sync::atomic::Ordering::Release);
    }

    /// Local source revision only, while this actual root remains issued.
    /// No evidence truth or model-dispatch authorization is returned.
    pub(crate) fn current_revision(&self) -> Option<harw_types::ContentDigest> {
        use std::sync::atomic::Ordering;
        if self.phase.load(Ordering::Acquire) != Self::LIVE {
            return None;
        }
        let revision = self.checked_revision()?;
        (self.phase.load(Ordering::Acquire) == Self::LIVE).then_some(revision)
    }

    /// Separate selected local Memory metadata/feedback read. No general
    /// source grant follows from the custody revision; the host must authorize
    /// this exact purpose and selection independently before and after read.
    pub(crate) fn read_selected_memory_features(&self,expected:harw_types::ContentDigest,
        name:&str,selection:harw_memory::routing::mounted_facts::LocalMemoryFactSelection,
        mut current:impl FnMut()->bool)
        ->Option<harw_memory::routing::mounted_facts::LocalMemoryFactObservation> {
        let mut live=|| self.current_revision()==Some(expected) && current()
            && self.current_revision()==Some(expected);
        if !live() { return None; }
        let value=self.mount.read_selected_memory_features(name,selection,|_,_|live())?;
        live().then_some(value)
    }

    fn checked_revision(&self) -> Option<harw_types::ContentDigest> {
        use harw_memory::{PartId, PartState, ProjectPartStore};
        let memory = &self.context.memory;
        memory.recheck_pinned_policy().ok()?;
        if !self.mount.is_current() {
            return None;
        }
        let layout = memory.part_layout()?;
        let part = memory.part()?;
        let project = memory.project()?;
        if harw_session_store::session_part(&self.sessions_root, &self.session)
            .ok()??.as_str() != part.as_str()
            || harw_session_store::TranscriptStore::new(&self.sessions_root)
                .catalog_session_purpose(&self.session).ok()?.is_some()
        {
            return None;
        }
        let parts = ProjectPartStore::new(layout.root.parent()?);
        let id = PartId::parse(part.as_str()).ok()?;
        let record = parts.load(&id).ok()??;
        if parts.part_dir(&id) != layout.root
            || record.part() != &id || record.state() != PartState::Active
            || record.project().as_str() != project.as_str()
            || !record.bound_sessions().contains(self.session.as_str())
        {
            return None;
        }
        // A durable session can be reopened in a new assembly. The live
        // owner generation is distinct from record identity and cannot be
        // reconstructed from the old session, policy or directory.
        let bytes = serde_json::to_vec(&("harw.memory.local-source-custody/v2",
            &self.generation, &self.session, project.as_str(), memory.project_root(),
            memory.policy_revision()?, part.as_str(), record.revision(), &self.sessions_root,
        )).ok()?;
        if parts.load(&id).ok()?? != record
            || harw_session_store::session_part(&self.sessions_root, &self.session)
                .ok()??.as_str() != part.as_str()
            || harw_session_store::TranscriptStore::new(&self.sessions_root)
                .catalog_session_purpose(&self.session).ok()?.is_some()
            || !self.mount.is_current()
        {
            return None;
        }
        memory.recheck_pinned_policy().ok()?;
        Some(harw_types::ContentDigest::of(&bytes))
    }
}

/// Die Fakten-Stores einer Sitzung, siehe [`open_session_fact_stores`].
#[derive(Default)]
pub struct SessionFactStores {
    /// Fakten des Projekts, beim isolierten Projekt die seines Teils.
    pub project: Option<Arc<FactStore>>,
    /// Schreibbare Fakten des Profils; bei einem isolierten Projekt immer
    /// `None`.
    pub global: Option<Arc<FactStore>>,
    /// Nur lesende, gefilterte Sicht auf die Fakten des Profils für ein
    /// isoliertes Projekt mit Leserecht.
    pub shared: Option<SharedFactReader>,
}

/// Öffnet die Fakten-Stores der Sitzung aus ihrem aufgelösten Kontext
/// (best-effort, Fehler nur `tracing::warn!`).
///
/// # Beschreibung
/// - Gewöhnliches Projekt: Projekt- und Profil-Fakten an den bisherigen Orten.
/// - Isoliertes Projekt: nur die Fakten seines Teils. Den Profil-Store gibt es
///   höchstens lesend, weil schon Nutzungszähler und Rückmeldungen in ihn
///   schrieben.
/// - Ohne Schreibwurzel: nichts.
///
/// Neue Fakten tragen die Herkunft des Projekts, soweit sie bekannt ist.
#[must_use]
pub fn open_session_fact_stores(context: &Arc<ResolvedHomeContext>) -> SessionFactStores {
    if !may_create(context, "facts") {
        return SessionFactStores::default();
    }
    let open = |root: PathBuf, scope: FactScope| match FactStore::open(root, scope) {
        Ok(store) => Some(Arc::new(match fact_label(&write_origin(context)) {
            Some(label) => store.with_origin(label),
            None => store,
        })),
        Err(error) => {
            tracing::warn!(
                scope = scope.as_str(),
                error = %loggable(Some(context), &error),
                "harw-memory: konnte Fakten-Wurzel nicht öffnen"
            );
            None
        }
    };
    let project = open(context.project_home.memories_dir(), FactScope::Project);
    if context.memory.state() == ProjectMemoryState::Isolated {
        SessionFactStores {
            project,
            global: None,
            shared: SharedFactReader::open(context),
        }
    } else {
        SessionFactStores {
            project,
            global: open(context.profile_dir.join("memories"), FactScope::Global),
            shared: None,
        }
    }
}

/// Löst den Kontext für Aufrufer auf, die keinen haben: mit dem Profil selbst
/// als Identität und einer neuen Sitzung. Schreibt nichts.
fn resolve_profile_context(home: &Path, cwd: &Path) -> Result<ResolvedHomeContext, String> {
    let home = std::path::absolute(home).map_err(|error| error.to_string())?;
    let profile = harw_home::active_profile_name(&home);
    let project = harw_home::project::discover_project(cwd, &[])
        .map_err(|error| format!("konnte Projekt-Root nicht ermitteln: {error}"))?;
    let request = MemoryRequest {
        principal: UiaPrincipal::profile_root(profile.as_str())
            .map_err(|error| error.to_string())?,
        part_base: harw_home::profile_dir(&home, &profile).map_err(|error| error.to_string())?,
        home,
        cwd: cwd.to_path_buf(),
        project,
        session: SessionBinding::New,
    };
    project_memory::resolve_home_context(&request, &profile).map_err(|error| error.to_string())
}

/// `<projekt>/.harw/memories` für Aufrufer ohne aufgelösten Kontext.
///
/// Nur ein gewöhnliches Projekt hat ein Ergebnis; bei jedem anderen Zustand und
/// jedem Fehler entsteht nichts.
fn ordinary_memories_dir(home: &Path, cwd: &Path) -> Option<PathBuf> {
    let context = match resolve_profile_context(home, cwd) {
        Ok(context) => context,
        Err(error) => {
            tracing::warn!(%error, "harw-memory: Projekt-Gedächtnis nicht auflösbar");
            return None;
        }
    };
    if context.memory.state() != ProjectMemoryState::Ordinary {
        tracing::warn!("harw-memory: kein gewöhnliches Projekt, Fakten bleiben geschlossen");
        return None;
    }
    let root = context.memory.write_root()?.join("memories");
    if let Err(error) = project_memory::prepare_project_home(&context) {
        tracing::warn!(%error, "harw-memory: konnte Projekt-Home nicht anlegen");
        return None;
    }
    Some(root)
}

fn open_ordinary_project_facts(root: &Path) -> Option<Arc<FactStore>> {
    match FactStore::open(root, FactScope::Project) {
        Ok(store) => Some(Arc::new(store)),
        Err(error) => {
            tracing::warn!(
                path = %root.display(),
                %error,
                "harw-memory: konnte Projekt-Fakten-Wurzel nicht öffnen"
            );
            None
        }
    }
}

/// Öffnet die Projekt-Fakten-Wurzel von `cwd` (best-effort).
///
/// `None` bei jedem Fehlschlag der Projekterkennung oder des Öffnens und für
/// jedes nicht gewöhnliche Projekt; nur `tracing::warn!`. Sitzungen mit
/// aufgelöstem Kontext nehmen [`open_session_fact_stores`].
#[must_use]
pub fn open_project_fact_store(cwd: &Path) -> Option<Arc<FactStore>> {
    let home = match harw_home::home_dir() {
        Ok(home) => home,
        Err(error) => {
            tracing::warn!(%error, "harw-memory: konnte Root-Space nicht ermitteln");
            return None;
        }
    };
    open_ordinary_project_facts(&ordinary_memories_dir(&home, cwd)?)
}

/// Öffnet die globale Fakten-Wurzel des aktiven Profils
/// (`<home>/profiles/<profil>/memories`), best-effort.
///
/// `None`, wenn das Profilverzeichnis nicht aufgelöst oder die Wurzel nicht
/// geöffnet werden kann (nur `tracing::warn!`) — ein Gedächtnisproblem darf
/// nie einen Start verhindern.
///
/// Der Store ist schreibbar. Eine Sitzung in einem isolierten Projekt darf ihn
/// nie bekommen; dafür gibt es [`open_session_fact_stores`].
#[must_use]
pub fn open_global_fact_store(home: &Path) -> Option<Arc<FactStore>> {
    let profile_name = harw_home::active_profile_name(home);
    let profile = match harw_home::profile_dir(home, &profile_name) {
        Ok(profile) => profile,
        Err(error) => {
            tracing::warn!(
                %error,
                "harw-memory: konnte Profilverzeichnis für Fakten nicht auflösen"
            );
            return None;
        }
    };
    let root = profile.join("memories");
    match FactStore::open(&root, FactScope::Global) {
        Ok(store) => Some(Arc::new(store)),
        Err(error) => {
            tracing::warn!(
                path = %root.display(),
                %error,
                "harw-memory: konnte globale Fakten-Wurzel nicht öffnen"
            );
            None
        }
    }
}

/// Gemeinsamer Helfer aller Einstiege: `(projekt, global)`-Fakten-Stores.
///
/// Wird von `harw-cli` (Chat) und — als Vorgabe, wenn der Aufrufer keine
/// Stores übergibt — von `RuntimeAssemblyBuilder::build` für jeden Einstieg
/// genutzt, damit kein Einstieg (Gateway, Web, Jobs, …) den globalen
/// Gedächtnis-Recall verliert.
///
/// Bedient nur gewöhnliche Projekte. Ist `cwd` isoliert, gesperrt oder nicht
/// auflösbar, sind beide `None` und nichts wird angelegt.
#[must_use]
pub fn open_fact_stores(
    home: &Path,
    cwd: &Path,
) -> (Option<Arc<FactStore>>, Option<Arc<FactStore>>) {
    let Some(root) = ordinary_memories_dir(home, cwd) else {
        return (None, None);
    };
    (
        open_ordinary_project_facts(&root),
        open_global_fact_store(home),
    )
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    use crate::project_memory::fixture::{Reads, World, files, part_root};
    use harw_job_runtime::JobState;
    use harw_memory::llm_extract::{DigestWriter, pending_sessions};
    use harw_session_store::JobListQuery;

    type TestError = Box<dyn std::error::Error>;
    type TestResult<T = ()> = Result<T, TestError>;

    fn capture(root: &Path) -> TestResult<Arc<ProjectMemoryCapture>> {
        Ok(Arc::new(ProjectMemoryCapture::open(root)?))
    }

    #[test]
    fn sweep_is_a_real_memory_maintenance_job_completed_off_thread() -> TestResult {
        let state = tempfile::tempdir()?;
        let memories = tempfile::tempdir()?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let handle = spawn_startup_sweep_job(
            capture(memories.path())?,
            Some(Arc::clone(&jobs)),
            &harw_config::MemorySection::default(),
        )
        .ok_or("sweep thread must start")?;
        handle.join().map_err(|_| "sweep thread panicked")?;

        let page = jobs.list(&JobListQuery::default())?;
        let record = page.jobs.first().ok_or("job record")?;
        assert!(harw_ops::memory_job::is_memory_maintenance_kind(
            &record.job.kind
        ));
        assert_eq!(record.job.state, JobState::Completed);
        // Frist aus der Job-Payload: Vorgabe 120 s.
        assert_eq!(record.input["deadline_secs"], 120);
        Ok(())
    }

    #[test]
    fn sweep_failure_is_recorded_as_failed() -> TestResult {
        let state = tempfile::tempdir()?;
        let memories = tempfile::tempdir()?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        // Wurzel fehlt: der Handler scheitert, der Job endet `Failed`.
        spec.project_root = None;
        let scope = JobScope::new(
            TenantId::from_str("local"),
            WorkspaceId::from_str("memory"),
            ApprovalActor::Operator {
                id: MEMORY_JOB_HOLDER.to_owned(),
            },
        );
        let work_id = admit_memory_maintenance(&jobs, scope, &spec)?;
        run_sweep(&spec, Some((Arc::clone(&jobs), work_id.clone())));
        assert_eq!(jobs.get(&work_id)?.job.state, JobState::Failed);
        drop(memories);
        Ok(())
    }

    #[test]
    fn disabled_memory_starts_nothing_and_admits_nothing() -> TestResult {
        let state = tempfile::tempdir()?;
        let memories = tempfile::tempdir()?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let settings = harw_config::MemorySection {
            enabled: false,
            ..harw_config::MemorySection::default()
        };
        let handle = spawn_startup_sweep_job(
            capture(memories.path())?,
            Some(Arc::clone(&jobs)),
            &settings,
        );
        assert!(handle.is_none());
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        Ok(())
    }

    #[test]
    fn a_job_claimed_elsewhere_is_not_run_a_second_time() -> TestResult {
        let state = tempfile::tempdir()?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let mut spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        spec.project_root = None;
        let scope = JobScope::new(
            TenantId::from_str("local"),
            WorkspaceId::from_str("memory"),
            ApprovalActor::Operator {
                id: MEMORY_JOB_HOLDER.to_owned(),
            },
        );
        let work_id = admit_memory_maintenance(&jobs, scope, &spec)?;
        // Ein anderer Worker claimt zuerst.
        let _other = jobs.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "other-worker".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now: Timestamp::now(),
            },
        )?;
        run_sweep(&spec, Some((Arc::clone(&jobs), work_id.clone())));
        // Unser Thread hat nichts abgeschlossen: der Job läuft weiter.
        let record = jobs.get(&work_id)?;
        assert_eq!(record.job.state, JobState::Running);
        assert_eq!(
            record.lease.as_ref().map(|lease| lease.holder.as_str()),
            Some("other-worker"),
            "the foreign claim is untouched"
        );
        Ok(())
    }

    #[test]
    fn exactly_one_worker_id_claims_the_sweep_through_the_executor_api() -> TestResult {
        let state = tempfile::tempdir()?;
        let memories = tempfile::tempdir()?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let handle = spawn_startup_sweep_job(
            capture(memories.path())?,
            Some(Arc::clone(&jobs)),
            &harw_config::MemorySection::default(),
        )
        .ok_or("sweep thread must start")?;
        handle.join().map_err(|_| "sweep thread panicked")?;
        let record = jobs.list(&JobListQuery::default())?.jobs.remove(0);
        // One claim (epoch 1), then committed by the same fenced lease.
        assert_eq!(record.lease_epoch, 1);
        assert_eq!(record.job.state, JobState::Completed);
        assert!(record.lease.is_none());
        assert_eq!(
            record.disposition(),
            harw_job_runtime::JobDisposition::Succeeded
        );
        Ok(())
    }

    #[test]
    fn a_sweep_cancelled_before_it_ran_stays_cancelled_and_runs_nothing() -> TestResult {
        let state = tempfile::tempdir()?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let spec = MemoryMaintenanceSpec::new(MemoryMaintenanceOp::Sweep, 30);
        let scope = JobScope::new(
            TenantId::from_str("local"),
            WorkspaceId::from_str("memory"),
            ApprovalActor::Operator {
                id: MEMORY_JOB_HOLDER.to_owned(),
            },
        );
        let work_id = admit_memory_maintenance(&jobs, scope, &spec)?;
        jobs.cancel(
            &work_id,
            &harw_session_store::CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "operator".to_owned(),
                },
                reason: "no thanks".to_owned(),
            },
        )?;
        run_sweep(&spec, Some((Arc::clone(&jobs), work_id.clone())));
        let record = jobs.get(&work_id)?;
        assert_eq!(record.job.state, JobState::Cancelled);
        assert_eq!(record.lease_epoch, 0, "never claimed");
        Ok(())
    }

    #[test]
    fn observer_writes_a_digest_only_when_given_a_writer_and_the_job_is_enqueued_only_with_the_flag()
    -> TestResult {
        use harw_core::capture::ToolOutcomeObserver;
        let root = tempfile::tempdir()?;
        let memories = root.path().join("memories");
        let capture = Arc::new(ProjectMemoryCapture::open(&memories)?);
        let session = SessionId::from_str("sess-1");
        let plain = MemoryCaptureObserver::new(Arc::clone(&capture));
        plain.on_user_message(&session, "Nutze immer nextest");
        assert!(harw_memory::llm_extract::pending_sessions(&memories).is_empty());

        let observer = MemoryCaptureObserver::new(capture)
            .with_digest(Some(harw_memory::llm_extract::DigestWriter::new(&memories)));
        observer.on_user_message(&session, "Nutze immer nextest");
        assert_eq!(
            harw_memory::llm_extract::pending_sessions(&memories),
            vec!["sess-1".to_owned()]
        );

        let state = tempfile::tempdir()?;
        let jobs = JobStore::new(state.path());
        let mut settings = harw_config::MemorySection::default();
        enqueue_learning_extract(&memories, Some(&jobs), &settings);
        let none = jobs.list(&harw_session_store::JobListQuery::default())?;
        assert!(none.jobs.is_empty(), "flag off: nothing enqueued");
        settings.llm_extraction = true;
        enqueue_learning_extract(&memories, Some(&jobs), &settings);
        let page = jobs.list(&harw_session_store::JobListQuery::default())?;
        assert_eq!(page.jobs.len(), 1);
        assert!(harw_ops::learning_job::is_learning_extract_kind(
            &page.jobs[0].job.kind
        ));
        Ok(())
    }

    #[test]
    fn legacy_stores_open_nothing_in_an_isolated_folder() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("garden")?;
        world.isolate(&folder, Reads::default())?;
        let before = files(&world.home)?;

        let (project, global) = open_fact_stores(&world.home, &folder);
        assert!(project.is_none() && global.is_none());
        assert_eq!(files(&world.home)?, before);
        assert!(!folder.join(".harw/memories").exists());
        assert!(!world.profile_dir().join("memories").exists());
        Ok(())
    }

    #[test]
    fn an_ordinary_project_keeps_the_same_fact_roots_on_both_ways() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("plain")?;
        let (project, global) = open_fact_stores(&world.home, &folder);
        let legacy = project.ok_or("legacy project facts")?;
        assert!(global.is_some());

        let stores = open_session_fact_stores(&world.open(&folder)?);
        let current = stores.project.ok_or("project facts")?;
        let shared = stores.global.ok_or("profile facts")?;
        assert!(stores.shared.is_none());
        assert_eq!(
            current.path_for("probe")?,
            folder.join(".harw/memories/facts/probe.md")
        );
        assert_eq!(legacy.path_for("probe")?, current.path_for("probe")?);
        assert_eq!(
            shared.path_for("probe")?,
            world.profile_dir().join("memories/facts/probe.md")
        );
        Ok(())
    }

    #[test]
    fn an_isolated_project_never_gets_a_writable_profile_store() -> TestResult {
        let world = World::new()?;
        FactStore::open(world.profile_dir().join("memories"), FactScope::Global)?;
        let general = Reads {
            general: true,
            ..Reads::default()
        };
        for (name, reads, readable) in
            [("closed", Reads::default(), false), ("open", general, true)]
        {
            let (_, context) = world.isolated(name, reads)?;
            let stores = open_session_fact_stores(&context);
            assert!(stores.global.is_none());
            assert_eq!(stores.shared.is_some(), readable);
            assert_eq!(
                stores.project.ok_or("part facts")?.path_for("probe")?,
                part_root(&context)?.join("memories/facts/probe.md")
            );
        }
        Ok(())
    }

    #[test]
    fn nothing_opens_without_a_write_root() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("plain")?;
        world.damage_registry()?;
        let stores = open_session_fact_stores(&world.open(&folder)?);
        assert!(stores.project.is_none() && stores.global.is_none() && stores.shared.is_none());
        assert!(open_fact_stores(&world.home, &folder).0.is_none());
        assert!(!folder.join(".harw").exists());
        Ok(())
    }

    #[test]
    fn capture_and_consolidation_stop_when_the_part_is_deleted() -> TestResult {
        let world = World::new()?;
        let (record, context) = world.isolated("garden", Reads::default())?;
        let memories = context.project_home.memories_dir();
        let capture = capture(&memories)?;
        let observer = MemoryCaptureObserver::new(Arc::clone(&capture))
            .with_digest(Some(DigestWriter::new(&memories)))
            .with_home_context(Arc::clone(&context));
        let hook = MemoryConsolidationHook::new(Arc::clone(&capture))
            .with_home_context(Arc::clone(&context));
        let first = SessionId::from_str("sess-1");
        observer.on_user_message(&first, "Nutze immer nextest");
        assert_eq!(pending_sessions(&memories), vec!["sess-1".to_owned()]);

        world.delete(&record)?;
        let before = files(&memories)?;
        let second = SessionId::from_str("sess-2");
        observer.on_user_message(&second, "Nutze immer nextest");
        observer.on_assistant_message(&second, "Gut.");
        hook.on_session_closed(&first);
        assert_eq!(files(&memories)?, before);

        let jobs = Arc::new(JobStore::new(&part_root(&context)?));
        let settings = harw_config::MemorySection::default();
        assert!(start_memory_jobs(&context, capture, Some(Arc::clone(&jobs)), &settings).is_none());
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        Ok(())
    }

    #[test]
    fn a_capture_of_another_root_writes_nothing() -> TestResult {
        let world = World::new()?;
        let (_, context) = world.isolated("garden", Reads::default())?;
        let foreign = world.folder("foreign/memories")?;
        let observer = MemoryCaptureObserver::new(capture(&foreign)?)
            .with_digest(Some(DigestWriter::new(&foreign)))
            .with_home_context(context);
        observer.on_user_message(&SessionId::from_str("sess-1"), "Nutze immer nextest");
        assert!(pending_sessions(&foreign).is_empty());
        Ok(())
    }

    #[test]
    fn memory_jobs_of_an_isolated_project_need_the_ledger_of_its_part() -> TestResult {
        let world = World::new()?;
        let (_, context) = world.isolated("garden", Reads::default())?;
        let capture = capture(&context.project_home.memories_dir())?;
        let settings = harw_config::MemorySection::default();

        let profile = Arc::new(JobStore::new(&world.profile_dir()));
        let refused = start_memory_jobs(
            &context,
            Arc::clone(&capture),
            Some(Arc::clone(&profile)),
            &settings,
        );
        assert!(refused.is_none());
        assert!(profile.list(&JobListQuery::default())?.jobs.is_empty());

        let own = Arc::new(JobStore::new(&part_root(&context)?));
        let handle = start_memory_jobs(&context, capture, Some(Arc::clone(&own)), &settings)
            .ok_or("sweep thread must start")?;
        handle.join().map_err(|_| "sweep thread panicked")?;
        assert_eq!(own.list(&JobListQuery::default())?.jobs.len(), 1);
        Ok(())
    }

    fn failed_call(observer: &MemoryCaptureObserver, session: &SessionId, text: &str) {
        observer.on_tool_outcome(
            session,
            &ToolOutcome {
                tool_name: "shell",
                arguments: &serde_json::json!({ "command": text }),
                status: ToolOutcomeStatus::Error,
                output_text: text,
            },
        );
    }

    #[test]
    fn a_reader_learns_into_the_area_of_its_source_only() -> TestResult {
        for two in [false, true] {
            let world = World::new()?;
            let principal = World::principal()?;
            let first = world.released("garden", &principal)?;
            let second = world.released("cellar", &principal)?;
            let mut sources = vec![&first];
            if two {
                sources.push(&second);
            }
            let folder = world.reader("shop", &principal, &sources)?;
            let session = SessionId::from_str("sess-1");
            world.start_chat(&session)?;
            let reads = world.reads(&folder, &session)?;

            let context = world.open(&folder)?;
            let memories = context.project_home.memories_dir();
            let capture = capture(&memories)?;
            let observer = MemoryCaptureObserver::new(Arc::clone(&capture))
                .with_digest(Some(DigestWriter::new(&memories)))
                .with_home_context(Arc::clone(&context))
                .with_released_reads(Some(Arc::clone(&reads)));
            let hook = MemoryConsolidationHook::new(capture)
                .with_home_context(context)
                .with_released_reads(Some(Arc::clone(&reads)));
            let mentions = |root: &Path, text: &str| -> TestResult<bool> {
                Ok(files(root)?
                    .iter()
                    .any(|(_, content)| String::from_utf8_lossy(content).contains(text)))
            };

            failed_call(&observer, &session, "beforehand");
            World::admit_all(&reads)?;
            failed_call(&observer, &session, "afterwards");
            observer.on_user_message(&session, "Nutze immer nextest");
            assert!(pending_sessions(&memories).is_empty());
            let area = reads.learning_area();
            assert_eq!(area.is_none(), two);

            hook.on_session_closed(&session);
            assert!(mentions(&memories, "beforehand")?);
            assert!(!mentions(&memories, "afterwards")?);
            if let Some(area) = area {
                assert!(mentions(&area, "afterwards")?);
                assert!(!mentions(&area, "beforehand")?);
            } else {
                let parts = harw_home::project_parts_dir(&world.profile_dir());
                assert!(!mentions(&parts, "afterwards")?);
            }
        }
        Ok(())
    }
}
