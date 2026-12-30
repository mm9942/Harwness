//! Durable job consumer for `harw serve`.
//!
//! Jobs arrive here with their authority already resolved by admission.  Three
//! job families are executed, and they differ in exactly one thing: how much
//! authority the turn is allowed to carry.
//!
//! * [`JobKind::Worker`] / [`JobKind::Dream`] — a trusted `prompt`/`task`
//!   string is turned into one durable assistant turn under the runtime entry
//!   `EntryKind::JobPrompt`: no tools, no permissions, no ambient authority.
//! * [`JobKind::Custom`] named
//!   [`harw_channel_telegram::TELEGRAM_WORK_REQUEST_JOB_KIND`] — ein über
//!   Telegram eingereichter, geprüfter und genehmigter Auftrag
//!   (`crate::telegram_launcher::TelegramWorkPayload`).  Der digest-geprüfte
//!   Aufgabentext läuft als genau derselbe Prompt-Turn wie ein Prompt-Job
//!   (`EntryKind::JobPrompt`, gleiche Budget- und Wanduhr-Deckelung, keine
//!   Werkzeuge, keine Rechte).  Der Einreicher darf hier ein
//!   `ApprovalActor::ChannelPeer` sein — die Genehmigung ist bereits im
//!   Telegram-Auftragsfluss erfolgt; Lease- und Scope-Zaun gelten unverändert.
//!   Eine fehlerhafte Payload beendet den Job endgültig als `Failed` ohne
//!   Modellaufruf.
//! * [`JobKind::Custom`] named [`PLAN_NODE_JOB_KIND`] — a plan node admitted by
//!   `harw_plan_bridge::PlanJobBridge::admit_ready_nodes`.  The turn runs under
//!   `EntryKind::JobPlanNode`, narrowed (`harw_runtime::RuntimeNarrowing`) to
//!   the registry profile chosen by the node's kind and to the permissions of
//!   a sandbox derived by *reduction* from the node's mutation contract.
//!   Model text cannot settle a criterion. Without an independent receipt
//!   the worker blocks completion. A single pinned artifact verification
//!   bypasses the model entirely. The job result is a durable outbox and
//!   the plan owner rechecks its observation before committing evidence.
//!
//! * [`JobKind::Custom`] named `kanban_card`
//!   (`harw_runtime::job_ledger::KANBAN_JOB_KIND`) — eine Karte einer
//!   Kanban-Worker-Lane (Plan D2, Modul [`kanban_card`]). Ohne
//!   Kanban-Freigabe des Operators startet kein Agent: der Job wird mit
//!   `kanban:AwaitingApproval` blockiert und die Freigabe an der Karte
//!   angefragt. Mit Freigabe läuft der Rollen-Agent wie ein Plan-Knoten
//!   (`EntryKind::JobPlanNode`, verengt auf Lesen bzw. Lesen+Schreiben nach
//!   der Rolle); Ergebnis und Verlauf landen an der Karte. Ohne
//!   [`JobWorkerContext::knowledge`] bleiben diese Jobs unberührt.
//!
//! * [`JobKind::Custom`] named `memory_maintenance`
//!   (`harw_ops::memory_job::MEMORY_MAINTENANCE_JOB_KIND`) — Gedächtnis-Wartung
//!   (Konsolidieren, Vergessen, Promotion nach Global, Startup-Sweep), Modul
//!   [`memory_job`]. Läuft in der Lane der langen Läufe (`WorkDriverLane`),
//!   in `spawn_blocking`, mit der Frist aus der Job-Payload; Fristablauf
//!   endet als `Failed` mit Grund `timed_out: …`.
//!
//! * [`JobKind::Custom`] named `work_driver`
//!   (`harw_runtime::job_ledger::WORK_DRIVER_JOB_KIND`) — ein Lauf des
//!   Arbeitstreibers (Modul [`work_driver_job`]): ein Claim fährt die Runden
//!   von `harw_plan_bridge::WorkDriver` bis zu Vorschlag, Eskalation oder
//!   Aufgabe; der Rundenzustand liegt im Sidecar von `harw_ops::work_driver`.
//!   Solche Läufe laufen in einer eigenen Lane (`WorkDriverLane`, höchstens
//!   `JobWorkerOptions::max_work_driver_runs` zugleich, Vorgabe
//!   `MAX_CONCURRENT_WORK_DRIVER_RUNS`, begrenzt durch `[jobs] max_running`)
//!   neben den übrigen Arten, statt sie für die ganze Laufdauer zu
//!   blockieren.
//!
//! * [`JobKind::Custom`] named `intent_cycle`
//!   (`harw_plan_bridge::INTENT_CYCLE_JOB_KIND`) — ein nur lesender
//!   PL-90-Intent-Zyklus (Modul [`intent_cycle_job`]): `CycleDriver` mit
//!   Modell-Proposer, Explorer und deterministischem Verifier; läuft in der
//!   Lane der langen Läufe neben den Arbeitstreibern.
//!
//! * [`JobKind::Custom`] named `released_source_work`
//!   (`harw_ops::memory_job::RELEASED_SOURCE_JOB_KIND`) — ein `work_driver`-
//!   oder `intent_cycle`-Job einer Sitzung, die freigegebenes Wissen eines
//!   isolierten Projekts gelesen hat. Er läuft wie die enthaltene Arbeit und in
//!   derselben Lane; diese prüft vor jeder Wirkung, ob die Freigabe noch gilt.
//!   Eine fehlerhafte Umhüllung bleibt `Ready` und wird nie zu einem Prompt.
//!
//! # Runtime assembly (W2d-2 J1, docs/design/runtime-contracts.md §extension)
//! Every executed job is assembled through
//! `crate::runtime_jobs::job_assembly` and gets its root session from
//! `harw_runtime::RuntimeAssembly::new_root_session`, under the session id
//! `durable-job-<work id>`.  Principal, sandbox, context ceiling, trace and
//! approval chain therefore come from the runtime profile table, not from this
//! module.  A worker without a HARW home ([`JobWorkerContext::runtime_root`]
//! `None`) cannot assemble a runtime and blocks every job before any model
//! call.
//!
//! # Approvals
//! A durable job runs unattended.  There is no user who could answer an
//! `AskUser` guardrail, so a paused turn is never awaited: for a plan-node job
//! it terminates the job as failed (see [`PauseDisposition`]).  The job
//! principal (`IngressSurface::JobWorker`) yields no approval actor, so the
//! session's `SpawnContext::approval_actor` is `None` and no identity is even
//! eligible to answer; no responder is mounted.
//!
//! # Usage accounting
//! Jede Modell-Runde eines Jobs wird über den [`PromptTokenLedger`] verbucht und
//! per `JobStore::record_usage` lease-gesichert festgeschrieben. Schlägt das
//! Festschreiben aus einem anderen Grund als einem Lease-Verlust fehl
//! ([`UsageFlushError::NotRecorded`]), wäre der Verbrauch real, aber nur im
//! Speicher des Workers: ein Reclaim nach einem Absturz lüde die ältere
//! `job.usage` und gäbe dasselbe Budget ein zweites Mal frei. Deshalb gilt:
//!
//! 1. der Ledger wird geschlossen, die nächste Runde scheitert fail closed und
//!    die Antwort der laufenden Runde wird nicht weitergereicht;
//! 2. der offene Verbrauch wird als durabler Marker neben dem Job-Store
//!    abgelegt (`usage_marker`, `<job-root>/usage-unresolved/<work-id>.json`);
//! 3. jeder Claim verrechnet einen vorhandenen Marker zuerst mit der
//!    gespeicherten Usage ([`settle_unresolved_usage`]), bevor Wanduhr-Fenster,
//!    Ledger oder Modell-Runde daraus Budget ableiten; ein nicht lesbarer oder
//!    nicht verrechenbarer Marker beendet den Job endgültig als
//!    `Failed{usage accounting unresolved: …}` ohne Modellaufruf;
//! 4. der Ausgang eines Jobs, dessen letzte Usage nicht festgeschrieben werden
//!    konnte, wird zu `Failed` ([`PromptTokenLedger::finish`]).
//!
//! Scheitern Festschreiben UND Marker (volles oder schreibgeschütztes
//! Job-Dateisystem, Review B2 zu #151), hilft der Marker nicht. Deshalb wird
//! jede Modell-Runde vorab durabel reserviert
//! (`<job-root>/usage-inflight/<work-id>.json`, `usage_marker::InFlightUsage`):
//! lässt sich die Reservierung nicht schreiben, startet die Runde nicht (es
//! wurde nichts ausgegeben); nach dem Festschreiben wird sie entfernt (eine
//! Runde, deren gemeldete Usage der Ledger nicht verbuchen durfte, bleibt
//! reserviert). Findet
//! [`settle_unresolved_usage`] die Reservierung eines früheren Versuchs, gilt
//! deren Runde nur als verbucht, wenn die verrechnete Usage in Tokens oder
//! Werkzeugaufrufen echt über dem reservierten Stand liegt; sonst endet der
//! Job als `Failed{usage accounting unresolved: …}` ohne Modellaufruf
//! (konservativ: kein Reclaim mit unbewiesenem Budget).
//!
//! Ist der Provider einer Runde einmal aufgerufen, beweist ein Fehler, ein
//! Timeout oder ein Abbruch nicht mehr, dass nichts ausgegeben wurde (Review
//! P1 4394111159, 4394114784: ein Stream kann Teile geliefert haben, bevor er
//! abriss). Freigegeben wird die Runde deshalb nur nach dem Verbuchen ihrer
//! Usage, die durable Reservierung erst nach deren Festschreiben; endet sie
//! anders, bleibt sie reserviert und trägt `unproven_spend`, und ein Reclaim
//! gilt sie nie als verbucht. Nur Fehler, die nachweislich vor dem Aufruf
//! liegen (Abweisung durch den Ledger, gescheiterte Reservierung), geben sie
//! frei.
//!
//! Jede Reservierung wird unter der Job-Lease angelegt, angehoben und entfernt
//! (Review P1 4394111166, P2 4394114795): der Ledger hält dabei die Job-Sperre
//! (`JobStore::hold_live_lease`), die auch Claim, Reclaim und Ablauf nehmen.
//! Ein Worker mit abgelaufener oder zurückgeforderter Lease reserviert nicht
//! und ruft den Provider nicht auf; ein Aufräumen oder Anheben einer älteren
//! Epoche läuft entweder ganz vor dem Reclaim oder wird abgewiesen und kann
//! die Reservierung der neuen Epoche weder überschreiben noch entfernen. Die
//! Verrechnung beim Claim läuft unmittelbar nach `JobStore::claim` unter
//! derselben Disziplin ([`settle_unresolved_usage`]).
//!
//! Werkzeugaufrufe werden beim Dispatch gebucht (Review P1-b zu #151): der
//! `harw_core::ToolCallMeter` jedes Job-Turns ([`LedgerToolMeter`]) bucht den
//! Aufruf gegen `max_tool_calls` und schreibt ihn unter der aktuellen Lease
//! fest, BEVOR das Werkzeug läuft; scheitert das (Budget, Lease, Speicher),
//! läuft das Werkzeug nicht. Danach hält der zurückgegebene
//! `harw_core::ToolCallPermit` die Job-Sperre, bis die Ausführung des Aufrufs
//! zurückgekehrt ist (Lease-Zaun, Review P1 4394111171, [`LeaseHold`]): ein
//! Reclaim läuft nie zwischen Buchung und Seiteneffekt, sondern danach, und
//! der nächste Flush des alten Workers scheitert geschlossen. Gleichzeitige
//! Aufrufe teilen sich den Halt; was der Ledger währenddessen festschreibt,
//! bucht er unter dem Halt als Marker. Folge für den Heartbeat: das Renew des
//! Runners scheitert, solange der Halt lebt, und wird in kurzen Abständen
//! wiederholt (`harw_core::DurableJobRunner` behandelt eine belegte Sperre
//! als vorübergehend). Hält ein Werkzeugaufruf länger als die verbleibende
//! Lease, endet der Job mit verlorener Lease, statt einen veralteten Worker
//! weiterlaufen zu lassen.
//!
//! # Concurrency
//! Every entry point is `async` and `Send`.  All shared state travels as
//! `Arc<…>`; the worker itself holds no global state — the plan store, the
//! inherited sandbox, and the plan actor are injected through
//! [`PlanNodeServices`], home and transcript root through
//! [`JobWorkerContext`].

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{Permission, PermissionRequest, PermissionSet, SandboxSpec};
use harw_core::{
    AgentSession, DurableJobRunner, ExecutionControl, JobExecutionRegistry, ModelMessage,
    ModelProvider, StateStore, TranscriptStateStore, TurnInput, TurnOutcome, run_turn,
};
use harw_home::{PartId, ProjectRegistry, RegistryState, project_parts_dir};
use harw_job_runtime::{
    Budget, JobClaim, JobKind, JobLanes, JobOutcome, JobState, LaneStatus,
};
#[cfg(test)]
use harw_job_runtime::{JobScope, RetryPolicy};
use harw_memory::{PartState, ProjectPartStore};
use harw_ops::memory_job::{RELEASED_SOURCE_JOB_KIND, effective_job, is_released_source_kind};
use harw_plan::admission::{
    FileChange, MutationContract, PatchFile, PathRule, RepoRevision, ScopeViolation, UnifiedDiff,
    validate_patch,
};
use harw_plan::{Criterion, PlanNodeKind, PlanStore, TaskId, VerificationStep};
use harw_plan_bridge::PlanJobBridge;
#[cfg(test)]
use harw_plan_bridge::{JobAdmissionTemplate, PlanBridgeError, offset_from_timestamp};
use harw_protocol::{SessionEvent, TurnEvent};
use harw_registry_defaults::profile::{IdentityOverrides, RegistryProfile};
use harw_runtime::contributors::AssemblyContributor;
use harw_runtime::{RuntimeAssembly, RuntimeNarrowing};
use harw_session_store::{ClaimRequest, JobListQuery, JobStore, TranscriptStore};
use harw_types::{SessionId, ThreadRef, WorkId};

use crate::runtime_jobs::{
    JobAssemblyInputs, JobEntry, LedgerMemory, PART_UNAVAILABLE, PartMemory, ProfilePlace,
    is_part_ledger, job_assembly_with, job_principal, ledger_memory, part_can_assemble, part_owner,
    resolve_part, withhold_part,
};
use jiff::{SignedDuration, Timestamp};
use tokio::sync::watch;

mod dependency_context;
mod plan_receipt;
mod profile;
#[cfg(feature = "frontend-projection-worker")]
pub(crate) mod projection;
#[cfg(any(feature = "frontend-projection-worker", feature = "reviewed-python-worker"))]
pub mod reviewed;
#[cfg(feature = "reviewed-python-worker")]
pub(crate) mod python;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) use profile::personal_admission;

#[path = "job_worker_kanban.rs"]
mod kanban_card;

#[path = "job_worker_work_driver.rs"]
mod work_driver_job;
#[cfg(feature = "native-work-advice")]
pub(crate) use work_driver_job::limits_from_spec;
#[cfg(target_os = "linux")]
pub(crate) use work_driver_job::checkout;
#[cfg(target_os = "linux")]
pub(crate) mod checkout_owner;
#[cfg(target_os = "linux")]
pub(crate) mod job_policy_owner;

#[path = "job_worker_intent_cycle.rs"]
mod intent_cycle_job;

#[path = "job_worker_intent_cycle_learning.rs"]
mod intent_cycle_learning;

#[path = "job_worker_verify_diagnostics.rs"]
mod verify_diagnostics;

#[path = "job_worker_memory.rs"]
mod memory_job;

#[path = "job_worker_retention.rs"]
mod retention_job;

#[path = "job_worker_learning.rs"]
mod learning_job;

#[path = "job_usage_marker.rs"]
mod usage_marker;

#[cfg(test)]
#[path = "job_worker_usage_tests.rs"]
mod usage_tests;

#[cfg(test)]
#[path = "job_worker_tool_call_tests.rs"]
mod tool_call_tests;

#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
#[path = "job_worker/child_info_sender.rs"]
mod child_info_sender;
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
pub(crate) use child_info_sender::sender_journal;
#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
#[path = "job_worker/native_worker.rs"]
pub(crate) mod native_worker;

const WORKER_ID: &str = "harw-serve-job-worker";
pub(crate) const PERSONAL_CYCLE_WORKER_ID: &str = "personal-uia-cycle";
pub(crate) const LEASE_TTL_SECONDS: i64 = 120;
const MAX_REASON_BYTES: usize = 160;

/// The [`JobKind::Custom`] discriminator carried by every job that was created
/// from a plan node.
///
/// # Description
/// This is the single source of truth for the string that
/// `harw_plan_bridge::PlanJobBridge::admit_ready_nodes` writes into
/// [`JobKind::Custom`] and that this worker matches on.  Both sides must agree
/// literally; the constant exists so the literal is written exactly once here.
///
/// # Concurrency
/// A `&'static str`; freely shareable.
pub const PLAN_NODE_JOB_KIND: &str = "plan-node";

/// Reason recorded when a plan-node job arrives without a configured plan store.
const MISSING_PLAN_SERVICES: &str =
    "plan-node job cannot run: this worker was started without a plan store";

/// Reason recorded when a job is claimed by a worker without a HARW home
/// (docs/design/runtime-contracts.md §extension): without a home there is no runtime assembly.
const MISSING_RUNTIME_ROOT: &str = "job runtime requires a HARW home";

/// Reason recorded when [`RuntimeAssembly::builder`]`.build()` fails while
/// assembling a job's runtime (R3). The real `RuntimeError` can name
/// configuration paths, project roots or trust details; only this fixed
/// literal ever becomes the job's `Failed{reason}`, which returns to the MCP
/// client verbatim via the `harw_job_status` tool. The full detail is logged
/// with `tracing::error!` at the failure site instead.
const RUNTIME_ASSEMBLY_FAILED_REASON: &str = "could not assemble the job runtime";

/// Reason recorded when [`RuntimeAssembly::new_root_session`] fails after a
/// successful assembly (R3). Same externalisation rule as
/// [`RUNTIME_ASSEMBLY_FAILED_REASON`].
const RUNTIME_SESSION_FAILED_REASON: &str = "could not create the job root session";

/// Home and working directory every job runtime is assembled from.
///
/// # Description
/// `home` is the resolved HARW home (`--home` / `HARW_HOME`); `cwd` is the
/// working directory a prompt job's runtime discovers its project from.  A
/// plan-node job does not use `cwd`: its runtime is assembled below the
/// canonical workspace root of the derived node sandbox.
///
/// # Concurrency
/// Plain owned data; `Send + Sync`.
#[derive(Clone, Debug)]
pub struct JobRuntimeRoot {
    /// Resolved HARW home.
    pub home: PathBuf,
    /// Working directory of prompt-job runtimes.
    pub cwd: PathBuf,
}

/// Everything a worker poll needs besides store, registry, model and plan.
///
/// # Description
/// Built once by `harw serve` and shared as `Arc<JobWorkerContext>` with every
/// poll (docs/design/runtime-contracts.md §extension).
///
/// # Concurrency
/// Immutable after construction; `Send + Sync`.
#[derive(Debug)]
pub struct JobWorkerContext {
    /// Root of the durable job transcripts.
    pub transcript_root: PathBuf,
    /// Ids of the currently configured MCP principals; a prompt job whose
    /// operator submitter is not in this set fails with a `scope:` reason
    /// before any model call.
    pub configured_submitters: Arc<BTreeSet<String>>,
    /// Home and cwd of the job runtimes; `None` blocks every executed job with
    /// `"job runtime requires a HARW home"` before any model call.
    pub runtime_root: Option<JobRuntimeRoot>,
    /// Wissensspeicher des Profils (`harw_home::knowledge_dir`), in dem die
    /// Kanban-Karten liegen. `None`: `kanban_card`-Jobs bleiben unberührt
    /// (siehe [`kanban_card`]).
    pub knowledge: Option<Arc<harw_knowledge::KnowledgeStore>>,
    /// Sandboxed runner for the work driver's `Command` verify steps
    /// (`verify_sandbox::build`). `None`: `Command` steps cannot be executed
    /// and escalate as unverifiable (fail closed).
    pub(crate) verify_runner: Option<crate::verify_sandbox::SandboxVerifier>,
}

/// The services a `plan-node` job needs on top of the plain job pipeline.
///
/// # Description
/// A plan-node job is only executable if three things are available that a
/// plain worker job does not need: the authoritative plan store (to read the
/// node's kind and to report the outcome back), the sandbox the job inherited
/// from its composition root (the *ceiling* that the node's mutation contract
/// may only narrow), and the actor name under which the plan mutations are
/// recorded.
///
/// They are passed explicitly instead of being reachable through global state:
/// a worker that could reach a plan store it was not given would be a second,
/// unaudited path into the plan.
///
/// # Concurrency
/// `Send + Sync`.  [`PlanStore`] requires `Send + Sync` itself, and
/// [`SandboxSpec`] is immutable data.  Share it as `Arc<PlanNodeServices>`; the
/// worker only ever clones the pointer.
pub struct PlanNodeServices {
    /// The authoritative plan store of the session that admitted the jobs.
    plan: Arc<dyn PlanStore>,
    /// Concrete original allocation, only the actual persistent composition
    /// root provides it. Generic injected or narrowed services do not.
    physical_plan:Option<Arc<harw_plan::FilePlanStore>>,
    /// The inherited sandbox; a node contract may only reduce this.
    sandbox: SandboxSpec,
    /// Actor recorded on every plan mutation this worker performs.
    actor: String,
}

impl PlanNodeServices {
    /// Bundles the plan-side services a plan-node job needs.
    ///
    /// # Arguments
    /// - `plan` (`Arc<dyn PlanStore>`): the authoritative plan store; only the
    ///   pointer is shared, never the store's contents.
    /// - `sandbox` (`SandboxSpec`): the authority ceiling every plan node runs
    ///   under.  Ownership is transferred; it is never widened afterwards.
    /// - `actor` (`String`): the actor recorded on plan mutations.  This is a
    ///   label, not a trust identity — the trust identity lives in the job's
    ///   [`harw_job_runtime::JobScope`].
    ///
    /// # Returns
    /// The bundled services, ready to be wrapped in an `Arc`.
    ///
    /// # Concurrency
    /// Pure construction; safe from any thread.
    #[must_use]
    pub fn new(plan: Arc<dyn PlanStore>, sandbox: SandboxSpec, actor: String) -> Self {
        Self {
            plan,
            physical_plan:None,
            sandbox,
            actor,
        }
    }

    /// Only the concrete persistent composition root retains this owner.
    /// Both views point at exactly one original store allocation.
    pub(crate) fn from_persistent_plan(plan:Arc<harw_plan::FilePlanStore>,sandbox:SandboxSpec,actor:String)->Self{
        let erased:Arc<dyn PlanStore>=plan.clone();
        Self{plan:erased,physical_plan:Some(plan),sandbox,actor}
    }

    pub(crate) fn physical_plan(&self)->Option<&harw_plan::FilePlanStore>{
        self.physical_plan.as_deref()
    }

    /// Borrows the authoritative plan store.
    ///
    /// # Returns
    /// The plan store as a trait object reference.
    #[must_use]
    pub fn plan(&self) -> &dyn PlanStore {
        self.plan.as_ref()
    }

    /// Borrows the inherited sandbox that node contracts may only narrow.
    ///
    /// # Returns
    /// The frozen [`SandboxSpec`] of the job pipeline.
    #[must_use]
    pub fn sandbox(&self) -> &SandboxSpec {
        &self.sandbox
    }

    /// Borrows the actor name recorded on plan mutations.
    ///
    /// # Returns
    /// The actor label as a string slice.
    #[must_use]
    pub fn actor(&self) -> &str {
        &self.actor
    }
}

/// Default upper bound of `work_driver` runs one worker drives at the same
/// time ([`JobWorkerOptions::max_work_driver_runs`]).
///
/// # Description
/// A work-driver run holds its claim for the whole multi-round run and fans
/// out worker turns itself, so two concurrent runs already saturate a typical
/// provider. The bound is enforced by [`WorkDriverLane`]: while the lane is
/// full, further `work_driver` jobs are not claimed and stay `Ready`.
const MAX_CONCURRENT_WORK_DRIVER_RUNS: usize = 2;

/// Tunables of the job worker loop.
///
/// # Description
/// `max_work_driver_runs` is the size of the `work_driver` lane
/// ([`WorkDriverLane`]); at least 1. [`JobWorkerOptions::default`] keeps
/// [`MAX_CONCURRENT_WORK_DRIVER_RUNS`]; [`JobWorkerOptions::from_config`]
/// bounds it by the configured `[jobs] max_running`, so the lane never
/// admits more concurrent runs than the service runs jobs at all.
///
/// # Concurrency
/// Plain `Copy` data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobWorkerOptions {
    /// Upper bound of concurrent `work_driver` runs (`>= 1`).
    pub max_work_driver_runs: usize,
    /// Upper bound of concurrent `memory_maintenance` runs (`>= 1`).
    pub max_memory_runs: usize,
}

impl Default for JobWorkerOptions {
    fn default() -> Self {
        Self {
            max_work_driver_runs: MAX_CONCURRENT_WORK_DRIVER_RUNS,
            max_memory_runs: harw_job_runtime::lanes::DEFAULT_MEMORY_LANE_LIMIT,
        }
    }
}

impl JobWorkerOptions {
    /// Options from the resolved configuration: the default lane size,
    /// bounded by `[jobs] max_running` (`JobsToml::effective_max_running`).
    ///
    /// # Arguments
    /// - `config` (`&harw_config::ResolvedConfig`): the service configuration.
    ///
    /// # Returns
    /// The options; the lane size is always at least 1.
    #[must_use]
    pub fn from_config(config: &harw_config::ResolvedConfig) -> Self {
        let max_running = usize::try_from(config.harness.jobs.effective_max_running())
            .unwrap_or(MAX_CONCURRENT_WORK_DRIVER_RUNS);
        Self {
            max_work_driver_runs: MAX_CONCURRENT_WORK_DRIVER_RUNS.min(max_running).max(1),
            max_memory_runs: harw_job_runtime::lanes::DEFAULT_MEMORY_LANE_LIMIT,
        }
    }

    // The lane size actually used (never 0: a zero-permit lane would never
    // start a run and leave every driver job `Ready` forever).
    fn lane_limit(self) -> usize {
        self.max_work_driver_runs.max(1)
    }

    // Size of the memory lane (never 0, same reasoning).
    fn memory_limit(self) -> usize {
        self.max_memory_runs.max(1)
    }
}

/// The profile whose isolated projects a worker serves besides its own ledger.
///
/// # Description
/// Every isolated project keeps its jobs in its own part below the profile.
/// The worker opens one context per active part that already has a ledger; the
/// ledger, never a job input, decides which part a job belongs to.
///
/// # Concurrency
/// Immutable after construction.
pub(crate) struct PartSource {
    /// Resolved HARW home.
    pub(crate) home: PathBuf,
    /// Same submitters as [`JobWorkerContext::configured_submitters`].
    pub(crate) configured_submitters: Arc<BTreeSet<String>>,
}

/// How [`run_job_worker_with_options`] serves its ledgers.
#[derive(Default)]
pub struct JobWorkerService {
    #[cfg(target_os = "linux")]
    pub(crate) checkout: Option<Arc<checkout::Registration>>,
    #[cfg(target_os = "linux")]
    pub(crate) checkout_review: Option<Arc<checkout_owner::Review>>,
    #[cfg(target_os = "linux")]
    pub(crate) job_policy_review: Option<Arc<job_policy_owner::Review>>,
    /// Only the trusted boot host can attach live reviewed execution owners.
    #[cfg(any(feature = "frontend-projection-worker", feature = "reviewed-python-worker"))]
    pub(crate) reviewed: Option<reviewed::ReviewedOwners>,
    /// Lane sizes, for the profile and all its parts together.
    pub(crate) options: JobWorkerOptions,
    /// Isolated projects to serve; `None` serves only the given ledger.
    pub(crate) parts: Option<PartSource>,
}

/// Everything one claimed job needs to run; built per claim inside the
/// [`DurableJobRunner`] operation and handed to the [`ClaimExecutor`].
struct ClaimTask {
    #[cfg(target_os = "linux")]
    checkout: Option<checkout::Mount>,
    #[cfg(target_os = "linux")]
    checkout_review: Option<Arc<checkout_owner::Review>>,
    claim: JobClaim,
    profile_review:Option<profile::ProfileReviewWitness>,
    #[cfg(target_os = "linux")]
    job_policy_review:Option<job_policy_owner::ReviewClaim>,
    input: serde_json::Value,
    provider: Arc<dyn ModelProvider>,
    job_store: Arc<JobStore>,
    plan_services: Option<Arc<PlanNodeServices>>,
    control: Arc<WorkerExecutionControl>,
    context: Arc<JobWorkerContext>,
    kanban: Option<kanban_card::KanbanGate>,
    driver_model_route: WorkDriverModelRoute,
}

/// Model authority comes from the launcher, never from a job payload or
/// from the provider's metadata alone.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkDriverModelRoute {
    Configured,
    PersonalCatalog,
}

/// The outcome future of one claimed job.
type ClaimFuture = Pin<Box<dyn Future<Output = JobOutcome> + Send>>;

/// Turns a claimed job into its outcome future. Production always uses
/// [`execute_claim`]; tests substitute a controllable executor to exercise
/// the lanes without real model turns.
type ClaimExecutor = Arc<dyn Fn(ClaimTask) -> ClaimFuture + Send + Sync>;

/// The services every poll shares; cloning only clones pointers.
#[derive(Clone)]
struct WorkerServices {
    #[cfg(target_os = "linux")]
    job_policy_review: Option<Arc<job_policy_owner::Review>>,
    #[cfg(target_os = "linux")]
    checkout: Option<checkout::Mount>,
    #[cfg(target_os = "linux")]
    checkout_review: Option<Arc<checkout_owner::Review>>,
    #[cfg(feature = "reviewed-python-worker")]
    python: Option<python::Slot>,
    #[cfg(feature = "frontend-projection-worker")]
    projection: Option<projection::Slot>,
    store: Arc<JobStore>,
    executions: Arc<JobExecutionRegistry>,
    provider: Arc<dyn ModelProvider>,
    plan_services: Option<Arc<PlanNodeServices>>,
    context: Arc<JobWorkerContext>,
    executor: ClaimExecutor,
    driver_model_route: WorkDriverModelRoute,
}

impl WorkerServices {
    fn new(
        store: Arc<JobStore>,
        executions: Arc<JobExecutionRegistry>,
        provider: Arc<dyn ModelProvider>,
        plan_services: Option<Arc<PlanNodeServices>>,
        context: Arc<JobWorkerContext>,
    ) -> Self {
        Self {
            #[cfg(feature = "reviewed-python-worker")]
            python: None,
            #[cfg(feature = "frontend-projection-worker")]
            projection: None,
            store,
            executions,
            provider,
            plan_services,
            context,
            executor: Arc::new(|task: ClaimTask| -> ClaimFuture { Box::pin(execute_claim(task)) }),
            #[cfg(target_os = "linux")]
            checkout: None,
            #[cfg(target_os = "linux")]
            checkout_review: None,
            #[cfg(target_os = "linux")]
            job_policy_review: None,
            driver_model_route: WorkDriverModelRoute::Configured,
        }
    }

    fn execution(
        self,
        claim: JobClaim,
        input: serde_json::Value,
        kanban: Option<kanban_card::KanbanGate>,
    ) -> (Arc<dyn ExecutionControl>, ClaimFuture) {
        self.execution_with_profile_review(claim,input,kanban,None)
    }

    fn execution_with_profile_review(
        self,claim:JobClaim,input:serde_json::Value,kanban:Option<kanban_card::KanbanGate>,
        profile_review:Option<profile::ProfileReviewWitness>,
    )->(Arc<dyn ExecutionControl>,ClaimFuture){
        let profile_review=profile_review.filter(|proof|
            self.driver_model_route==WorkDriverModelRoute::Configured
            && matches!(&claim.job.kind,JobKind::Custom(name) if name=="work_driver")
            && proof.matches_renewed(&self.store,&claim));
        #[cfg(target_os = "linux")]
        let job_policy_review=profile_review.as_ref().and_then(|proof|
            self.job_policy_review.as_ref()?.for_claim(&self.store,&claim,proof));
        let control = WorkerExecutionControl::new();
        #[cfg(target_os = "linux")]
        let checkout_review = self.checkout_review.filter(|review| review.targets(&claim.job.id));
        // A request and its later publication can never share the same claim.
        #[cfg(target_os = "linux")]
        let checkout = self.checkout.filter(|(owner, _)|
            checkout_review.is_none() && owner.work == claim.job.id);
        let task = ClaimTask {
            claim,
            profile_review,
            #[cfg(target_os = "linux")]
            job_policy_review,
            input,
            provider: self.provider,
            job_store: self.store,
            plan_services: self.plan_services,
            control: Arc::clone(&control),
            context: self.context,
            kanban,
            #[cfg(target_os = "linux")]
            checkout,
            #[cfg(target_os = "linux")]
            checkout_review,
            driver_model_route: self.driver_model_route,
        };
        (control, (self.executor)(task))
    }

    #[cfg(test)]
    async fn run_ready_driver(
        &self,
        record: harw_job_runtime::StoredJob,
        detached: Option<crate::chat_work_driver::DetachedLaunch>,
    ) -> bool {
        self.run_ready_lane(record, detached, JobWorkerOptions::default())
            .await
            .unwrap_or(false)
    }

    // Claims `work_id` and drives it to its durable commit under
    // `DurableJobRunner` (claim, registration under the fenced lease, lease
    // heartbeat, commit). True once an outcome was committed.
    async fn run_one(
        &self,
        work_id: WorkId,
        input: serde_json::Value,
        kanban: Option<kanban_card::KanbanGate>,
    ) -> bool {
        let runner = DurableJobRunner::new(Arc::clone(&self.store), Arc::clone(&self.executions));
        let artifact = input.get("artifact_contract").is_some();
        let services = self.clone();
        let result = runner
            .run(
                &work_id,
                &ClaimRequest {
                    worker_id: WORKER_ID.to_owned(),
                    lease_ttl: SignedDuration::from_secs(LEASE_TTL_SECONDS),
                    now: Timestamp::now(),
                },
                move |claim| services.execution(claim, input, kanban),
            )
            .await;
        match result {
            Ok(_) => {
                if artifact && let Some(plan) = &self.plan_services {
                    plan_receipt::reconcile(plan, &self.store, Some(work_id.clone()), &self.context).await;
                }
                true
            },
            Err(error) => {
                let error = withhold_part(&self.store, error);
                tracing::warn!(work_id = %work_id.as_str(), error = %error, "durable job execution failed");
                false
            }
        }
    }
}

/// The separate lane `work_driver` runs execute in.
///
/// # Description
/// A work-driver run holds one claim for its whole multi-round run. Driven
/// inline it would block every other job kind (kanban cards, plan nodes,
/// prompts) for that long, so each run is spawned onto its own `tokio` task
/// while the poll keeps claiming other kinds. Inside that task the run is
/// driven by its own [`DurableJobRunner`], which keeps the lease alive with
/// its heartbeat, registers the fenced cancellation control in the shared
/// [`JobExecutionRegistry`] (operator cancellation reaches the run exactly as
/// before) and commits the outcome under the same fence.
///
/// At most [`JobWorkerOptions::max_work_driver_runs`] runs (default
/// [`MAX_CONCURRENT_WORK_DRIVER_RUNS`]) are in flight: a run only
/// starts with a semaphore permit, and a job for which no permit is free is
/// not claimed at all — it stays `Ready` for a later poll instead of being
/// claimed and parked under a lease.
///
/// Dropping the lane (or [`WorkDriverLane::shutdown`]) aborts every in-flight
/// run: the dropped runner future releases its execution binding, cancels
/// the job token and stops renewing, so the lease lapses and the store's
/// expiry reconciliation takes over — the same path as a worker process that
/// stops mid-run. No outcome is invented for an interrupted run.
///
/// # Concurrency
/// Owned by one worker loop; not shared. The lanes of the parts of isolated
/// projects share the permit pools and the room of the profile's lane, never
/// its in-flight runs: two ledgers can hold the same work ID.
struct WorkDriverLane {
    // Resizable per-kind permit pools (`work_driver`, `memory`); operators
    // resize them at runtime through `lane-limits.json` in the store root.
    lanes: JobLanes,
    runs: tokio::task::JoinSet<bool>,
    // Work IDs of spawned runs until their task ends, so a run that has not
    // claimed yet is never spawned a second time.
    in_flight: Arc<Mutex<BTreeSet<String>>>,
    defaults: JobWorkerOptions,
    /// A legacy owner or malformed control file blocks lane consumers
    /// without suspending unrelated daemon work.
    admission_available: bool,
    ready_cursor: Option<WorkId>,
    /// Whether jobs of this ledger can assemble a runtime. If not, only kinds
    /// without one are claimed, every other job stays `Ready`.
    assembles: bool,
    /// Free room per lane name over all served ledgers; `None` while only one
    /// ledger is served, whose own admission then bounds the lane.
    room: Option<LaneRoom>,
}

/// Runs that may still start per lane until the next refresh, over the profile
/// and all open parts.
type LaneRoom = Arc<Mutex<BTreeMap<String, usize>>>;

// Removes a run's work ID from the lane's in-flight set when its task ends,
// including by abort or panic.
struct InFlightEntry {
    in_flight: Arc<Mutex<BTreeSet<String>>>,
    work_id: String,
}

impl Drop for InFlightEntry {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.remove(&self.work_id);
        }
    }
}

impl WorkDriverLane {
    #[cfg(test)]
    fn new(limit: usize) -> Self {
        Self::with_lanes(JobLanes::new(
            limit,
            harw_job_runtime::lanes::DEFAULT_MEMORY_LANE_LIMIT,
        ))
    }

    fn with_lanes(lanes: JobLanes) -> Self {
        Self {
            defaults: JobWorkerOptions {
                max_work_driver_runs: lanes.work_driver().limit(),
                max_memory_runs: lanes.memory().limit(),
            },
            lanes,
            runs: tokio::task::JoinSet::new(),
            in_flight: Arc::new(Mutex::new(BTreeSet::new())),
            admission_available: true,
            ready_cursor: None,
            assembles: true,
            room: None,
        }
    }

    // Spawns `run` for `work_id` if a permit is free and the job is not in
    // flight already. Without a permit nothing is spawned and nothing is
    // claimed.
    fn try_spawn<F>(&mut self, work_id: &WorkId, lane_name: &str, run: F) -> bool
    where
        F: Future<Output = bool> + Send + 'static,
    {
        let key = work_id.as_str().to_owned();
        let Ok(mut in_flight) = self.in_flight.lock() else {
            return false;
        };
        if in_flight.contains(&key) {
            return false;
        }
        // Each ledger admits against its own charges only. The room also counts
        // the runs other processes hold in the other ledgers.
        let room = self.room.clone();
        let mut room = match room.as_ref().map(|room| room.lock()) {
            Some(Ok(room)) => Some(room),
            Some(Err(_)) => return false,
            None => None,
        };
        let left = room
            .as_mut()
            .map(|room| room.entry(lane_name.to_owned()).or_default());
        if left.as_ref().is_some_and(|left| **left == 0) {
            tracing::debug!(work_id = %key, lane = lane_name, "profile lane full; job stays ready");
            return false;
        }
        let Some(permit) = self
            .lanes
            .lane(lane_name)
            .and_then(harw_job_runtime::ResizablePermits::try_acquire)
        else {
            tracing::debug!(work_id = %key, lane = lane_name, "job lane full; job stays ready");
            return false;
        };
        if let Some(left) = left {
            *left -= 1;
        }
        in_flight.insert(key.clone());
        drop(in_flight);
        let entry = InFlightEntry {
            in_flight: Arc::clone(&self.in_flight),
            work_id: key,
        };
        self.runs.spawn(async move {
            let _permit = permit;
            let _entry = entry;
            run.await
        });
        true
    }

    // Collects finished runs without waiting; returns how many committed.
    fn reap(&mut self) -> usize {
        let mut committed = 0;
        while let Some(joined) = self.runs.try_join_next() {
            committed += Self::committed(joined);
        }
        committed
    }

    // Waits for every in-flight run; returns how many committed.
    #[cfg(test)]
    async fn drain(&mut self) -> usize {
        let mut committed = 0;
        while let Some(joined) = self.runs.join_next().await {
            committed += Self::committed(joined);
        }
        committed
    }

    // Aborts every in-flight run and waits until the tasks are gone.
    async fn shutdown(&mut self) {
        if !self.runs.is_empty() {
            tracing::info!(
                runs = self.runs.len(),
                "worker shutdown: interrupting in-flight work-driver runs"
            );
        }
        self.runs.shutdown().await;
    }

    fn committed(joined: Result<bool, tokio::task::JoinError>) -> usize {
        match joined {
            Ok(committed) => usize::from(committed),
            Err(error) => {
                if !error.is_cancelled() {
                    tracing::warn!(error = %error, "work-driver run task failed");
                }
                0
            }
        }
    }
}

/// Runs one deterministic poll of Ready durable jobs.
///
/// # Description
/// The list is ordered by work ID by [`JobStore`].  Each candidate is still
/// claimed atomically, so another process claiming it between list and claim
/// cannot execute it here.  Unsupported job kinds are skipped; a `plan-node`
/// job is *never* skipped, even when `plan_services` is `None` — it then
/// terminates as [`JobOutcome::Blocked`] with a visible reason, because a
/// silently skipped plan job leaves its node `InProgress` forever.
///
/// `work_driver` jobs run in their own lane (see `WorkDriverLane`) and do
/// not hold up the other kinds; this one-shot poll waits for the driver runs
/// it started before returning, so it leaves no run behind.
///
/// # Arguments
/// - `store` (`Arc<JobStore>`): the durable job store; pointer is cloned.
/// - `executions` (`Arc<JobExecutionRegistry>`): registry the fenced
///   cancellation control is registered in.
/// - `provider` (`Arc<dyn ModelProvider>`): the model behind every turn.
/// - `plan_services` (`Option<Arc<PlanNodeServices>>`): plan store, inherited
///   sandbox and plan actor; `None` disables plan-node execution.
/// - `context` (`Arc<JobWorkerContext>`): transcript root, configured
///   submitters and runtime root; only the pointer is cloned per job.
///
/// # Returns
/// The number of jobs that reached a terminal state in this poll.
///
/// # Concurrency
/// Non-driver jobs are executed sequentially inside one poll; up to
/// `MAX_CONCURRENT_WORK_DRIVER_RUNS` (2, the default lane size) driver runs
/// proceed alongside them.
/// Every execution is fenced by [`DurableJobRunner`].
///
/// Test entry point: production polls through `drive_worker_loop`.
#[cfg(test)]
pub async fn run_job_worker_once(
    store: Arc<JobStore>,
    executions: Arc<JobExecutionRegistry>,
    provider: Arc<dyn ModelProvider>,
    plan_services: Option<Arc<PlanNodeServices>>,
    context: Arc<JobWorkerContext>,
) -> usize {
    let services = WorkerServices::new(store, executions, provider, plan_services, context);
    let mut lane = WorkDriverLane::new(MAX_CONCURRENT_WORK_DRIVER_RUNS);
    let completed = poll_ready_jobs(&services, &mut lane).await;
    completed + lane.drain().await
}

// One poll: finished driver runs are collected, `work_driver` jobs are handed
// to the lane (or left Ready when it is full), every other job is driven to
// its commit in list order. Returns the jobs that reached a terminal state.
async fn poll_ready_jobs(services: &WorkerServices, lane: &mut WorkDriverLane) -> usize {
    let mut completed = lane.reap();
    if lane.assembles && let Some(plan) = &services.plan_services {
        plan_receipt::reconcile(plan, &services.store, None, &services.context).await;
    }
    if lane.assembles
        && let Some(plan) = services.plan_services.as_ref()
        && let Err(error) = PlanJobBridge::recover_pending_admissions(
            plan.plan(),
            &services.store,
            Timestamp::now(),
        )
    {
        let error = withhold_part(&services.store, error);
        tracing::warn!(error = %error, "could not publish staged plan-node admissions");
    }
    let page = match services.store.list(&JobListQuery {
        states: Some(vec![JobState::Ready]),
        cursor: lane.ready_cursor.take(),
        ..JobListQuery::default()
    }) {
        Ok(page) => page,
        Err(error) => {
            let error = withhold_part(&services.store, error);
            tracing::warn!(error = %error, "durable job poll failed");
            return completed;
        }
    };
    // Keep each poll bounded and wrap to the start after the last page. A
    // page of jobs this worker cannot claim must never hide later jobs.
    lane.ready_cursor = page.next_cursor;

    for record in page.jobs {
        use harw_job_runtime::job::ReviewRoute;
        if record.not_before > Timestamp::now() {
            continue;
        }
        // Reserved jobs never pass through the ambient durable runner. The
        // typed owner performs its own one-shot, reviewed claim under lock.
        match record.job.kind.review_route() {
            ReviewRoute::FrontendProjection => {
                #[cfg(feature = "frontend-projection-worker")]
                if lane.assembles && lane.admission_available
                    && let Some(slot) = &services.projection
                    && slot.dispatch(services, record).await
                {
                    completed += 1;
                }
                continue;
            }
            ReviewRoute::PythonReviewed => {
                #[cfg(feature = "reviewed-python-worker")]
                if lane.assembles && lane.admission_available
                    && let Some(slot) = &services.python
                {
                    slot.dispatch(services, record).await;
                }
                // A sealed stage is not a completed user task.
                continue;
            }
            // Claimed only at the admitted child’s fs.read boundary.
            ReviewRoute::AssignedRead => continue,
            ReviewRoute::MissingOwner => continue,
            ReviewRoute::Ordinary => {}
        }
        if !is_supported_kind(&record.job.kind) {
            continue;
        }
        // Work with released sources is served as the work it contains.
        let kind = match effective_job(&record) {
            Ok((work, _)) if !harw_plan_bridge::cycle_job::needs_personal_launcher(&work) => {
                work.job.kind.clone()
            }
            _ => continue,
        };
        if kind.review_route() != ReviewRoute::Ordinary
            || (!lane.assembles && needs_assembly(&record.job.kind))
        {
            continue;
        }
        if !profile::may_serve(
            &services.store,
            services.context.runtime_root.as_ref(),
            &record,
        ) {
            continue;
        }
        // A shared profile can have several project workers. Never consume
        // another project's one available attempt merely to reject it later.
        if is_plan_node_kind(&kind) && record.input.get("artifact_contract").is_some() {
            let Some(plan) = services.plan_services.as_ref() else { continue };
            let Ok(payload) = PlanNodePayload::parse(&record.input) else { continue };
            if local_artifact_base(plan.sandbox().workspace().canonical_root(), &record.scope,
                &payload.plan_id, payload.task_id.as_str(), payload.plan_revision)
                .as_ref().ok() != Some(&payload.contract.base_revision)
            {
                continue;
            }
        }
        // Arbeitstreiber: eigene Lane, damit ein langer Lauf die übrigen
        // Arten nicht blockiert; ohne freien Platz bleibt der Job `Ready`.
        // Gedächtnis-Wartung (`memory_maintenance`): ebenfalls in der Lane,
        // weil sie bis zu ihrer Frist (30–120 s) blockierende Dateiarbeit
        // leistet und die übrigen Arten nicht aufhalten darf.
        if work_driver_job::is_work_driver_kind(&kind)
            || intent_cycle_job::is_intent_cycle_kind(&kind)
            || memory_job::is_memory_kind(&kind)
            || retention_job::is_retention_kind(&kind)
            || learning_job::is_learning_kind(&kind)
        {
            if !lane.admission_available {
                continue;
            }
            let run_services = services.clone();
            let work_id = record.job.id.clone();
            let lane_name = if memory_job::is_memory_kind(&kind)
                || retention_job::is_retention_kind(&kind)
                || learning_job::is_learning_kind(&kind)
            {
                harw_job_runtime::lanes::LANE_MEMORY
            } else {
                harw_job_runtime::lanes::LANE_WORK_DRIVER
            };
            let defaults = lane.defaults;
            lane.try_spawn(&work_id, lane_name, async move {
                match run_services.run_ready_lane(record, None, defaults).await {
                    Ok(committed) => committed,
                    Err(error) => {
                        let error = withhold_part(&run_services.store, error);
                        tracing::warn!(%error, "durable profile job refused");
                        false
                    }
                }
            });
            continue;
        }
        // Kanban-Karten: Freigabe vor dem Claim prüfen (gebunden an die
        // gelesene Revision); ohne Wissensspeicher bleiben sie liegen.
        let kanban = if kanban_card::is_kanban_kind(&kind) {
            match kanban_card::gate(&services.store, &record, &services.context) {
                Some(gate) => Some(gate),
                None => continue,
            }
        } else {
            None
        };
        if services
            .run_one(record.job.id.clone(), record.input.clone(), kanban)
            .await
        {
            completed += 1;
        }
    }
    completed + lane.reap()
}

/// A native registration, owned only by the ingress with the private store.
/// The callback is the existing profile-admitted claim operation. The
/// generic parameter keeps the private issuer inaccessible to this module.
/// No ordinary job scan, background loop or implicit default provider.
#[cfg(all(target_os = "linux", feature = "onion"))]
type ClaimPaired<I> = fn(
    &I, &harw_session_host::membership::VerifiedUserMembership, &harw_job_runtime::WorkId,
    [u8; 32], u64, &harw_job_runtime::RunnerId,
) -> Result<Option<crate::session_serve_remote::app_adapter::worker::ManagedClaim>,
    harw_session_host::HostError>;

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) struct PairedWorker<I> {
    claim: ClaimPaired<I>,
    runner: harw_job_runtime::RunnerId,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
impl<I> PairedWorker<I> {
    pub(crate) fn register(claim: ClaimPaired<I>) -> Result<Self, harw_session_host::HostError> {
        let runner = harw_job_runtime::RunnerId::new("paired-worker")
            .map_err(|_| harw_session_host::HostError::Revoked)?;
        Ok(Self { claim, runner })
    }

    pub(crate) fn claim(
        &self, issuer: &I, member: &harw_session_host::membership::VerifiedUserMembership,
        job: &harw_job_runtime::WorkId, binding: [u8; 32], revision: u64,
    ) -> Result<Option<crate::session_serve_remote::app_adapter::worker::ManagedClaim>,
        harw_session_host::HostError>
    {
        (self.claim)(issuer, member, job, binding, revision, &self.runner)
    }
}

/// Drive the exact Personal UIA lease already claimed by the local launcher.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) async fn run_admitted_personal_cycle(
    store: Arc<JobStore>,
    context: Arc<JobWorkerContext>,
    record: harw_job_runtime::StoredJob,
    token: harw_job_runtime::LeaseToken,
    ttl: SignedDuration,
) -> Result<(), String> {
    if record.job.id != token.work_id
        || !harw_plan_bridge::cycle_job::needs_personal_launcher(&record)
    {
        return Err("The lease is not for the admitted Personal UIA cycle.".to_owned());
    }
    let control = WorkerExecutionControl::new();
    let runner = DurableJobRunner::new(Arc::clone(&store), Arc::new(JobExecutionRegistry::new()))
        .with_success_authority(control.personal_success.clone());
    runner
        .run_existing_claim(token, ttl, move |claim, _| {
            let task = ClaimTask {
                claim,
                profile_review:None,
                #[cfg(target_os = "linux")]
                job_policy_review:None,
                input: record.input,
                provider: Arc::new(NoGenericCycleModel),
                job_store: store,
                plan_services: None,
                control: Arc::clone(&control),
                context,
                kanban: None,
                #[cfg(target_os = "linux")]
                checkout: None,
                #[cfg(target_os = "linux")]
                checkout_review: None,
                driver_model_route: WorkDriverModelRoute::Configured,
            };
            (control as Arc<dyn ExecutionControl>, execute_claim(task))
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// A detached Personal UIA job builds its own reviewed provider after claim.
#[cfg(all(target_os = "linux", feature = "onion"))]
struct NoGenericCycleModel;

#[cfg(all(target_os = "linux", feature = "onion"))]
impl ModelProvider for NoGenericCycleModel {
    fn respond<'a>(&'a self, _: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async {
            Err(harw_core::ModelError::RequestFailed(
                "The detached Personal UIA cycle cannot use a generic model.".to_owned(),
            ))
        })
    }
}

/// Executes exactly the local WorkDriver record selected by the detached
/// launcher. The regular durable runner owns the claim, budget and fencing.
pub(crate) async fn run_admitted_work_driver(
    store: Arc<JobStore>,
    provider: Arc<dyn ModelProvider>,
    plan_services: Option<Arc<PlanNodeServices>>,
    context: Arc<JobWorkerContext>,
    record: harw_job_runtime::StoredJob,
    options: JobWorkerOptions,
    _owner: harw_job_store::RecordLock,
    launch: crate::chat_work_driver::DetachedLaunch,
) -> Result<(), String> {
    if !harw_ops::work_driver::is_work_driver_job(&record) || record.job.state != JobState::Ready {
        return Err("only an admitted Ready WorkDriver job can be launched".to_owned());
    }
    let work_id = record.job.id.clone();
    let mut services = WorkerServices::new(
        Arc::clone(&store),
        Arc::new(JobExecutionRegistry::new()),
        provider,
        plan_services,
        context,
    );
    services.driver_model_route = launch.model_route;
    let committed = services
        .run_ready_lane(record, Some(launch), options)
        .await?;
    if committed {
        return Ok(());
    }
    // Another fenced worker (such as an already running `harw serve`) can
    // win the same claim or the operator can stop it while we load config.
    let current = tokio::task::spawn_blocking({
        let work_id = work_id.clone();
        move || store.get(&work_id)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    if current.job.state == JobState::Ready {
        return Err(format!("WorkDriver job {work_id} was not claimed"));
    }
    Ok(())
}

/// Polls for durable jobs until `shutdown` is set.
///
/// # Description
/// This is intentionally a small composition loop. `harw serve` supplies the
/// shutdown watch channel; all job execution remains fenced by
/// [`DurableJobRunner`]. `work_driver` runs live in a lane owned by this loop
/// (see `WorkDriverLane`) and outlast a single poll; once `shutdown` is
/// observed, in-flight driver runs are interrupted before the loop returns
/// (their leases lapse; nothing is committed for them).
///
/// With `service.parts` the loop also serves the ledger of every active part
/// of an isolated project (see `PartLanes`), after the profile and within the
/// same lane limits.
///
/// # Arguments
/// - `store` (`Arc<JobStore>`): the durable job store.
/// - `executions` (`Arc<JobExecutionRegistry>`): fenced cancellation registry.
/// - `provider` (`Arc<dyn ModelProvider>`): the model behind every turn.
/// - `plan_services` (`Option<Arc<PlanNodeServices>>`): plan store, inherited
///   sandbox and plan actor; `None` disables plan-node execution.
/// - `shutdown` (`watch::Receiver<bool>`): set to `true` to end the loop.
/// - `context` (`Arc<JobWorkerContext>`): transcript root, configured
///   submitters and runtime root, handed to every poll; see
///   `run_job_worker_once` (tests) and `drive_worker_loop`.
/// - `service` ([`JobWorkerService`]): the `work_driver` lane size, for which
///   `harw serve` passes [`JobWorkerOptions::from_config`], and the isolated
///   projects to serve.
///
/// # Returns
/// Nothing; returns once `shutdown` is observed as `true` or its sender is
/// dropped.
///
/// # Concurrency
/// Intended to be driven by a dedicated `tokio` task. Driver runs are
/// spawned onto the same runtime; dropping this future aborts them. At most
/// `service.options.max_work_driver_runs` driver runs are in flight.
pub async fn run_job_worker_with_options(
    store: Arc<JobStore>,
    executions: Arc<JobExecutionRegistry>,
    provider: Arc<dyn ModelProvider>,
    plan_services: Option<Arc<PlanNodeServices>>,
    shutdown: watch::Receiver<bool>,
    context: Arc<JobWorkerContext>,
    service: JobWorkerService,
) {
    let services = WorkerServices::new(store, executions, provider, plan_services, context);
    drive_worker_loop(&services, shutdown, service).await;
}

// The loop behind `run_job_worker_with_options`; the driver lane and the lanes
// of the parts live exactly as long as the loop.
async fn drive_worker_loop(
    services: &WorkerServices,
    mut shutdown: watch::Receiver<bool>,
    service: JobWorkerService,
) {
    let JobWorkerService {
        options, parts,
        #[cfg(target_os = "linux")]
        checkout,
        #[cfg(target_os = "linux")]
        checkout_review,
        #[cfg(target_os = "linux")]
        job_policy_review,
        #[cfg(any(feature = "frontend-projection-worker", feature = "reviewed-python-worker"))]
        reviewed,
    } = service;
    #[cfg(any(feature = "frontend-projection-worker", feature = "reviewed-python-worker"))]
    let reviewed = reviewed.filter(|owners| owners.bound_to(services));
    #[cfg(any(target_os = "linux", feature = "frontend-projection-worker", feature = "reviewed-python-worker"))]
    let mounted = WorkerServices {
        #[cfg(target_os = "linux")]
        checkout: checkout.map(|owner| (owner, shutdown.clone())),
        #[cfg(target_os = "linux")]
        checkout_review: checkout_review.filter(|review| review.start(&services.store, shutdown.clone())),
        #[cfg(target_os = "linux")]
        job_policy_review: job_policy_review.filter(|review| review.start(&services.store, shutdown.clone())),
        #[cfg(feature = "reviewed-python-worker")]
        python: reviewed.as_ref().map(|owners| owners.python_slot(shutdown.clone())),
        #[cfg(feature = "frontend-projection-worker")]
        projection: reviewed.as_ref().map(|owners| owners.projection_slot(shutdown.clone())),
        ..services.clone()
    };
    #[cfg(any(target_os = "linux", feature = "frontend-projection-worker", feature = "reviewed-python-worker"))]
    let services = &mounted;
    let mut lane =
        WorkDriverLane::with_lanes(JobLanes::new(options.lane_limit(), options.memory_limit()));
    let mut parts = parts.map(PartLanes::new);
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let _child_info_receipt_recovery =
        child_info_sender::recover_on_start(Arc::clone(&services.store), shutdown.clone());
    let mut failed = false;
    loop {
        if *shutdown.borrow() {
            break;
        }
        // The global writer serializes limit changes with all claims.
        // Adjust the local task pools only after a valid profile read.
        let mut charges = Vec::new();
        lane.admission_available =
            match profile::refresh(Arc::clone(&services.store), options).await {
                Ok(Some(status)) => {
                    for lane_status in &status {
                        if let Some(pool) = lane.lanes.lane(&lane_status.lane)
                            && lane_status.limit != pool.limit()
                        {
                            pool.set_limit(lane_status.limit);
                        }
                    }
                    charges = status;
                    failed = false;
                    true
                }
                Ok(None) => false,
                Err(error) => {
                    if !failed {
                        tracing::warn!(%error, "profile admission unavailable, waiting for repair");
                    }
                    failed = true;
                    false
                }
            };
        if let Some(parts) = parts.as_mut() {
            parts.refresh(services, &mut lane, charges).await;
        }
        if *shutdown.borrow() {
            break;
        }
        let _ = poll_ready_jobs(services, &mut lane).await;
        if let Some(parts) = parts.as_mut() {
            parts.poll(&shutdown).await;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
        }
    }
    // Retire the optional physical model owner before aborting the
    // ordinary async lane. Its blocking tasks may still be unwinding.
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    if let Some(review)=services.job_policy_review.as_ref(){review.stop_command_tasks();}
    if let Some(parts) = parts.as_mut() {
        parts.close_all().await;
    }
    lane.shutdown().await;
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    if let Some(review)=services.job_policy_review.as_ref(){review.join_command_tasks().await;}
}

// ──────────────────────────────────────────────────────────────────────────────
// Parts of isolated projects
// ──────────────────────────────────────────────────────────────────────────────

/// Shortest time between two looks for new, locked or deleted parts.
const PART_RESCAN: std::time::Duration = std::time::Duration::from_secs(2);

/// Time after which a part that could not be opened is tried again; a try can
/// load the configuration of its project.
const PART_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// An active part with the services its jobs run on.
struct OpenPart {
    part: PartId,
    // The project folder, cwd and sandbox root of every job of the part.
    folder: PathBuf,
    memory: PartMemory,
    services: WorkerServices,
}

impl OpenPart {
    // Whether the part can be used right now. Reads the filesystem. The ledger
    // must exist: a worker never creates one.
    fn usable(memory: &PartMemory) -> bool {
        memory
            .context
            .memory
            .part_layout()
            .is_some_and(|layout| is_real_dir(&layout.root.join("jobs")))
            && harw_runtime::recheck(&memory.context).is_ok()
    }
}

struct PartLane {
    open: OpenPart,
    lane: WorkDriverLane,
    // A refused refresh was logged.
    failed: bool,
}

/// What [`scan_parts`] found.
struct PartScan {
    // Open parts that stay open.
    kept: BTreeSet<PartId>,
    opened: Vec<OpenPart>,
    // Active parts that could not be opened.
    refused: BTreeSet<PartId>,
    // Registry and parts were readable.
    readable: bool,
}

/// The open parts of the active profile, each with its own ledger, registry of
/// running jobs and lane.
///
/// # Description
/// A part is opened when it is active, belongs to an isolated project and
/// already has a ledger. It is closed as soon as one of that no longer holds:
/// its lane is aborted like at a worker shutdown, no outcome is committed, and
/// its jobs stay `Ready` or are reconciled after their lease.
///
/// # Concurrency
/// Owned by one worker loop.
struct PartLanes {
    source: Arc<PartSource>,
    // In `PartId` order, which is also the poll order.
    open: BTreeMap<PartId, PartLane>,
    // Parts that could not be opened, with the last try; logged once each.
    refused: BTreeMap<PartId, std::time::Instant>,
    // Last scan; `None` forces the next one.
    scanned: Option<std::time::Instant>,
    // An unreadable registry was logged.
    unreadable: bool,
}

impl PartLanes {
    fn new(source: PartSource) -> Self {
        Self {
            source: Arc::new(source),
            open: BTreeMap::new(),
            refused: BTreeMap::new(),
            scanned: None,
            unreadable: false,
        }
    }

    // Opens and closes parts, then brings the capacity of every lane up to
    // date. `charges` is the state of the profile after its own refresh.
    async fn refresh(
        &mut self,
        profile: &WorkerServices,
        lane: &mut WorkDriverLane,
        mut charges: Vec<LaneStatus>,
    ) {
        if self.scanned.is_none_or(|scanned| scanned.elapsed() >= PART_RESCAN) {
            self.rescan(profile, lane.lanes.clone()).await;
        }
        // Limits are those of the profile, never the ones of a part.
        let limits = JobWorkerOptions {
            max_work_driver_runs: lane.lanes.work_driver().limit(),
            max_memory_runs: lane.lanes.memory().limit(),
        };
        for part in self.open.values_mut() {
            part.lane.defaults = limits;
            part.lane.admission_available = false;
            if !still_usable(&part.open).await {
                self.scanned = None;
                continue;
            }
            match profile::refresh(Arc::clone(&part.open.services.store), limits).await {
                Ok(Some(status)) => {
                    charges.extend(status);
                    part.lane.admission_available = lane.admission_available;
                    part.failed = false;
                }
                Ok(None) => {}
                Err(_) => {
                    if !part.failed {
                        tracing::warn!("job_worker.project_part_admission_unavailable");
                    }
                    part.failed = true;
                }
            }
        }
        lane.room = (!self.open.is_empty()).then(|| lane_room(&lane.lanes, &charges));
        for part in self.open.values_mut() {
            part.lane.room = lane.room.clone();
        }
    }

    async fn rescan(&mut self, profile: &WorkerServices, lanes: JobLanes) {
        self.scanned = Some(std::time::Instant::now());
        let source = Arc::clone(&self.source);
        let base = profile.clone();
        let open: BTreeMap<PartId, (PathBuf, PartMemory)> = self
            .open
            .iter()
            .map(|(part, lane)| {
                let kept = (lane.open.folder.clone(), lane.open.memory.clone());
                (part.clone(), kept)
            })
            .collect();
        let skip: BTreeSet<PartId> = self
            .refused
            .iter()
            .filter(|(_, tried)| tried.elapsed() < PART_RETRY)
            .map(|(part, _)| part.clone())
            .collect();
        // Registry, configuration and sandbox are read here, not on the
        // single thread that also renews the leases.
        let scan =
            tokio::task::spawn_blocking(move || scan_parts(&source, &base, &open, &skip)).await;
        let scan = scan.unwrap_or_else(|_| PartScan::unreadable());
        if !scan.readable && !self.unreadable {
            tracing::warn!("job_worker.project_parts_unreadable");
        }
        self.unreadable = !scan.readable;
        let gone: Vec<PartId> = self
            .open
            .keys()
            .filter(|part| !scan.kept.contains(*part))
            .cloned()
            .collect();
        for part in gone {
            self.close(&part).await;
        }
        for part in scan.refused {
            let tried = std::time::Instant::now();
            if self.refused.insert(part, tried).is_none() {
                tracing::warn!("job_worker.project_part_not_opened");
            }
        }
        for open in scan.opened {
            let mut part_lane = WorkDriverLane::with_lanes(lanes.clone());
            part_lane.assembles = part_can_assemble(&open.memory);
            if !part_lane.assembles {
                tracing::warn!("job_worker.project_part_without_runtime");
            }
            let part = PartLane {
                open,
                lane: part_lane,
                failed: false,
            };
            self.refused.remove(&part.open.part);
            self.open.insert(part.open.part.clone(), part);
        }
    }

    // One poll of every open part, after the profile's.
    async fn poll(&mut self, shutdown: &watch::Receiver<bool>) {
        for part in self.open.values_mut() {
            if *shutdown.borrow() {
                return;
            }
            // Jobs before this one may have run for minutes.
            if !still_usable(&part.open).await {
                self.scanned = None;
                continue;
            }
            let _ = poll_ready_jobs(&part.open.services, &mut part.lane).await;
        }
    }

    async fn close(&mut self, part: &PartId) {
        if let Some(mut closed) = self.open.remove(part) {
            closed.lane.shutdown().await;
            tracing::info!("job_worker.project_part_closed");
        }
    }

    async fn close_all(&mut self) {
        while let Some((_, mut part)) = self.open.pop_first() {
            part.lane.shutdown().await;
        }
    }
}

async fn still_usable(open: &OpenPart) -> bool {
    let memory = open.memory.clone();
    tokio::task::spawn_blocking(move || OpenPart::usable(&memory))
        .await
        .unwrap_or(false)
}

// Free room of every lane: the limit minus what all ledgers have charged. A run
// that was just spawned may not be charged yet, but holds a permit.
fn lane_room(lanes: &JobLanes, charges: &[LaneStatus]) -> LaneRoom {
    let room = harw_job_runtime::lanes::LANE_NAMES
        .into_iter()
        .filter_map(|name| {
            let pool = lanes.lane(name)?.status();
            let charged = charges
                .iter()
                .filter(|status| status.lane == name)
                .fold(0_usize, |sum, status| sum.saturating_add(status.in_use));
            let busy = charged.max(pool.in_use);
            Some((name.to_owned(), pool.limit.saturating_sub(busy)))
        })
        .collect();
    Arc::new(Mutex::new(room))
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

impl PartScan {
    fn empty() -> Self {
        Self {
            kept: BTreeSet::new(),
            opened: Vec::new(),
            refused: BTreeSet::new(),
            readable: true,
        }
    }

    fn unreadable() -> Self {
        Self {
            readable: false,
            ..Self::empty()
        }
    }
}

// Compares the parts of the active profile with the open ones and builds the
// services of new ones. Creates no part and no ledger; a part without a ledger
// is not touched. Blocking.
fn scan_parts(
    source: &PartSource,
    base: &WorkerServices,
    open: &BTreeMap<PartId, (PathBuf, PartMemory)>,
    skip: &BTreeSet<PartId>,
) -> PartScan {
    let mut scan = PartScan::empty();
    let Some(place) = ProfilePlace::active(&source.home) else {
        return PartScan::unreadable();
    };
    // Another profile became active: its parts belong to another worker.
    let serves_profile = base
        .store
        .root()
        .parent()
        .and_then(|root| std::path::absolute(root).ok())
        .is_some_and(|root| root == place.dir);
    if !serves_profile {
        return scan;
    }
    let registry = match ProjectRegistry::load(&place.home) {
        Ok(RegistryState::Present(registry)) => registry,
        Ok(RegistryState::Missing) => return scan,
        Err(_) => return PartScan::unreadable(),
    };
    let parts = project_parts_dir(&place.dir);
    let keeps = |part: &PartId, folder: &Path, memory: &PartMemory| {
        folder.is_dir()
            && registry.records().iter().any(|record| {
                record.is_isolated()
                    && record.pending.is_none()
                    && record.canonical_root == folder
                    && record.part_id(&memory.principal) == *part
            })
            && OpenPart::usable(memory)
    };
    let Ok(records) = ProjectPartStore::new(parts.clone()).list() else {
        // One damaged part hides all of them: open nothing new.
        scan.readable = false;
        for (part, (folder, memory)) in open {
            if keeps(part, folder, memory) {
                scan.kept.insert(part.clone());
            }
        }
        return scan;
    };
    for record in records {
        let Ok(part) = record.part().as_str().parse::<PartId>() else {
            continue;
        };
        let ledger = parts.join(part.as_str()).join("jobs");
        if record.state() != PartState::Active || !is_real_dir(&ledger) {
            continue;
        }
        if let Some((folder, memory)) = open.get(&part) {
            if keeps(&part, folder, memory) {
                scan.kept.insert(part);
            }
            continue;
        }
        if skip.contains(&part) {
            continue;
        }
        match open_part(source, base, &place, &registry, &part) {
            Some(opened) => scan.opened.push(opened),
            None => {
                scan.refused.insert(part);
            }
        }
    }
    scan
}

// Builds the services of one part; every folder comes from the part and its
// project. `None` leaves its jobs `Ready`.
fn open_part(
    source: &PartSource,
    base: &WorkerServices,
    place: &ProfilePlace,
    registry: &ProjectRegistry,
    part: &PartId,
) -> Option<OpenPart> {
    let (record, principal) = part_owner(place, registry, part)?;
    let folder = record.canonical_root.clone();
    if !folder.is_dir() {
        return None;
    }
    let memory = resolve_part(place, part, principal, &folder)?;
    if !OpenPart::usable(&memory) {
        return None;
    }
    let layout = memory.context.memory.part_layout()?;
    let spec = crate::runtime_entry::runtime_spec(
        harw_runtime::EntryKind::McpServe,
        &place.home,
        &folder,
        crate::runtime_entry::local_principal(harw_types::IngressSurface::Mcp),
    );
    let (config, _) = harw_runtime::load_config(&spec).ok()?;
    let plan_config = crate::plan_tool_config_from_section(&config.harness.tools.plan).ok()?;
    let plan_services =
        crate::build_plan_home_services(&plan_config, &memory.context.project_home, &folder)
            .ok()?;
    let context = JobWorkerContext {
        // The transcript store finds the part through the session's binding.
        transcript_root: crate::runtime_entry::profile_sessions_root(&place.home).ok()?,
        configured_submitters: Arc::clone(&source.configured_submitters),
        runtime_root: Some(JobRuntimeRoot {
            home: place.home.clone(),
            cwd: folder.clone(),
        }),
        knowledge: harw_runtime::knowledge_store(&memory.context).map(Arc::new),
        verify_runner: crate::verify_sandbox::build(&place.home, &folder),
    };
    Some(OpenPart {
        part: part.clone(),
        folder,
        services: WorkerServices {
            // A profile assignment cannot be inherited by a project ledger.
            #[cfg(target_os = "linux")]
            checkout: None,
            #[cfg(target_os = "linux")]
            checkout_review: None,
            #[cfg(target_os = "linux")]
            job_policy_review: None,
            #[cfg(feature = "reviewed-python-worker")]
            python: None,
            #[cfg(feature = "frontend-projection-worker")]
            projection: None,
            store: Arc::new(JobStore::new(&layout.root)),
            executions: Arc::new(JobExecutionRegistry::new()),
            plan_services,
            context: Arc::new(context),
            ..base.clone()
        },
        memory,
    })
}

// Whether a job in a part may still run there. The worker checked the part
// before it polled, but a job can be claimed long after. `None` for a ledger
// outside every part, and for one without a home, which runs nothing.
fn part_refusal(jobs: &JobStore, context: &JobWorkerContext) -> Option<String> {
    let root = context.runtime_root.as_ref()?;
    let refused = || Some(PART_UNAVAILABLE.to_owned());
    let memory = match ledger_memory(&root.home, &root.cwd, jobs) {
        Ok(LedgerMemory::Profile) => return None,
        Ok(LedgerMemory::Part(memory)) => memory,
        Err(reason) => return Some(reason),
    };
    let sessions = crate::runtime_entry::profile_sessions_root(&root.home);
    if !sessions.is_ok_and(|sessions| sessions == context.transcript_root) {
        return refused();
    }
    let knowledge = context.knowledge.as_deref();
    if knowledge.is_some_and(|store| !harw_runtime::knowledge_matches(&memory.context, store)) {
        return refused();
    }
    None
}

// The reason of an outcome leaves the machine through `harw_job_status`; it
// must not name a part.
fn withhold_part_in(jobs: &JobStore, outcome: JobOutcome) -> JobOutcome {
    match outcome {
        JobOutcome::Succeeded { result } => JobOutcome::Succeeded { result },
        JobOutcome::Failed { reason } => JobOutcome::Failed {
            reason: withhold_part(jobs, reason),
        },
        JobOutcome::Cancelled { reason } => JobOutcome::Cancelled {
            reason: withhold_part(jobs, reason),
        },
        JobOutcome::Blocked { reason } => JobOutcome::Blocked {
            reason: withhold_part(jobs, reason),
        },
    }
}

// Kinds this worker knows how to execute. Every other kind belongs to another
// consumer and is left untouched (fail closed: an unknown `Custom` name is
// neither a plan node nor a Telegram work request).
fn is_supported_kind(kind: &JobKind) -> bool {
    if kind.review_route() != harw_job_runtime::job::ReviewRoute::Ordinary {
        return false;
    }
    match kind {
        JobKind::Worker | JobKind::Dream => true,
        JobKind::Custom(name) => {
            name == PLAN_NODE_JOB_KIND
                || name == harw_channel_telegram::TELEGRAM_WORK_REQUEST_JOB_KIND
                || name == harw_runtime::job_ledger::KANBAN_JOB_KIND
                || name == harw_runtime::job_ledger::WORK_DRIVER_JOB_KIND
                || name == harw_runtime::job_ledger::INTENT_CYCLE_JOB_KIND
                || name == harw_ops::memory_job::MEMORY_MAINTENANCE_JOB_KIND
                || name == harw_ops::retention_job::RETENTION_SWEEP_JOB_KIND
                || name == harw_ops::learning_job::LEARNING_EXTRACT_JOB_KIND
                || name == RELEASED_SOURCE_JOB_KIND
        }
    }
}

// Kinds whose execution assembles a runtime; the others work on their ledger
// and its stores alone.
fn needs_assembly(kind: &JobKind) -> bool {
    !(memory_job::is_memory_kind(kind)
        || retention_job::is_retention_kind(kind)
        || learning_job::is_learning_kind(kind))
}

// True only for the plan-node discriminator.
fn is_plan_node_kind(kind: &JobKind) -> bool {
    matches!(kind, JobKind::Custom(name) if name == PLAN_NODE_JOB_KIND)
}

// Wahr nur für den Diskriminator genehmigter Telegram-Aufträge.
fn is_telegram_work_kind(kind: &JobKind) -> bool {
    matches!(
        kind,
        JobKind::Custom(name) if name == harw_channel_telegram::TELEGRAM_WORK_REQUEST_JOB_KIND
    )
}

// ──────────────────────────────────────────────────────────────────────────────
// Claim dispatch
// ──────────────────────────────────────────────────────────────────────────────

/// Grund für Arbeit mit freigegebenen Quellen, deren Umhüllung oder Inhalt
/// dieser Worker nicht ausführen kann. Fester Text ohne Payload-Inhalte.
const MALFORMED_RELEASED_WORK: &str = "released source work is malformed or unreadable";

// The kind a claimed job runs as. Only the two kinds that recheck their
// released sources may come out of an envelope; anything else must not fall
// through to the prompt path.
fn claimed_kind(jobs: &JobStore, claim: &JobClaim) -> Result<JobKind, &'static str> {
    if claim.job.kind.review_route() != harw_job_runtime::job::ReviewRoute::Ordinary {
        return Err("reserved job requires its reviewed owner");
    }
    if !is_released_source_kind(&claim.job.kind) {
        return Ok(claim.job.kind.clone());
    }
    let stored = jobs
        .get(&claim.job.id)
        .map_err(|_| MALFORMED_RELEASED_WORK)?;
    let (work, released) = effective_job(&stored).map_err(|_| MALFORMED_RELEASED_WORK)?;
    let kind = &work.job.kind;
    if released.is_some()
        && (intent_cycle_job::is_intent_cycle_kind(kind)
            || work_driver_job::is_work_driver_kind(kind))
    {
        Ok(kind.clone())
    } else {
        Err(MALFORMED_RELEASED_WORK)
    }
}

// Der Dispatcher reicht jeden Dienst aus dem `ClaimTask` an genau einen
// Ausführungspfad weiter.
async fn execute_claim(task: ClaimTask) -> JobOutcome {
    let ClaimTask {
        claim,
        profile_review,
        #[cfg(target_os = "linux")]
        job_policy_review,
        input,
        provider,
        job_store,
        plan_services,
        control,
        context,
        kanban,
        driver_model_route,
        #[cfg(target_os = "linux")]
        checkout,
        #[cfg(target_os = "linux")]
        checkout_review,
    } = task;
    // Only a ledger in a part is checked: the profile's jobs keep their path.
    if is_part_ledger(&job_store) {
        let jobs = Arc::clone(&job_store);
        let checked = Arc::clone(&context);
        let refusal = tokio::task::spawn_blocking(move || part_refusal(&jobs, &checked))
            .await
            .unwrap_or_else(|_| Some(PART_UNAVAILABLE.to_owned()));
        if let Some(reason) = refusal {
            tracing::warn!("job_worker.project_part_refused");
            control.signal_completion();
            return JobOutcome::Blocked { reason };
        }
    }
    let kind = match claimed_kind(&job_store, &claim) {
        Ok(kind) => kind,
        Err(reason) => {
            control.signal_completion();
            return JobOutcome::Failed {
                reason: reason.to_owned(),
            };
        }
    };
    let ledger = Arc::clone(&job_store);
    let outcome = if let Some(gate) = kanban {
        kanban_card::execute_kanban_claim(
            claim,
            gate,
            provider,
            job_store,
            Arc::clone(&control),
            &context,
        )
        .await
    } else if memory_job::is_memory_kind(&kind) {
        memory_job::execute_memory_maintenance_claim(claim, input, job_store, Arc::clone(&control))
            .await
    } else if retention_job::is_retention_kind(&kind) {
        retention_job::execute_retention_sweep_claim(claim, input, job_store, Arc::clone(&control))
            .await
    } else if learning_job::is_learning_kind(&kind) {
        learning_job::execute_learning_extract_claim(
            claim,
            input,
            provider,
            job_store,
            Arc::clone(&control),
        )
        .await
    } else if intent_cycle_job::is_intent_cycle_kind(&kind) {
        intent_cycle_job::execute_intent_cycle_claim(
            claim,
            input,
            provider,
            job_store,
            Arc::clone(&control),
            &context,
        )
        .await
    } else if work_driver_job::is_work_driver_kind(&kind) {
        work_driver_job::execute_work_driver_claim(
            claim,
            profile_review,
            #[cfg(target_os = "linux")]
            job_policy_review,
            input,
            provider,
            job_store,
            plan_services,
            Arc::clone(&control),
            &context,
            driver_model_route,
            #[cfg(target_os = "linux")]
            checkout,
            #[cfg(target_os = "linux")]
            checkout_review,
        )
        .await
    } else if is_plan_node_kind(&kind) {
        execute_plan_node_claim(
            claim,
            input,
            provider,
            job_store,
            plan_services,
            Arc::clone(&control),
            &context,
        )
        .await
    } else if is_telegram_work_kind(&kind) {
        execute_telegram_work_claim(
            claim,
            input,
            provider,
            job_store,
            Arc::clone(&control),
            &context,
        )
        .await
    } else {
        execute_prompt_claim(
            claim,
            input,
            provider,
            job_store,
            Arc::clone(&control),
            &context,
        )
        .await
    };
    control.signal_completion();
    withhold_part_in(&ledger, outcome)
}

// The historical path: a trusted prompt string, no tools, no permissions —
// now assembled as `EntryKind::JobPrompt` (W2d-2 J1).
//
// P0.12 (Register F-123): Ohne diese Prüfungen hätte jeder `SubmitOwn`-Principal
// unbegrenzten Modellzugang auf Serverkosten. Deshalb gilt, in dieser
// Reihenfolge und jeweils fail closed:
// 1. Scope: Claim, Lease und `JobScope` müssen zum Worker- und
//    Principal-Kontext passen (`check_prompt_claim_scope`), sonst
//    `Failed{scope: …}` **ohne** Modellaufruf.
// 2. Prompt: eine fehlende oder leere Eingabe blockiert (`prompt_from_input`).
// 3. Budget: das Job-Budget wird auf die harten MCP-Obergrenzen gedeckelt
//    (`effective_prompt_budget`). Tokens werden nach jeder Modell-Runde aus der
//    gemeldeten Usage verbucht (`BudgetedModelProvider`); die Wanduhr läuft als
//    `tokio::time::timeout` um den ganzen Turn. Überschreitung ⇒
//    `Failed{budget: …}`, danach kein weiterer Modellaufruf.
// 4. Runtime (W2d-2 J1, E3): ohne HARW-Home `Blocked{MISSING_RUNTIME_ROOT}`;
//    ein Montagefehler endet als `Failed` — beides ohne Modellaufruf.
async fn execute_prompt_claim(
    claim: JobClaim,
    input: serde_json::Value,
    provider: Arc<dyn ModelProvider>,
    job_store: Arc<JobStore>,
    control: Arc<WorkerExecutionControl>,
    context: &JobWorkerContext,
) -> JobOutcome {
    let work_id = claim.job.id.as_str().to_owned();

    if let Err(reason) = check_prompt_claim_scope(&claim, &input, &context.configured_submitters) {
        tracing::warn!(work_id = %work_id, reason = %reason, "prompt job rejected before any model call");
        return JobOutcome::Failed { reason };
    }
    // `check_prompt_claim_scope` hat den Einreicher bereits als gültigen
    // Operator geprüft; der zweite Blick ist nur die fail-closed Entpackung.
    let submitter_id = match claim.scope.submitter() {
        harw_types::ApprovalActor::Operator { id } => id.to_owned(),
        harw_types::ApprovalActor::ChannelPeer { .. } => {
            return JobOutcome::Failed {
                reason: "scope: the job submitter has no valid operator id".to_owned(),
            };
        }
    };

    // A native attempt is never an ordinary prompt, even on an unsupported
    // build, malformed input, missing operator grant or lost receipt.
    if input.get("embedded_worker").is_some() {
        #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
        if claim.job.kind == JobKind::Worker
            && context.runtime_root.is_some()
            // The native worker keeps its journal and receipts in the profile.
            && !is_part_ledger(&job_store)
        {
            return native_worker::execute(
                claim,
                &input,
                job_store,
                &submitter_id,
                control.cancellation(),
            )
            .await;
        }
        return JobOutcome::Failed {
            reason: "native worker owner unavailable".to_owned(),
        };
    }

    let prompt = match prompt_from_input(&input) {
        Ok(prompt) => prompt,
        Err(reason) => return JobOutcome::Blocked { reason },
    };

    run_prompt_turn(
        claim,
        &submitter_id,
        prompt,
        provider,
        job_store,
        control,
        context,
    )
    .await
}

/// Grund für eine Telegram-Auftrags-Payload, die nicht dekodiert werden kann
/// oder leere Pflichtfelder trägt. Fester Text: Payload-Inhalte (Aufgabentext,
/// Serde-Details) erscheinen nie im Grund, der über MCP zurückgeht.
const MALFORMED_TELEGRAM_PAYLOAD: &str = "telegram work request payload is malformed";

// Ausführungspfad für genehmigte Telegram-Aufträge
// (`harw_channel_telegram::TELEGRAM_WORK_REQUEST_JOB_KIND`).
//
// Reihenfolge, jeweils fail closed und ohne Modellaufruf bei Ablehnung:
// 1. Zaun: Lease, Job-id und Tenant/Workspace wie bei Prompt-Jobs
//    (`check_claim_fence`); eine Eingabe darf den Scope nicht umlenken
//    (`check_input_declared_scope`). Die MCP-Einreicherprüfung entfällt: der
//    Einreicher ist hier typischerweise ein `ChannelPeer`, dessen Auftrag im
//    Telegram-Fluss geprüft und genehmigt wurde; `Custom`-Arten kann ein
//    MCP-Client nicht einreichen.
// 2. Payload: `crate::telegram_launcher::decode_payload`; eine fehlerhafte
//    Payload oder ein leerer Aufgabentext ⇒ endgültiges `Failed`
//    (`MALFORMED_TELEGRAM_PAYLOAD`), kein `Blocked` — ein erneuter Versuch
//    kann dieselbe Payload nie reparieren.
// 3. Turn: `run_prompt_turn` — exakt der Prompt-Job-Pfad (`JobEntry::Prompt`,
//    Budget-Deckelung, Wanduhr, Runtime-Montage).
async fn execute_telegram_work_claim(
    claim: JobClaim,
    input: serde_json::Value,
    provider: Arc<dyn ModelProvider>,
    job_store: Arc<JobStore>,
    control: Arc<WorkerExecutionControl>,
    context: &JobWorkerContext,
) -> JobOutcome {
    let work_id = claim.job.id.as_str().to_owned();

    let fenced = check_claim_fence(&claim)
        .and_then(|()| check_input_declared_scope(&claim.scope, &input))
        .and_then(|()| telegram_submitter_id(claim.scope.submitter()));
    let submitter_id = match fenced {
        Ok(submitter_id) => submitter_id,
        Err(reason) => {
            tracing::warn!(work_id = %work_id, reason = %reason, "telegram work job rejected before any model call");
            return JobOutcome::Failed { reason };
        }
    };

    let payload = match telegram_payload_from_input(&input) {
        Ok(payload) => payload,
        Err(reason) => {
            tracing::warn!(work_id = %work_id, "telegram work job carries a malformed payload");
            return JobOutcome::Failed { reason };
        }
    };
    tracing::info!(
        work_id = %work_id,
        request = %payload.work_id,
        requested_by = %payload.requested_by,
        "executing approved telegram work request"
    );

    run_prompt_turn(
        claim,
        &submitter_id,
        payload.task,
        provider,
        job_store,
        control,
        context,
    )
    .await
}

// Dekodiert die Launcher-Payload aus der Job-Eingabe. Der Launcher legt die
// Payload als JSON-Objekt ab; eine als JSON-Text gespeicherte Zeichenkette
// wird ebenfalls akzeptiert. Pflichtfelder dürfen nicht leer sein; der
// Aufgabentext wird getrimmt.
fn telegram_payload_from_input(
    input: &serde_json::Value,
) -> Result<crate::telegram_launcher::TelegramWorkPayload, String> {
    let bytes = match input {
        serde_json::Value::String(text) => text.as_bytes().to_vec(),
        other => serde_json::to_vec(other).map_err(|_| MALFORMED_TELEGRAM_PAYLOAD.to_owned())?,
    };
    let mut payload = crate::telegram_launcher::decode_payload(&bytes)
        .map_err(|_| MALFORMED_TELEGRAM_PAYLOAD.to_owned())?;
    let task = payload.task.trim();
    if task.is_empty() || payload.work_id.trim().is_empty() {
        return Err(MALFORMED_TELEGRAM_PAYLOAD.to_owned());
    }
    payload.task = task.to_owned();
    Ok(payload)
}

// Principal-Kennung eines Telegram-Auftrags aus dem serverseitig aufgelösten
// Einreicher des Job-Scopes — nie aus der Payload. Ein `ChannelPeer` wird als
// `<channel>:<peer>` geführt.
fn telegram_submitter_id(submitter: &harw_types::ApprovalActor) -> Result<String, String> {
    match submitter {
        harw_types::ApprovalActor::Operator { id } if is_scope_identifier(id) => Ok(id.clone()),
        harw_types::ApprovalActor::ChannelPeer { channel, peer }
            if is_scope_identifier(channel.as_str()) && is_scope_identifier(peer.as_str()) =>
        {
            Ok(format!("{}:{}", channel.as_str(), peer.as_str()))
        }
        _ => Err("scope: the job submitter is not a valid identity".to_owned()),
    }
}

// Gemeinsamer Turn-Pfad für Prompt-Jobs und Telegram-Aufträge: Budget,
// Wanduhr, Runtime-Montage (`JobEntry::Prompt`) und Ausführung. Aufrufer haben
// Zaun und Eingabe bereits geprüft.
async fn run_prompt_turn(
    mut claim: JobClaim,
    submitter_id: &str,
    prompt: String,
    provider: Arc<dyn ModelProvider>,
    job_store: Arc<JobStore>,
    control: Arc<WorkerExecutionControl>,
    context: &JobWorkerContext,
) -> JobOutcome {
    let work_id = claim.job.id.as_str().to_owned();

    // Offene Usage eines früheren Versuchs zuerst verrechnen, vor Wanduhr-
    // Fenster und Ledger: ein Reclaim startet nie mit frischem Budget.
    if let Err(reason) = settle_claim_usage(&job_store, &mut claim).await {
        tracing::error!(work_id = %work_id, reason = %reason, "prompt job usage accounting unresolved");
        return JobOutcome::Failed { reason };
    }

    let budget = effective_prompt_budget(&claim.job.budget);
    let wall = match prompt_wall_allowance(
        &budget,
        &claim.job.usage,
        &claim.lease,
        Timestamp::now(),
    ) {
        Ok(wall) => wall,
        Err(reason) => {
            tracing::warn!(work_id = %work_id, reason = %reason, "prompt job has no wall-clock budget left");
            return JobOutcome::Failed { reason };
        }
    };

    let Some(runtime_root) = context.runtime_root.as_ref() else {
        tracing::warn!(work_id = %work_id, "prompt job claimed by a worker without a HARW home");
        return JobOutcome::Blocked {
            reason: MISSING_RUNTIME_ROOT.to_owned(),
        };
    };

    let ledger = PromptTokenLedger::persisted(
        budget,
        claim.job.usage.clone(),
        Arc::clone(&job_store),
        claim.token.clone(),
    );
    let _flusher = ledger.spawn_flusher(USAGE_FLUSH_INTERVAL);
    let budgeted: Arc<dyn ModelProvider> = Arc::new(BudgetedModelProvider {
        inner: provider,
        ledger: Arc::clone(&ledger),
    });

    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let mount_started = tokio::time::Instant::now();
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let child_info = if claim.job.kind == JobKind::Worker {
        let grant =
            child_info_sender::mount(&claim, Arc::clone(&job_store), control.cancellation());
        match tokio::time::timeout(wall.duration, grant).await {
            Ok(Ok(sender)) => sender,
            Ok(Err(())) => {
                return ledger
                    .finish(JobOutcome::Blocked {
                        reason: "independent Internal worker enrollment unavailable".into(),
                    })
                    .await;
            }
            Err(_) => {
                return ledger
                    .finish(JobOutcome::Failed {
                        reason: wall.reason,
                    })
                    .await;
            }
        }
    } else {
        None
    };
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let wall = PromptWallAllowance {
        duration: wall.duration.saturating_sub(mount_started.elapsed()),
        reason: wall.reason,
    };
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if wall.duration.is_zero() {
        return ledger
            .finish(JobOutcome::Failed {
                reason: wall.reason,
            })
            .await;
    }
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    let turn_started = tokio::time::Instant::now();

    let assembled = assemble_job_turn(
        JobAssemblyInputs {
            entry: JobEntry::Prompt,
            home: &runtime_root.home,
            cwd: &runtime_root.cwd,
            principal: job_principal(submitter_id),
            session_id: durable_session_id(&claim),
            state_store: job_state_store(&context.transcript_root),
            job_store,
            model: budgeted,
            narrowing: None,
        },
        PauseDisposition::Blocked,
        None,
    );
    let (setup, model) = match assembled {
        Ok(assembled) => assembled,
        Err(reason) => {
            tracing::error!(work_id = %work_id, reason = %reason, "prompt job runtime assembly failed");
            return JobOutcome::Failed { reason };
        }
    };

    let turn = execute_turn(
        claim,
        prompt,
        model,
        Arc::clone(&control),
        setup,
        ledger_tool_meter(&ledger),
    );
    let outcome = match tokio::time::timeout(wall.duration, turn).await {
        // Ein Abbruch durch den Supervisor bleibt ein Abbruch; jeder andere
        // Ausgang eines Turns, der das Token-Budget gerissen hat, ist ein
        // Budget-Fehlschlag — auch wenn das Modell noch geantwortet hat.
        Ok(outcome @ JobOutcome::Cancelled { .. }) => outcome,
        Ok(outcome) => match ledger.exceeded() {
            Some(reason) => {
                tracing::warn!(work_id = %work_id, reason = %reason, "prompt job stopped by its ledger (budget, lease or usage accounting)");
                JobOutcome::Failed { reason }
            }
            None => outcome,
        },
        Err(_elapsed) => {
            // Der Turn läuft in einem eigenen Task (`execute_turn`). Das
            // Verwerfen des Futures allein beendet ihn nicht: erst den Ledger
            // schließen (jede weitere Runde wird abgewiesen), dann den Task
            // hart abbrechen.
            ledger.close(wall.reason.clone());
            control.force_abort();
            control.clear_abort_handle();
            tracing::warn!(work_id = %work_id, reason = %wall.reason, "prompt job exceeded its wall-clock window");
            JobOutcome::Failed {
                reason: wall.reason,
            }
        }
    };
    // Letzter Stand vor dem Festschreiben des Ausgangs durch den Runner.
    let outcome = ledger.finish(outcome).await;
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    if let Some(sender) = child_info {
        sender
            .publish_completed(
                &outcome,
                wall.duration.saturating_sub(turn_started.elapsed()),
            )
            .await;
    }
    outcome
}

/// Sicherheitsabstand zwischen dem Ende des Wanduhr-Fensters eines Prompt-Jobs
/// und dem Ablauf seiner Lease, damit `JobStore::complete` den Ausgang noch
/// unter gültiger Lease festschreiben kann (ohne Lease-Erneuerung, W4a).
const PROMPT_LEASE_COMMIT_MARGIN_SECONDS: i64 = 5;

// Scope-Durchsetzung für Prompt-Jobs (P0.12). Liefert `Err(reason)` mit dem
// Präfix `scope:`; Werte aus Scope oder Eingabe erscheinen bewusst nicht im
// Grund, weil der Grund über MCP an den Client zurückgeht.
//
// Worker-Kontext: `JobStore::claim` setzt `lease.holder` auf die `worker_id`
// der `ClaimRequest` und `token`/`lease` auf die geclaimte Work-ID. Ein Claim,
// der nicht genau diesem Worker und genau diesem Job gehört, wird nie
// ausgeführt.
//
// Principal-Kontext: Prompt-Jobs (`Worker`/`Dream`) werden in Produktion nur
// von `DurableMcpSupervisor::submit_job` zugelassen, das Tenant/Workspace aus
// dem authentifizierten `McpPrincipal` und als Einreicher dessen
// `ApprovalActor::Operator` setzt. Alles andere passt nicht zu diesem Pfad.
// Eine Eingabe, die selbst einen Tenant/Workspace adressiert, muss exakt dem
// serverseitig aufgelösten Scope entsprechen.
//
// Konfigurations-Kontext (W2d-1/C1, Restlücke aus W1-13): Der Einreicher muss
// zusätzlich ein *aktuell* konfigurierter MCP-Principal sein
// (`runtime_jobs::configured_principal_ids`, exakter Vergleich). Ein Job, dessen
// Principal seit der Einreichung aus der Config entfernt wurde, läuft nicht mehr.
fn check_prompt_claim_scope(
    claim: &JobClaim,
    input: &serde_json::Value,
    configured_submitters: &BTreeSet<String>,
) -> Result<(), String> {
    check_claim_fence(claim)?;
    match claim.scope.submitter() {
        harw_types::ApprovalActor::Operator { id } if is_scope_identifier(id) => {
            if !configured_submitters.contains(id) {
                return Err("scope: Einreicher ist kein konfigurierter MCP-Principal".to_owned());
            }
        }
        harw_types::ApprovalActor::Operator { .. } => {
            return Err("scope: the job submitter has no valid operator id".to_owned());
        }
        harw_types::ApprovalActor::ChannelPeer { .. } => {
            return Err(
                "scope: prompt jobs run only for authenticated MCP operators, not channel peers"
                    .to_owned(),
            );
        }
    }
    check_input_declared_scope(&claim.scope, input)
}

// Worker- und Scope-Zaun, den jeder Prompt-Turn (Prompt-Job wie
// Telegram-Auftrag) vor jedem Modellaufruf besteht: der Claim gehört genau
// diesem Worker und genau diesem Job, Tenant und Workspace sind gültige
// Kennungen.
fn check_claim_fence(claim: &JobClaim) -> Result<(), String> {
    check_claim_fence_for(claim, WORKER_ID)
}

fn check_claim_fence_for(claim: &JobClaim, expected_worker: &str) -> Result<(), String> {
    if claim.lease.holder != expected_worker {
        return Err("scope: the job lease is held by another worker".to_owned());
    }
    if claim.lease.work_id != claim.job.id || claim.token.work_id != claim.job.id {
        return Err("scope: the job lease names another job".to_owned());
    }
    if !is_scope_identifier(claim.scope.tenant().as_str()) {
        return Err("scope: the job tenant is not a valid identifier".to_owned());
    }
    if !is_scope_identifier(claim.scope.workspace().as_str()) {
        return Err("scope: the job workspace is not a valid identifier".to_owned());
    }
    Ok(())
}

// Eine Eingabe darf den Scope nicht umlenken: `tenant`, `workspace` oder ein
// `scope`-Objekt müssen, falls vorhanden, exakt dem Scope des Jobs entsprechen.
// Eine Nicht-Objekt-Eingabe ist hier kein Scope-Fall; `prompt_from_input`
// blockiert sie danach.
fn check_input_declared_scope(
    scope: &harw_job_runtime::JobScope,
    input: &serde_json::Value,
) -> Result<(), String> {
    let Some(object) = input.as_object() else {
        return Ok(());
    };
    check_declared_scope_fields(scope, object, "job input")?;
    let Some(declared) = object.get("scope") else {
        return Ok(());
    };
    let Some(declared) = declared.as_object() else {
        return Err("scope: the job input declares a malformed scope".to_owned());
    };
    if declared
        .keys()
        .any(|key| !matches!(key.as_str(), "tenant" | "workspace"))
    {
        return Err("scope: the job input scope names an unknown field".to_owned());
    }
    check_declared_scope_fields(scope, declared, "job input scope")
}

fn check_declared_scope_fields(
    scope: &harw_job_runtime::JobScope,
    object: &serde_json::Map<String, serde_json::Value>,
    origin: &str,
) -> Result<(), String> {
    for (key, expected) in [
        ("tenant", scope.tenant().as_str()),
        ("workspace", scope.workspace().as_str()),
    ] {
        if let Some(declared) = object.get(key)
            && declared.as_str() != Some(expected)
        {
            return Err(format!(
                "scope: the {origin} declares a {key} other than the job's server-resolved {key}"
            ));
        }
    }
    Ok(())
}

// Nicht leer, keine Rand-Leerzeichen, keine Steuerzeichen.
fn is_scope_identifier(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

// Deckelt das gespeicherte Budget eines Prompt-Jobs auf die harten
// MCP-Obergrenzen (`harw_mcp_server::supervisor::McpJobBudgetLimits`). Der
// Supervisor lehnt größere Budgets bereits ab; diese Deckelung schützt zusätzlich
// vor Altbeständen (`Budget::unbounded()` vor P0.12) und anderen Einreichern.
// Das Ergebnis hat nie ein `None`-Feld.
fn effective_prompt_budget(stored: &harw_job_runtime::Budget) -> harw_job_runtime::Budget {
    let ceiling = harw_mcp_server::supervisor::McpJobBudgetLimits::server_default();
    harw_job_runtime::Budget {
        max_tokens: Some(stored.max_tokens.map_or(ceiling.max_tokens(), |limit| {
            limit.min(ceiling.max_tokens())
        })),
        max_wall: Some(
            stored
                .max_wall
                .map_or(ceiling.max_wall(), |limit| limit.min(ceiling.max_wall())),
        ),
        max_tool_calls: Some(
            stored
                .max_tool_calls
                .map_or(ceiling.max_tool_calls(), |limit| {
                    limit.min(ceiling.max_tool_calls())
                }),
        ),
    }
}

/// Das Wanduhr-Fenster eines Prompt-Turns samt dem Grund, der bei Ablauf
/// gemeldet wird.
struct PromptWallAllowance {
    /// Maximale Laufzeit des Turns.
    duration: std::time::Duration,
    /// `Failed`-Grund bei Ablauf (`budget:` oder `lease:`).
    reason: String,
}

// Verbleibendes Wanduhr-Budget, zusätzlich begrenzt durch die verbleibende
// Lease-Gültigkeit abzüglich `PROMPT_LEASE_COMMIT_MARGIN_SECONDS`: ohne
// Lease-Erneuerung (W4a) könnte ein längerer Turn seinen Ausgang ohnehin nicht
// mehr festschreiben und bliebe als `Running` liegen.
fn prompt_wall_allowance(
    budget: &harw_job_runtime::Budget,
    usage: &harw_job_runtime::BudgetUsage,
    lease: &harw_job_runtime::Lease,
    now: Timestamp,
) -> Result<PromptWallAllowance, String> {
    let Some(max_wall) = budget.max_wall else {
        return Err("budget: the job has no wall-clock limit".to_owned());
    };
    let budget_left = max_wall.saturating_sub(usage.wall);
    if budget_left <= SignedDuration::ZERO {
        return Err("budget: the wall-clock budget is already exhausted".to_owned());
    }
    let lease_left =
        now.duration_until(lease.expires_at)
            .saturating_sub(SignedDuration::from_secs(
                PROMPT_LEASE_COMMIT_MARGIN_SECONDS,
            ));
    if lease_left <= SignedDuration::ZERO {
        return Err("lease: too little lease time is left to run the job".to_owned());
    }
    let (window, reason) = if lease_left < budget_left {
        (
            lease_left,
            format!(
                "lease: the turn exceeded the {} ms left on the job lease",
                lease_left.as_millis()
            ),
        )
    } else {
        (
            budget_left,
            format!(
                "budget: wall-clock limit of {} ms exceeded",
                budget_left.as_millis()
            ),
        )
    };
    let duration = std::time::Duration::try_from(window)
        .map_err(|_| "budget: the wall-clock window is not representable".to_owned())?;
    Ok(PromptWallAllowance { duration, reason })
}

/// Token-Buchhaltung eines Prompt-Jobs über alle Modell-Runden seines Turns.
///
/// # Description
/// Quelle ist die `ModelResponse::usage` jeder Runde — dieselbe Größe, die
/// `harw_core::turn_loop::drive_turn` in `total_usage` und damit in
/// `AgentSession::total_usage` aufsummiert. Gebucht wird mit
/// [`harw_job_runtime::Budget::charge_tokens`] über `TokenUsage::total()`
/// (Input + Output). Nach dem ersten Überschreiten ist der Ledger dauerhaft
/// geschlossen.
///
/// # Concurrency
/// Geteilt als `Arc`; der `Mutex` wird nie über ein `await` gehalten.
struct PromptTokenLedger {
    budget: harw_job_runtime::Budget,
    state: Mutex<PromptTokenState>,
    // Ziel der Persistierung (`flush`); `None` für einen rein flüchtigen Ledger.
    sink: Option<UsageSink>,
    // Start des Turns und die beim Claim bereits persistierte Wanduhr; daraus
    // ergibt sich die laufende Wanduhr in `snapshot`.
    started: std::time::Instant,
    base_wall: SignedDuration,
    // Serialisiert `flush`, die Rundenreservierung und das Nehmen des
    // Lease-Halts: ein älterer Stand wird nie nach einem neueren geschrieben
    // (der Store lehnt Rückschritte ab), und ob ein Schritt unter einem
    // laufenden Halt läuft, ändert sich nicht, während er läuft.
    flush_gate: tokio::sync::Mutex<()>,
    // Lease-Halt laufender Werkzeugaufrufe ([`LeaseHold`]); lebt, solange ein
    // Permit lebt. Neu genommen nur unter `flush_gate`.
    lease_hold: Mutex<std::sync::Weak<LeaseHold>>,
}

struct PromptTokenState {
    usage: harw_job_runtime::BudgetUsage,
    exceeded: Option<String>,
    // Reservierte Modell-Runden, deren Usage noch nicht verbucht ist
    // ([`RoundReservation`]); mehrere Worker-Turns können sich einen Ledger
    // teilen (WorkDriver).
    rounds_in_flight: u32,
    // Ob eine Rundenreservierung dieses Ledgers auf der Platte liegen kann.
    reservation_marked: bool,
    // Eine Runde endete nach dem Aufruf des Providers ohne verbuchte Usage
    // (Fehler, Abbruch, nicht verbuchbare Usage; Review P1 4394111159): ihr
    // Verbrauch ist unbewiesen. Jede weitere Reservierung dieses Ledgers
    // trägt das (`usage_marker::InFlightUsage::unproven_spend`) und wird nie
    // entfernt.
    unproven_spend: bool,
    // Ob ein unter gehaltener Lease gebuchter Stand als Marker liegen kann
    // (`UsageWrite::Booked`); der nächste Flush ohne Halt entfernt ihn nach
    // dem Festschreiben.
    booking_marked: bool,
}

// Job-Store und Lease-Token, unter denen der Ledger seine Usage festschreibt,
// sowie der Marker-Speicher für Usage, die sich nicht festschreiben ließ.
struct UsageSink {
    store: Arc<JobStore>,
    token: harw_job_runtime::LeaseToken,
    markers: usage_marker::UsageMarkerStore,
}

/// Intervall, in dem ein laufender Turn seine Usage zusätzlich zu den
/// Runden-Flushes in den Job-Store schreibt.
pub(super) const USAGE_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Hält den periodischen Usage-Flush eines Ledgers am Leben; das Verwerfen
/// bricht den Task ab.
pub(super) struct UsageFlusher(tokio::task::JoinHandle<()>);

impl Drop for UsageFlusher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Schließgrund des Ledgers nach verlorener Lease.
const USAGE_LEASE_LOST_REASON: &str = "lease: job lease lost; usage could not be recorded";

// Schließgrund des Ledgers, wenn die Usage nicht durabel festgeschrieben werden
// konnte.
const USAGE_UNRECORDED_REASON: &str =
    "usage: job usage could not be recorded durably; no further model rounds";

// Schließgrund des Ledgers, wenn eine Modell-Runde nicht durabel reserviert
// werden konnte (Review B2 zu #151); die Runde hat nichts ausgegeben.
const USAGE_RESERVATION_FAILED_REASON: &str =
    "usage: the model round could not be reserved durably; no further model rounds";

// Schließgrund des Ledgers, wenn sich die Lease für einen gebuchten
// Werkzeugaufruf nicht halten ließ (Lease-Zaun, Review P1 4394111171); das
// Werkzeug lief nicht.
const USAGE_LEASE_HOLD_FAILED_REASON: &str =
    "lease: the job lease could not be held for the tool call; no further tool call";

// Grund eines Markers, der einen Stand unter dem Lease-Halt eines laufenden
// Werkzeugaufrufs bucht (`UsageWrite::Booked`).
const USAGE_BOOKED_UNDER_HOLD_REASON: &str =
    "usage booked while a running tool call held the job lease";

// Präfix aller `Failed`-Gründe, die aus nicht verbuchter Usage entstehen.
const USAGE_UNRESOLVED_PREFIX: &str = "usage accounting unresolved: ";

// Wiederholungen und Pause (je Versuch verlängert) bei kurzzeitig belegter
// Job-Sperre: ein gleichzeitiger Heartbeat oder Abbruch ist kein Speicherfehler.
const USAGE_LOCK_RETRIES: u32 = 5;
const USAGE_LOCK_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// Grund, aus dem [`PromptTokenLedger::flush`] die Usage nicht festschreiben
/// konnte.
///
/// # Description
/// In beiden Fällen ist der Ledger danach geschlossen: es folgt keine weitere
/// Modell-Runde.
#[derive(Debug)]
pub(super) enum UsageFlushError {
    /// Die Lease des Jobs ist verloren (Token passt nicht mehr, Lease
    /// abgelaufen oder Job bereits terminal); ein anderer Worker besitzt den
    /// Job.
    LeaseLost,
    /// Das Festschreiben scheiterte an einem Speicherfehler. Die Usage ist als
    /// Marker abgelegt, soweit das gelang (siehe Moduldoku, "Usage
    /// accounting"); der Text nennt den Grund.
    NotRecorded(String),
}

impl std::fmt::Display for UsageFlushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeaseLost => f.write_str(USAGE_LEASE_LOST_REASON),
            Self::NotRecorded(reason) => write!(f, "{USAGE_UNRESOLVED_PREFIX}{reason}"),
        }
    }
}

impl std::error::Error for UsageFlushError {}

// Was ein Flush mit der Rundenreservierung tun muss (Review B2 zu #151).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationStep {
    // Keine Reservierung dieses Ledgers liegt auf der Platte.
    Untouched,
    // Runden sind offen (oder eine Runde mit unbewiesenem Verbrauch): die
    // Reservierung VOR dem Festschreiben auf den festzuschreibenden Stand
    // anheben. Sonst bewiese der neue Stand beim Reclaim eine Runde, die noch
    // gar nicht verbucht ist.
    Advance,
    // Keine Runde offen: die Reservierung NACH erfolgreichem Festschreiben
    // entfernen.
    Clear,
}

// Was ein Flush außer dem Festschreiben tun muss; aus derselben Sperre gelesen
// wie der festzuschreibende Stand.
#[derive(Debug, Clone, Copy)]
struct FlushPlan {
    reservation: ReservationStep,
    // Die angehobene Reservierung trägt `unproven_spend`.
    unproven_spend: bool,
    // Ein unter gehaltener Lease gebuchter Marker kann noch liegen.
    booking_marked: bool,
}

// Ergebnis eines Festschreib-Versuchs auf dem Blocking-Thread.
enum UsageWrite {
    // Festgeschrieben; `cleared`: die Rundenreservierung wurde entfernt;
    // `unbooked`: kein unter gehaltener Lease gebuchter Marker liegt mehr.
    Recorded {
        cleared: bool,
        unbooked: bool,
    },
    // Unter dem Lease-Halt eines laufenden Werkzeugaufrufs in den Marker
    // gebucht: die Job-Sperre gehört diesem Prozess, `record_usage` käme
    // nicht an sie heran. Ein Reclaim verrechnet den Marker zuerst; der
    // nächste Flush ohne Halt schreibt den Stand in den Job-Datensatz.
    Booked,
    LeaseLost,
    // Anderer Speicherfehler: `reason` nennt ihn, `marker` ist das Ergebnis des
    // Marker-Schreibens.
    Failed {
        reason: String,
        marker: Result<(), String>,
    },
    // Die Reservierung ließ sich nicht anheben; bewusst nichts
    // festgeschrieben und kein Marker geschrieben: die liegende Reservierung
    // (älterer, höchstens gleich großer Stand) sperrt jeden Reclaim, während
    // ein Marker mit dem neuen Stand eine offene Runde als verbucht ausgäbe.
    Unreserved {
        reason: String,
    },
}

/// Prozesslokaler, geteilter Halt der Job-Lease, solange zugelassene
/// Werkzeugaufrufe laufen (Lease-Zaun, Review P1 4394111171).
///
/// # Description
/// Hält den Guard aus `JobStore::hold_live_lease`: die Lease ist beim Nehmen
/// um eine volle TTL erneuert, und der Guard hält die Job-Sperre — dieselbe
/// Sperre, die Claim, Renew, `record_usage`, Reclaim und der Ablauf-Scan
/// nehmen. Solange der Halt lebt, kann niemand die Lease ersetzen: ein
/// Reclaim wird hinter den Seiteneffekt des Werkzeugs serialisiert. Nach der
/// Wanduhr läuft die Lease trotzdem ab (`JobLeaseGuard::deadline`); was unter
/// dem Halt noch geschrieben wird, prüft vorher [`Self::live`].
///
/// [`LedgerToolMeter`] legt ihn als `Arc` in jeden `harw_core::ToolCallPermit`;
/// der Ledger kennt ihn nur als `Weak`. Gleichzeitige Permits teilen sich einen
/// Halt, der letzte fallende gibt die Sperre frei (das Schließen der
/// Sperrdatei blockiert nicht).
///
/// # Concurrency
/// `Send + Sync`; wird nur gehalten, nie gesperrt.
#[derive(Debug)]
struct LeaseHold {
    guard: harw_session_store::job_store::JobLeaseGuard,
}

impl LeaseHold {
    // Ob die gehaltene Lease nach der Wanduhr noch gilt.
    fn live(&self) -> bool {
        self.guard.still_live().is_ok()
    }
}

// Wie ein lease-gebundener Schritt des Ledgers die Lease hält; unter
// `flush_gate` bestimmt.
#[derive(Clone)]
enum LeaseAccess {
    // Ein laufender Werkzeugaufruf hält die Lease ([`LeaseHold`]).
    Held(Arc<LeaseHold>),
    // Kein Halt: der Schritt nimmt die Job-Sperre kurz selbst.
    Free,
}

// Warum ein lease-gebundener Schritt nicht laufen durfte.
#[derive(Debug)]
enum LeaseRefusal {
    // Der Token ist nicht mehr die gültige Lease des Jobs (anderer Halter,
    // abgelaufen, Job terminal).
    Lost,
    // Die Lease ließ sich nicht halten (Speicherfehler, dauerhaft belegte
    // Sperre); der Text nennt den Grund.
    Unavailable(String),
}

// Lease-Verlust im Sinne des Ledgers: der Token ist nicht mehr die gültige
// Lease des Jobs.
fn is_lease_loss(error: &harw_session_store::SessionStoreError) -> bool {
    matches!(
        error,
        harw_session_store::SessionStoreError::LeaseTokenMismatch { .. }
            | harw_session_store::SessionStoreError::JobLeaseExpired { .. }
            | harw_session_store::SessionStoreError::JobAlreadyTerminal { .. }
    )
}

fn lease_refusal(error: &harw_session_store::SessionStoreError) -> LeaseRefusal {
    if is_lease_loss(error) {
        LeaseRefusal::Lost
    } else {
        LeaseRefusal::Unavailable(error.to_string())
    }
}

// Führt `operation` aus, während die Lease `token` nachweislich gilt und
// niemand sie ersetzen kann (Review P1 4394111166, P2 4394114795): unter dem
// laufenden Halt (`LeaseAccess::Held`) oder unter der kurz genommenen
// Job-Sperre (`JobStore::hold_live_lease`, wiederholt bei kurz belegter
// Sperre); in beiden Fällen unmittelbar davor nach der Wanduhr geprüft
// (`JobLeaseGuard::still_live`). Claim, Reclaim und Ablauf nehmen dieselbe
// Sperre: ein veralteter Schreiber wird abgewiesen, statt nach einem Reclaim die
// Reservierung der neuen Epoche zu überschreiben oder zu entfernen, und ein
// Reclaim wartet, bis ein laufender Schritt fertig ist. Blockierend.
fn under_live_lease<T>(
    store: &JobStore,
    token: &harw_job_runtime::LeaseToken,
    access: &LeaseAccess,
    operation: impl FnOnce() -> T,
) -> Result<T, LeaseRefusal> {
    match access {
        LeaseAccess::Held(hold) => {
            if hold.live() {
                Ok(operation())
            } else {
                Err(LeaseRefusal::Lost)
            }
        }
        LeaseAccess::Free => {
            let guard = store
                .hold_live_lease(token)
                .map_err(|error| lease_refusal(&error))?;
            guard.still_live().map_err(|error| lease_refusal(&error))?;
            let result = operation();
            drop(guard);
            Ok(result)
        }
    }
}

// Nimmt den Lease-Halt für `token` (`JobStore::hold_live_lease`: erneuert die
// Lease, hält die Job-Sperre und kennt den Ablauf). Blockierend.
fn acquire_lease_hold(
    store: &JobStore,
    token: &harw_job_runtime::LeaseToken,
) -> Result<LeaseHold, LeaseRefusal> {
    let guard = store
        .hold_live_lease(token)
        .map_err(|error| lease_refusal(&error))?;
    Ok(LeaseHold { guard })
}

// `JobStore::record_usage`, wiederholt bei kurzzeitig belegter Job-Sperre.
// Blockierend.
fn record_usage_retrying(
    store: &JobStore,
    token: &harw_job_runtime::LeaseToken,
    usage: &harw_job_runtime::BudgetUsage,
) -> Result<harw_job_runtime::BudgetUsage, harw_session_store::SessionStoreError> {
    let mut attempt = 0_u32;
    loop {
        match store.record_usage(&token.work_id, token, usage) {
            Err(harw_session_store::SessionStoreError::JobLockContended { .. })
                if attempt < USAGE_LOCK_RETRIES =>
            {
                attempt += 1;
                std::thread::sleep(USAGE_LOCK_RETRY_PAUSE * attempt);
            }
            other => return other,
        }
    }
}

// Schreibt `usage` fest; scheitert das aus einem anderen Grund als einem
// Lease-Verlust, wird der Verbrauch im selben (nicht abbrechbaren)
// Blocking-Aufruf als Marker abgelegt. `plan` sagt, was dabei mit der
// Rundenreservierung geschieht (vorher anheben bzw. nachher entfernen) und ob
// ein gebuchter Marker aufzuräumen ist; jeder Zugriff auf die Reservierung
// läuft unter der Lease (`under_live_lease`). Unter einem laufenden Halt
// (`access`) wird statt festzuschreiben gebucht (`book_under_hold`).
// Blockierend.
fn write_usage_or_mark(
    store: &JobStore,
    markers: &usage_marker::UsageMarkerStore,
    token: &harw_job_runtime::LeaseToken,
    usage: &harw_job_runtime::BudgetUsage,
    plan: FlushPlan,
    access: &LeaseAccess,
) -> UsageWrite {
    if plan.reservation == ReservationStep::Advance {
        let advanced =
            usage_marker::InFlightUsage::new(token.work_id.as_str(), token.epoch, usage.clone())
                .with_unproven_spend(plan.unproven_spend);
        match under_live_lease(store, token, access, || markers.write_in_flight(&advanced)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return UsageWrite::Unreserved {
                    reason: format!("the in-flight reservation could not be advanced: {error}"),
                };
            }
            Err(LeaseRefusal::Lost) => return UsageWrite::LeaseLost,
            Err(LeaseRefusal::Unavailable(reason)) => {
                return UsageWrite::Unreserved {
                    reason: format!(
                        "the job lease could not be held to advance the in-flight reservation: {reason}"
                    ),
                };
            }
        }
    }
    if let LeaseAccess::Held(hold) = access {
        return book_under_hold(markers, token, usage, hold);
    }
    match record_usage_retrying(store, token, usage) {
        Ok(stored) => {
            let (cleared, unbooked) = clean_up_after_record(store, markers, token, &stored, plan);
            UsageWrite::Recorded { cleared, unbooked }
        }
        Err(error) if is_lease_loss(&error) => UsageWrite::LeaseLost,
        Err(error) => {
            let reason = format!("record_usage failed: {error}");
            // Ohne Job-Sperre: der Marker entsteht gerade, wenn der Job-Store
            // nicht beschreibbar ist; er wird nur feldweise vereinigt.
            let marker = usage_marker::UnresolvedUsage::new(
                token.work_id.as_str(),
                token.epoch,
                usage.clone(),
                &reason,
            );
            UsageWrite::Failed {
                reason,
                marker: markers.write(&marker),
            }
        }
    }
}

// Bucht `usage` unter dem laufenden Lease-Halt `hold` als Marker (siehe
// `UsageWrite::Booked`). Die Lease kann niemand ersetzen, solange der Halt
// lebt; abgelaufen sein kann sie trotzdem. Blockierend.
fn book_under_hold(
    markers: &usage_marker::UsageMarkerStore,
    token: &harw_job_runtime::LeaseToken,
    usage: &harw_job_runtime::BudgetUsage,
    hold: &LeaseHold,
) -> UsageWrite {
    if !hold.live() {
        return UsageWrite::LeaseLost;
    }
    let booking = usage_marker::UnresolvedUsage::new(
        token.work_id.as_str(),
        token.epoch,
        usage.clone(),
        USAGE_BOOKED_UNDER_HOLD_REASON,
    );
    match markers.write(&booking) {
        Ok(()) => UsageWrite::Booked,
        Err(error) => UsageWrite::Failed {
            reason: format!("usage could not be booked under the held job lease: {error}"),
            marker: Err(error),
        },
    }
}

// Nach erfolgreichem Festschreiben von `stored`: entfernt unter der Lease die
// Rundenreservierung (`ReservationStep::Clear`) und einen gebuchten Marker,
// den `stored` abdeckt. Liefert `(cleared, unbooked)`. Ein Fehler ist nur eine
// Warnung: Reservierung bzw. Marker liegen dann unter dem festgeschriebenen
// Stand, der nächste Flush oder Claim räumt sie auf. Blockierend.
fn clean_up_after_record(
    store: &JobStore,
    markers: &usage_marker::UsageMarkerStore,
    token: &harw_job_runtime::LeaseToken,
    stored: &harw_job_runtime::BudgetUsage,
    plan: FlushPlan,
) -> (bool, bool) {
    let clear = plan.reservation == ReservationStep::Clear;
    if !clear && !plan.booking_marked {
        return (false, false);
    }
    let cleaned = under_live_lease(store, token, &LeaseAccess::Free, || {
        let cleared = clear && clear_reservation(store, markers, token);
        let unbooked = plan.booking_marked && remove_booking(store, markers, token, stored);
        (cleared, unbooked)
    });
    match cleaned {
        Ok(cleaned) => cleaned,
        Err(refusal) => {
            let refusal = withhold_part(store, format!("{refusal:?}"));
            tracing::warn!(
                work_id = %token.work_id.as_str(),
                refusal = %refusal,
                "usage recorded, but the job lease could not be held to clean up the reservation"
            );
            (false, false)
        }
    }
}

// Entfernt die Rundenreservierung nach erfolgreichem Festschreiben; der
// Aufrufer hält die Lease. Ein Fehler ist nur eine Warnung: die
// festgeschriebene Usage liegt dann über dem reservierten Stand, der nächste
// Claim erkennt die Reservierung als verbucht und entfernt sie selbst.
// Blockierend.
fn clear_reservation(
    store: &JobStore,
    markers: &usage_marker::UsageMarkerStore,
    token: &harw_job_runtime::LeaseToken,
) -> bool {
    match markers.remove_in_flight(token.work_id.as_str(), token.epoch) {
        Ok(()) => true,
        Err(error) => {
            let error = withhold_part(store, error);
            tracing::warn!(
                work_id = %token.work_id.as_str(),
                error = %error,
                "in-flight usage reservation could not be removed after recording"
            );
            false
        }
    }
}

// Entfernt einen unter gehaltener Lease gebuchten Marker, sobald `stored` ihn
// abdeckt; der Aufrufer hält die Lease. `true`, wenn keiner mehr liegt.
// Blockierend.
fn remove_booking(
    store: &JobStore,
    markers: &usage_marker::UsageMarkerStore,
    token: &harw_job_runtime::LeaseToken,
    stored: &harw_job_runtime::BudgetUsage,
) -> bool {
    match markers.remove_if_covered(token.work_id.as_str(), stored) {
        Ok(None) => true,
        Ok(Some(_uncovered)) => false,
        Err(error) => {
            let error = withhold_part(store, error);
            tracing::warn!(
                work_id = %token.work_id.as_str(),
                error = %error,
                "booked usage marker could not be removed after recording"
            );
            false
        }
    }
}

// Grund eines `Failed`-Ausgangs wegen nicht verbuchter Usage; wie jeder
// Ausgangsgrund auf die erste Zeile und `MAX_REASON_BYTES` begrenzt. Ein Detail
// aus dem Speicher von `store` wird vor dem Kürzen auf den Namen eines Teils
// geprüft.
fn unresolved_usage_reason(store: &JobStore, detail: &str) -> String {
    let detail = withhold_part(store, detail);
    sanitize_failure(&format!("{USAGE_UNRESOLVED_PREFIX}{detail}"))
}

/// Verrechnet einen offenen Usage-Marker mit einem frisch geclaimten Job und
/// prüft die Rundenreservierung eines früheren Versuchs.
///
/// # Description
/// Muss vor jeder Budget-Ableitung und jeder Modell-Runde eines Claims laufen
/// (Review P1 zu #151). Ohne Marker ist die Ausgangs-Usage `claim.job.usage`.
/// Mit Marker wird das Feld-Maximum aus Marker und gespeicherter Usage unter
/// `claim.token` lease-gesichert festgeschrieben und erst danach der Marker
/// entfernt, soweit der festgeschriebene Stand ihn abdeckt; ein seither
/// gewachsener Marker bleibt liegen und geht in die gelieferte Usage ein. Ein
/// verbliebener Marker wird beim nächsten Claim unschädlich erneut verrechnet.
///
/// Danach die Rundenreservierung (Review B2 zu #151, siehe Moduldoku "Usage
/// accounting"): stammt sie aus einer älteren Epoche als `claim.token`, gilt
/// ihre Runde nur als verbucht, wenn sie keinen unbewiesenen Verbrauch trägt
/// (`usage_marker::InFlightUsage::unproven_spend`) und die verrechnete Usage
/// in Tokens oder Werkzeugaufrufen echt über dem reservierten Stand liegt —
/// dann wird sie entfernt. Sonst ist der Verbrauch der Runde unbewiesen
/// (Festschreiben und Marker sind gescheitert, oder die Runde endete nach dem
/// Aufruf des Providers ohne verbuchte Usage), und der Claim scheitert
/// (konservativ: kein Reclaim mit unbewiesenem Budget). Eine Reservierung
/// derselben oder einer jüngeren Epoche gehört nicht zu einem früheren
/// Versuch und bleibt unberührt.
///
/// Reihenfolge zur Lease (Review P1 4394111166, P2 4394114795): die Claim-API
/// lässt keinen Code unter ihrer Sperre laufen; `JobStore::claim` hat die
/// Job-Sperre wieder freigegeben, wenn die Verrechnung beginnt. Sie läuft
/// deshalb unmittelbar danach unter derselben Sperrdisziplin: das
/// Festschreiben des Markers nimmt die Sperre über `record_usage`, Prüfen und
/// Entfernen von Marker und Reservierung laufen unter
/// `JobStore::hold_live_lease(&claim.token)`. Ein Schreiber einer älteren
/// Epoche nimmt für jeden Zugriff auf die Reservierung dieselbe Sperre unter
/// seinem eigenen Token: Er war entweder vor dem Claim fertig (der Claim
/// wartet auf die Sperre) oder wird danach abgewiesen, weil seine Lease nicht
/// mehr gilt. Er kann deshalb weder seit dem Claim eine Reservierung anlegen
/// noch die dieser Verrechnung oder des neuen Versuchs überschreiben oder
/// entfernen.
///
/// # Returns
/// Die Usage, von der der Claim auszugehen hat.
///
/// # Errors
/// `usage accounting unresolved: …`, wenn Marker oder Reservierung nicht
/// lesbar sind, der Marker sich nicht festschreiben lässt, die Lease des
/// Claims sich für das Aufräumen nicht halten lässt oder die Runde einer
/// Reservierung nicht als verbucht bewiesen ist. Der Aufrufer beendet den Job
/// dann als `Failed` (endgültig, also ohne automatischen Reclaim) und ruft
/// kein Modell auf.
///
/// # Concurrency
/// Blockierend (Dateizugriff, Job-Sperre); aus `async`-Code über
/// [`settle_claim_usage`] aufrufen.
pub(super) fn settle_unresolved_usage(
    store: &JobStore,
    claim: &JobClaim,
) -> Result<harw_job_runtime::BudgetUsage, String> {
    let markers = usage_marker::UsageMarkerStore::in_job_root(store.root());
    let work_id = claim.job.id.as_str();
    let marked = markers
        .read(work_id)
        .map_err(|detail| unresolved_usage_reason(store, &detail))?;
    let settled = match &marked {
        Some(marker) => {
            let merged = usage_marker::UsageMarkerStore::merged(&marker.usage, &claim.job.usage);
            record_usage_retrying(store, &claim.token, &merged).map_err(|error| {
                unresolved_usage_reason(
                    store,
                    &format!("the unresolved usage could not be recorded: {error}"),
                )
            })?
        }
        None => claim.job.usage.clone(),
    };
    // Ohne Marker und ohne Reservierung ist nichts zu prüfen oder zu
    // entfernen; seit dem Claim legt kein älterer Schreiber mehr eine an.
    let reserved = markers
        .read_in_flight(work_id)
        .map_err(|detail| unresolved_usage_reason(store, &detail))?
        .is_some();
    if marked.is_none() && !reserved {
        return Ok(settled);
    }
    let held = under_live_lease(store, &claim.token, &LeaseAccess::Free, || {
        let settled = if marked.is_some() {
            fold_remaining_marker(store, &markers, work_id, settled)
        } else {
            settled
        };
        settle_in_flight_reservation(store, &markers, claim, &settled).map(|()| settled)
    });
    match held {
        Ok(result) => result,
        Err(LeaseRefusal::Lost) => Err(unresolved_usage_reason(
            store,
            "the job lease was lost during the settlement",
        )),
        Err(LeaseRefusal::Unavailable(reason)) => Err(unresolved_usage_reason(
            store,
            &format!("the job lease could not be held for the settlement: {reason}"),
        )),
    }
}

/// Bewiesener Token-Stand eines Jobs über alle Versuche, nur lesend.
///
/// # Returns
/// `None`, wenn Job, Marker oder Rundenreservierung nicht lesbar sind oder
/// eine Runde nie verbucht wurde: unbekannt ist nicht null. Der Marker wird
/// vor dem Job gelesen, weil er erst nach dessen Festschreiben verschwindet.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn measured_tokens(store: &JobStore, work: &WorkId) -> Option<u64> {
    let markers = usage_marker::UsageMarkerStore::in_job_root(store.root());
    let marked = markers.read(work.as_str()).ok()?;
    let reserved = markers.read_in_flight(work.as_str()).ok()?;
    let stored = store.get(work).ok()?.job.usage;
    let usage = match marked {
        Some(marker) => usage_marker::UsageMarkerStore::merged(&marker.usage, &stored),
        None => stored,
    };
    if reserved.is_some_and(|round| !round.superseded_by(&usage)) {
        return None;
    }
    Some(usage.tokens)
}

// Entfernt den eben verrechneten Marker, soweit `settled` ihn abdeckt; ein
// seither (ohne Job-Sperre) gewachsener Marker bleibt liegen und geht in den
// gelieferten Stand ein. Der Aufrufer hält die Lease. Blockierend.
fn fold_remaining_marker(
    store: &JobStore,
    markers: &usage_marker::UsageMarkerStore,
    work_id: &str,
    settled: harw_job_runtime::BudgetUsage,
) -> harw_job_runtime::BudgetUsage {
    match markers.remove_if_covered(work_id, &settled) {
        Ok(None) => settled,
        Ok(Some(remaining)) => {
            tracing::warn!(work_id = %work_id, "usage marker grew during the settlement; it stays and is counted");
            usage_marker::UsageMarkerStore::merged(&remaining, &settled)
        }
        Err(error) => {
            let error = withhold_part(store, error);
            tracing::warn!(work_id = %work_id, error = %error, "settled usage marker could not be removed");
            settled
        }
    }
}

// Prüft die Rundenreservierung eines früheren Versuchs gegen die verrechnete
// Usage `settled` (siehe `settle_unresolved_usage`); der Aufrufer hält die
// Lease des Claims. Blockierend.
fn settle_in_flight_reservation(
    store: &JobStore,
    markers: &usage_marker::UsageMarkerStore,
    claim: &JobClaim,
    settled: &harw_job_runtime::BudgetUsage,
) -> Result<(), String> {
    let work_id = claim.job.id.as_str();
    let reservation = match markers.read_in_flight(work_id) {
        Ok(Some(reservation)) => reservation,
        Ok(None) => return Ok(()),
        Err(detail) => return Err(unresolved_usage_reason(store, &detail)),
    };
    if reservation.epoch >= claim.token.epoch {
        return Ok(());
    }
    if !reservation.superseded_by(settled) {
        tracing::error!(
            work_id = %work_id,
            reservation_epoch = reservation.epoch,
            claim_epoch = claim.token.epoch,
            unproven_spend = reservation.unproven_spend,
            "in-flight model round of an earlier attempt was never recorded; refusing the reclaim"
        );
        let detail = if reservation.unproven_spend {
            format!(
                "an in-flight model round of epoch {} was dispatched but never accounted; refusing to reclaim with an unproven budget",
                reservation.epoch
            )
        } else {
            format!(
                "an in-flight model round started at epoch {} with {} tokens was never recorded; refusing to reclaim with an unproven budget",
                reservation.epoch, reservation.usage_before.tokens
            )
        };
        return Err(unresolved_usage_reason(store, &detail));
    }
    if let Err(error) = markers.remove_in_flight(work_id, reservation.epoch) {
        let error = withhold_part(store, error);
        tracing::warn!(work_id = %work_id, error = %error, "recorded in-flight usage reservation could not be removed");
    }
    Ok(())
}

/// Async-Hülle um [`settle_unresolved_usage`]: läuft auf einem Blocking-Thread
/// und trägt die verrechnete Usage in `claim.job.usage` ein, damit
/// Wanduhr-Fenster und Ledger des Claims davon ausgehen.
///
/// # Errors
/// Wie [`settle_unresolved_usage`]; auch ein abgestürzter Blocking-Task zählt
/// als nicht verrechnet.
pub(super) async fn settle_claim_usage(
    store: &Arc<JobStore>,
    claim: &mut JobClaim,
) -> Result<(), String> {
    let ledger = Arc::clone(store);
    let store = Arc::clone(store);
    let snapshot = claim.clone();
    let joined =
        tokio::task::spawn_blocking(move || settle_unresolved_usage(&store, &snapshot)).await;
    match joined {
        Ok(Ok(usage)) => {
            claim.job.usage = usage;
            Ok(())
        }
        Ok(Err(reason)) => Err(reason),
        Err(error) => Err(unresolved_usage_reason(
            &ledger,
            &format!("the settlement task failed: {error}"),
        )),
    }
}

impl PromptTokenLedger {
    // Nur noch Tests bauen einen flüchtigen Ledger; Produktionspfade nutzen
    // `persisted` (sonst schlägt `dead_code` an).
    #[cfg(test)]
    fn new(budget: harw_job_runtime::Budget, usage: harw_job_runtime::BudgetUsage) -> Arc<Self> {
        Self::build(budget, usage, None)
    }

    /// Ledger, der die Usage über [`Self::flush`] unter `token` in `store`
    /// schreibt.
    pub(super) fn persisted(
        budget: harw_job_runtime::Budget,
        usage: harw_job_runtime::BudgetUsage,
        store: Arc<JobStore>,
        token: harw_job_runtime::LeaseToken,
    ) -> Arc<Self> {
        let markers = usage_marker::UsageMarkerStore::in_job_root(store.root());
        Self::build(
            budget,
            usage,
            Some(UsageSink {
                store,
                token,
                markers,
            }),
        )
    }

    fn build(
        budget: harw_job_runtime::Budget,
        usage: harw_job_runtime::BudgetUsage,
        sink: Option<UsageSink>,
    ) -> Arc<Self> {
        let base_wall = usage.wall;
        Arc::new(Self {
            budget,
            state: Mutex::new(PromptTokenState {
                usage,
                exceeded: None,
                rounds_in_flight: 0,
                reservation_marked: false,
                unproven_spend: false,
                booking_marked: false,
            }),
            sink,
            started: std::time::Instant::now(),
            base_wall,
            flush_gate: tokio::sync::Mutex::new(()),
            lease_hold: Mutex::new(std::sync::Weak::new()),
        })
    }

    /// Aktuelle Usage: Tokens und Tool-Aufrufe aus dem Ledger, Wanduhr als
    /// Startwert plus verstrichene Zeit. Nie kleiner als der Startwert.
    pub(super) fn snapshot(&self) -> harw_job_runtime::BudgetUsage {
        let state = self.state();
        self.snapshot_of(&state)
    }

    // Wie `snapshot`, aus einem bereits gesperrten Zustand: `flush` braucht
    // Stand und offene Runden aus derselben Sperre.
    fn snapshot_of(&self, state: &PromptTokenState) -> harw_job_runtime::BudgetUsage {
        let mut usage = state.usage.clone();
        let elapsed =
            SignedDuration::try_from(self.started.elapsed()).unwrap_or(SignedDuration::MAX);
        let running = self.base_wall.saturating_add(elapsed);
        usage.wall = usage.wall.max(running).max(self.base_wall);
        usage
    }

    // Was der nächste Flush außer dem Festschreiben tun muss. Eine Runde mit
    // unbewiesenem Verbrauch bleibt offen: ihre Reservierung wird nur noch
    // angehoben, nie entfernt.
    fn flush_plan(state: &PromptTokenState) -> FlushPlan {
        let reservation = if !state.reservation_marked {
            ReservationStep::Untouched
        } else if state.rounds_in_flight > 0 || state.unproven_spend {
            ReservationStep::Advance
        } else {
            ReservationStep::Clear
        };
        FlushPlan {
            reservation,
            unproven_spend: state.unproven_spend,
            booking_marked: state.booking_marked,
        }
    }

    // Weak-Slot des Lease-Halts; ein vergifteter Mutex hält nur eine
    // Referenz.
    fn hold_slot(&self) -> std::sync::MutexGuard<'_, std::sync::Weak<LeaseHold>> {
        match self.lease_hold.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    // Ob gerade ein Werkzeugaufruf die Lease hält.
    fn lease_held(&self) -> bool {
        self.hold_slot().strong_count() > 0
    }

    // Unter `flush_gate`: der laufende Halt, falls ein Werkzeugaufruf die
    // Lease gerade hält. Ein neuer Halt entsteht nur unter dem Gate, ein
    // gelieferter lebt mindestens so lange wie der Schritt, der ihn nutzt.
    fn lease_access(&self) -> LeaseAccess {
        let hold = self.hold_slot().upgrade();
        match hold {
            Some(hold) => LeaseAccess::Held(hold),
            None => LeaseAccess::Free,
        }
    }

    /// Schreibt [`Self::snapshot`] unter dem Lease-Token in den Job-Store.
    ///
    /// # Description
    /// Ohne Sink ein No-op. In jedem Fehlerfall wird der Ledger geschlossen,
    /// damit keine weitere Modell-Runde auf nicht verbuchte Kosten läuft:
    /// - Verliert der Job seine Lease (Token passt nicht mehr, Lease
    ///   abgelaufen, Job bereits terminal), ist das [`UsageFlushError::LeaseLost`].
    /// - Jeder andere Speicherfehler (nach einigen Wiederholungen bei belegter
    ///   Job-Sperre) lässt den Verbrauch real, aber nicht im Job-Datensatz
    ///   zurück; ein Reclaim sähe dann ältere Zahlen. Er wird deshalb als
    ///   durabler Marker abgelegt (`usage_marker`), den der nächste Claim
    ///   zuerst verrechnet ([`settle_unresolved_usage`]), und als
    ///   [`UsageFlushError::NotRecorded`] gemeldet — auch wenn sich der Marker
    ///   nicht schreiben ließ (dann steht die Buchhaltung offen UND ohne
    ///   Marker, was auf Fehlerstufe protokolliert wird; die
    ///   Rundenreservierung sperrt dann den Reclaim, Review B2 zu #151).
    ///
    /// Die Rundenreservierung ([`Self::reserve_round`]) wird dabei nachgeführt,
    /// jeweils unter der Lease (Review P1 4394111166, P2 4394114795): sind
    /// Runden offen oder trägt der Ledger unbewiesenen Verbrauch, wird sie vor
    /// dem Festschreiben auf den festzuschreibenden Stand angehoben und trägt
    /// `unproven_spend` mit (scheitert das, wird bewusst nichts
    /// festgeschrieben, siehe [`UsageFlushError::NotRecorded`]); ist keine
    /// Runde offen, wird sie nach erfolgreichem Festschreiben entfernt.
    ///
    /// Hält gerade ein Werkzeugaufruf die Lease ([`LeaseHold`]), gehört die
    /// Job-Sperre diesem Prozess und `record_usage` käme nicht an sie heran:
    /// der Stand wird dann unter dem Halt als Marker gebucht (ein Reclaim
    /// verrechnet ihn zuerst) und erst vom nächsten Flush ohne Halt
    /// festgeschrieben, der den Marker danach entfernt.
    ///
    /// # Errors
    /// Siehe oben; der Aufrufer darf den Fehler nicht ignorieren, wenn er
    /// Arbeit auf Grundlage dieser Usage fortsetzen würde.
    pub(super) async fn flush(self: &Arc<Self>) -> Result<(), UsageFlushError> {
        let Some(sink) = &self.sink else {
            return Ok(());
        };
        let _gate = self.flush_gate.lock().await;
        let access = self.lease_access();
        self.flush_gated(sink, access).await
    }

    // Rumpf von `flush`: der Aufrufer hält `flush_gate` und hat `access`
    // darunter bestimmt.
    async fn flush_gated(
        &self,
        sink: &UsageSink,
        access: LeaseAccess,
    ) -> Result<(), UsageFlushError> {
        // Stand, offene Runden und Merkmale aus derselben Sperre: eine Runde
        // ist darin entweder noch offen oder schon verbucht, nie keines von
        // beiden.
        let (usage, plan) = {
            let state = self.state();
            (self.snapshot_of(&state), Self::flush_plan(&state))
        };
        let store = Arc::clone(&sink.store);
        let token = sink.token.clone();
        let markers = sink.markers.clone();
        let work_id = token.work_id.as_str().to_owned();
        let write_usage = usage.clone();
        let joined = tokio::task::spawn_blocking(move || {
            write_usage_or_mark(&store, &markers, &token, &write_usage, plan, &access)
        })
        .await;
        let write = match joined {
            Ok(write) => write,
            Err(error) if plan.reservation == ReservationStep::Advance => {
                // Offene Runden: kein Marker mit dem neuen Stand (er gäbe eine
                // offene Runde als verbucht aus); die liegende Reservierung
                // sperrt den Reclaim.
                UsageWrite::Unreserved {
                    reason: format!("usage flush task failed: {error}"),
                }
            }
            Err(error) => {
                // Der Blocking-Task selbst ist abgestürzt (Panik, Shutdown):
                // Marker in einem frischen Task nachholen.
                let reason = format!("usage flush task failed: {error}");
                let marker =
                    usage_marker::UnresolvedUsage::new(&work_id, sink.token.epoch, usage, &reason);
                let markers = sink.markers.clone();
                let written = tokio::task::spawn_blocking(move || markers.write(&marker)).await;
                let marker =
                    written.unwrap_or_else(|join| Err(format!("usage marker task failed: {join}")));
                UsageWrite::Failed { reason, marker }
            }
        };
        match write {
            UsageWrite::Recorded { cleared, unbooked } => {
                let mut state = self.state();
                if cleared {
                    state.reservation_marked = false;
                }
                if unbooked {
                    state.booking_marked = false;
                }
                Ok(())
            }
            UsageWrite::Booked => {
                self.state().booking_marked = true;
                Ok(())
            }
            UsageWrite::LeaseLost => {
                tracing::warn!(work_id = %work_id, "job lease lost while recording usage");
                self.close(USAGE_LEASE_LOST_REASON.to_owned());
                Err(UsageFlushError::LeaseLost)
            }
            UsageWrite::Failed { reason, marker } => {
                let reason = withhold_part(&sink.store, reason);
                let marker = marker.map_err(|error| withhold_part(&sink.store, error));
                let reason = match marker {
                    Ok(()) => {
                        tracing::error!(
                            work_id = %work_id,
                            reason = %reason,
                            "job usage could not be recorded; unresolved-usage marker written, no further model rounds"
                        );
                        reason
                    }
                    Err(marker_error) => {
                        tracing::error!(
                            work_id = %work_id,
                            reason = %reason,
                            marker_error = %marker_error,
                            "job usage could not be recorded and the unresolved-usage marker could not be written: accounting is unresolved AND unmarked"
                        );
                        format!("{reason}; marker not written: {marker_error}")
                    }
                };
                self.close(USAGE_UNRECORDED_REASON.to_owned());
                Err(UsageFlushError::NotRecorded(reason))
            }
            UsageWrite::Unreserved { reason } => {
                let reason = withhold_part(&sink.store, reason);
                tracing::error!(
                    work_id = %work_id,
                    reason = %reason,
                    "job usage left unrecorded: the in-flight reservation could not be advanced; it blocks any reclaim, no further model rounds"
                );
                self.close(USAGE_UNRECORDED_REASON.to_owned());
                Err(UsageFlushError::NotRecorded(reason))
            }
        }
    }

    // Für einen eben gebuchten Werkzeugaufruf (Review P1-b zu #151, P1
    // 4394111171): schreibt den Stand fest und liefert den Lease-Halt, den
    // der Permit bis zum Ende der Ausführung hält. Läuft schon ein Halt
    // (parallele Aufrufe einer Antwort, gleichzeitige Turns eines Ledgers),
    // wird unter ihm gebucht und er geteilt; sonst wird nach dem
    // Festschreiben ein neuer genommen. Beides unter dem Flush-Gate: kein
    // Schritt ohne Halt trifft so die Sperre, die dieser Prozess selbst hält.
    // Ohne Sink gibt es nichts zu halten (`None`). Jeder Fehler weist den
    // Aufruf ab (feste, pfadfreie Gründe: sie gehen an das Modell); ein
    // gebuchter, aber abgewiesener Aufruf bleibt gebucht (konservativ).
    async fn book_and_hold(&self) -> Result<Option<Arc<LeaseHold>>, String> {
        let Some(sink) = &self.sink else {
            return Ok(None);
        };
        let _gate = self.flush_gate.lock().await;
        let access = self.lease_access();
        self.flush_gated(sink, access.clone())
            .await
            .map_err(|error| match error {
                UsageFlushError::LeaseLost => USAGE_LEASE_LOST_REASON.to_owned(),
                UsageFlushError::NotRecorded(_) => USAGE_UNRECORDED_REASON.to_owned(),
            })?;
        if let LeaseAccess::Held(hold) = access {
            return Ok(Some(hold));
        }
        let store = Arc::clone(&sink.store);
        let token = sink.token.clone();
        let acquired =
            tokio::task::spawn_blocking(move || acquire_lease_hold(&store, &token)).await;
        let detail = match acquired {
            Ok(Ok(hold)) => {
                let hold = Arc::new(hold);
                *self.hold_slot() = Arc::downgrade(&hold);
                return Ok(Some(hold));
            }
            Ok(Err(LeaseRefusal::Lost)) => {
                tracing::warn!(
                    work_id = %sink.token.work_id.as_str(),
                    "tool call refused before it ran: the job lease was lost after booking"
                );
                self.close(USAGE_LEASE_LOST_REASON.to_owned());
                return Err(USAGE_LEASE_LOST_REASON.to_owned());
            }
            Ok(Err(LeaseRefusal::Unavailable(reason))) => reason,
            Err(join) => format!("lease hold task failed: {join}"),
        };
        let detail = withhold_part(&sink.store, detail);
        tracing::error!(
            work_id = %sink.token.work_id.as_str(),
            error = %detail,
            "tool call refused before it ran: the job lease could not be held"
        );
        self.close(USAGE_LEASE_HOLD_FAILED_REASON.to_owned());
        Err(USAGE_LEASE_HOLD_FAILED_REASON.to_owned())
    }

    /// Letzter Flush vor dem Festschreiben des Ausgangs durch den Runner.
    ///
    /// # Description
    /// Ließ sich die Usage nicht festschreiben ([`UsageFlushError::NotRecorded`]),
    /// ersetzt `Failed` den Ausgang: für nicht verbuchte Arbeit wird kein Erfolg
    /// gemeldet. Unverändert bleiben der Ausgang bei verlorener Lease (der
    /// Runner scheitert dann ohnehin am Lease-Zaun) und ein Abbruch durch den
    /// Supervisor (`Cancelled` behauptet keinen Erfolg; der Marker deckt die
    /// offene Usage ab).
    pub(super) async fn finish(self: &Arc<Self>, outcome: JobOutcome) -> JobOutcome {
        match self.flush().await {
            Ok(()) | Err(UsageFlushError::LeaseLost) => outcome,
            Err(error @ UsageFlushError::NotRecorded(_)) => {
                if matches!(outcome, JobOutcome::Cancelled { .. }) {
                    return outcome;
                }
                JobOutcome::Failed {
                    reason: sanitize_failure(&error.to_string()),
                }
            }
        }
    }

    /// Startet einen Task, der alle `every` die Usage persistiert; der
    /// Rückgabewert beendet ihn beim Verwerfen.
    pub(super) fn spawn_flusher(self: &Arc<Self>, every: std::time::Duration) -> UsageFlusher {
        let ledger = Arc::clone(self);
        UsageFlusher(tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                // Solange ein Werkzeugaufruf die Lease hält, käme nur die
                // Wanduhr hinzu, und sie ließe sich nur als Marker buchen:
                // dieser Takt entfällt, der nächste Flush ohne Halt holt sie
                // nach.
                if ledger.lease_held() {
                    continue;
                }
                // Fehler schließt `flush` selbst (Ledger geschlossen, Marker
                // geschrieben); der periodische Flush hat nichts weiter zu tun.
                let _ = ledger.flush().await;
            }
        }))
    }

    // Ein vergifteter Mutex hält nur Zählerstände; sie bleiben lesbar.
    fn state(&self) -> std::sync::MutexGuard<'_, PromptTokenState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    // Vor jeder Modell-Runde: ein geschlossener oder bereits voll ausgeschöpfter
    // Ledger lässt keinen weiteren Aufruf zu.
    fn admit_round(&self) -> Result<(), String> {
        let mut state = self.state();
        if let Some(reason) = &state.exceeded {
            return Err(reason.clone());
        }
        if let Some(limit) = self.budget.max_tokens
            && state.usage.tokens >= limit
        {
            let reason =
                format!("budget: token limit of {limit} is exhausted; no further model round");
            state.exceeded = Some(reason.clone());
            return Err(reason);
        }
        Ok(())
    }

    // Nach `admit_round`, BEVOR der Provider etwas ausgibt (Review B2 zu #151):
    // zählt die Runde als offen und legt mit Sink die durable Reservierung mit
    // dem Stand vor der Runde ab (`usage_marker::InFlightUsage`, mit dem
    // unbewiesenen Verbrauch früherer Runden). Geschrieben wird unter der
    // Lease (`under_live_lease`, Review P1 4394111166): ein Worker, dessen
    // Lease abgelaufen oder zurückgefordert ist, reserviert nicht und ruft den
    // Provider nicht auf; läuft die Lease erst danach ab, liegt die
    // Reservierung schon und sperrt den Reclaim. Lässt sie sich nicht
    // schreiben oder die Lease nicht halten, wird der Ledger geschlossen und
    // die Runde abgewiesen — ausgegeben wurde nichts. Unter dem Flush-Gate,
    // damit Reservierung und Festschreiben nie verschränkt auf die Platte
    // gehen.
    async fn reserve_round(&self) -> Result<RoundReservation<'_>, String> {
        let _gate = self.flush_gate.lock().await;
        let unproven_spend = {
            let mut state = self.state();
            if let Some(reason) = &state.exceeded {
                return Err(reason.clone());
            }
            state.rounds_in_flight = state.rounds_in_flight.saturating_add(1);
            // Ab hier kann eine Reservierung auf der Platte liegen — auch
            // wenn dieses Future verworfen wird und der Schreib-Task allein
            // zu Ende läuft.
            if self.sink.is_some() {
                state.reservation_marked = true;
            }
            state.unproven_spend
        };
        // Ab hier gibt jeder Rückweg vor dem Dispatch die Runde über `Drop`
        // wieder frei.
        let reservation = RoundReservation {
            ledger: self,
            phase: RoundPhase::Reserved,
        };
        let Some(sink) = &self.sink else {
            return Ok(reservation);
        };
        // Ein gleichzeitig verbuchter Stand kann nur größer sein: das hebt die
        // Schwelle, ab der ein Reclaim die Runde als verbucht ansieht.
        let usage_before = self.snapshot();
        let marker = usage_marker::InFlightUsage::new(
            sink.token.work_id.as_str(),
            sink.token.epoch,
            usage_before,
        )
        .with_unproven_spend(unproven_spend);
        let access = self.lease_access();
        let store = Arc::clone(&sink.store);
        let token = sink.token.clone();
        let markers = sink.markers.clone();
        let written = tokio::task::spawn_blocking(move || {
            under_live_lease(&store, &token, &access, || markers.write_in_flight(&marker))
        })
        .await;
        let detail = match written {
            Ok(Ok(Ok(()))) => return Ok(reservation),
            Ok(Err(LeaseRefusal::Lost)) => {
                tracing::warn!(
                    work_id = %sink.token.work_id.as_str(),
                    "model round refused before any spend: the job lease is lost"
                );
                self.close(USAGE_LEASE_LOST_REASON.to_owned());
                return Err(USAGE_LEASE_LOST_REASON.to_owned());
            }
            Ok(Err(LeaseRefusal::Unavailable(reason))) => {
                format!("the job lease could not be held: {reason}")
            }
            Ok(Ok(Err(error))) => error,
            Err(join) => format!("usage reservation task failed: {join}"),
        };
        let detail = withhold_part(&sink.store, detail);
        tracing::error!(
            work_id = %sink.token.work_id.as_str(),
            error = %detail,
            "model round could not be reserved durably; refused before any spend"
        );
        self.close(USAGE_RESERVATION_FAILED_REASON.to_owned());
        Err(USAGE_RESERVATION_FAILED_REASON.to_owned())
    }

    // Vor jedem Werkzeugaufruf (Review P1-b zu #151): bucht genau einen
    // Aufruf gegen `max_tool_calls`. Ein geschlossener Ledger lässt keinen zu;
    // ein erschöpftes Budget schließt ihn.
    fn charge_tool_call(&self) -> Result<(), String> {
        let mut state = self.state();
        if let Some(reason) = &state.exceeded {
            return Err(reason.clone());
        }
        match self.budget.charge_tool_call(&mut state.usage) {
            Ok(()) => Ok(()),
            Err(error) => {
                let reason = match error {
                    harw_job_runtime::JobRuntimeError::BudgetExceeded { limit, .. } => format!(
                        "budget: tool-call limit of {limit} is exhausted; no further tool call"
                    ),
                    other => format!("budget: {other}"),
                };
                state.exceeded = Some(reason.clone());
                Err(reason)
            }
        }
    }

    // Nach jeder Modell-Runde: verbucht die gemeldete Usage.
    fn charge_round(&self, usage: &harw_types::TokenUsage) -> Result<(), String> {
        let mut state = self.state();
        if let Some(reason) = &state.exceeded {
            return Err(reason.clone());
        }
        match self.budget.charge_tokens(&mut state.usage, usage.total()) {
            Ok(()) => Ok(()),
            Err(error) => {
                let reason = format!("budget: {error}");
                state.exceeded = Some(reason.clone());
                Err(reason)
            }
        }
    }

    // Schließt den Ledger (z. B. nach Ablauf der Wanduhr); ein bereits
    // gesetzter Grund bleibt erhalten.
    fn close(&self, reason: String) {
        let mut state = self.state();
        if state.exceeded.is_none() {
            state.exceeded = Some(reason);
        }
    }

    fn exceeded(&self) -> Option<String> {
        self.state().exceeded.clone()
    }
}

/// Eine reservierte, noch nicht verbuchte Modell-Runde
/// ([`PromptTokenLedger::reserve_round`]).
///
/// # Description
/// Vor dem Aufruf des Providers gibt das Verwerfen die Runde frei: es wurde
/// nichts ausgegeben. Ab [`Self::dispatched`] beweist kein Fehler, Timeout
/// oder Abbruch mehr, dass nichts ausgegeben wurde (Review P1 4394111159,
/// 4394114784: ein Stream kann Teile geliefert haben, bevor er abriss). Wird
/// die Reservierung danach ohne [`Self::settle`] verworfen, bleibt die Runde
/// für den Rest des Ledgers offen, und der Ledger merkt sich unbewiesenen
/// Verbrauch (`PromptTokenState::unproven_spend`), den jeder weitere Flush in
/// die durable Reservierung schreibt; dieser Ledger entfernt sie nie mehr,
/// und sie sperrt jeden Reclaim. [`Self::settle`] schließt die Runde erst
/// nach dem Verbuchen ihrer Usage; die durable Reservierung fällt danach erst
/// mit einem Flush, der diesen Stand festgeschrieben hat. Eine Runde, deren
/// gemeldete Usage der Ledger nicht verbuchen durfte, bleibt ebenso offen
/// ([`Self::keep_unaccounted`]).
struct RoundReservation<'a> {
    ledger: &'a PromptTokenLedger,
    phase: RoundPhase,
}

// Lebenslauf einer [`RoundReservation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundPhase {
    // Reserviert, der Provider ist noch nicht aufgerufen.
    Reserved,
    // Der Provider ist aufgerufen: Verbrauch ist möglich.
    Dispatched,
    // Verbucht oder dauerhaft offen gelassen; das Verwerfen tut nichts mehr.
    Done,
}

impl RoundReservation<'_> {
    // Unmittelbar vor dem Aufruf des Providers.
    fn dispatched(&mut self) {
        if self.phase == RoundPhase::Reserved {
            self.phase = RoundPhase::Dispatched;
        }
    }

    // Die gemeldete Usage ist verbucht: die Runde ist nicht mehr offen. Ein
    // gleichzeitiger Flush sieht sie so entweder offen oder verbucht, nie
    // keines von beiden.
    fn settle(mut self) {
        self.phase = RoundPhase::Done;
        let mut state = self.ledger.state();
        state.rounds_in_flight = state.rounds_in_flight.saturating_sub(1);
    }

    // Die Runde hat Usage gemeldet, die der Ledger nicht verbuchen durfte
    // (Budget überschritten oder Ledger inzwischen geschlossen): ihr Verbrauch
    // ist real, aber nicht verbucht. Sie bleibt deshalb offen und gilt als
    // unbewiesen; ihre Reservierung wird von diesem Ledger nie entfernt und
    // sperrt jeden Reclaim (fail closed).
    fn keep_unaccounted(mut self) {
        self.phase = RoundPhase::Done;
        self.ledger.state().unproven_spend = true;
    }
}

impl Drop for RoundReservation<'_> {
    fn drop(&mut self) {
        match self.phase {
            RoundPhase::Reserved => {
                let mut state = self.ledger.state();
                state.rounds_in_flight = state.rounds_in_flight.saturating_sub(1);
            }
            // Nach dem Dispatch ohne verbuchte Usage verworfen (Fehler des
            // Providers, Timeout, Abbruch): die Runde bleibt offen.
            RoundPhase::Dispatched => self.ledger.state().unproven_spend = true,
            RoundPhase::Done => {}
        }
    }
}

/// Bucht jeden Werkzeugaufruf eines Job-Turns im [`PromptTokenLedger`],
/// schreibt ihn unter der aktuellen Lease fest, BEVOR das Werkzeug läuft
/// (Review P1-b zu #151), und hält die Lease bis zum Ende der Ausführung
/// (Lease-Zaun, Review P1 4394111171).
///
/// # Description
/// Registriert über `TurnControl::with_tool_call_meter` am Turn jedes
/// Job-Pfads mit Ledger ([`ledger_tool_meter`]). Zugelassen wird nur, was
/// gebucht ([`PromptTokenLedger::charge_tool_call`]) UND festgeschrieben
/// ([`PromptTokenLedger::book_and_hold`]) ist; jeder Fehler weist den Aufruf
/// ab (fail closed): erschöpftes Budget, geschlossener Ledger, verlorene
/// Lease (ein Worker mit veralteter Epoche führt kein Werkzeug mehr aus),
/// eine nicht haltbare Lease oder ein Speicherfehler (dann hat der Flush den
/// Ledger geschlossen und den Marker geschrieben). Eine Rundenreservierung
/// wie bei Modell-Runden braucht es nicht: der Aufruf ist festgeschrieben,
/// bevor irgendetwas davon geschieht.
///
/// Der zurückgegebene `harw_core::ToolCallPermit` hält einen [`LeaseHold`] —
/// die Job-Sperre, die auch jeder Reclaim braucht. Der Dispatcher lässt den
/// Permit erst fallen, wenn die Ausführung des Aufrufs zurückgekehrt ist.
/// Der ToolExecutionContext teilt dessen Guard; Blocking-Executoren müssen
/// ihn bis zum Ende ihrer tatsächlichen Arbeit halten, auch nach Abbruch des
/// wartenden Futures. Die lokalen FS-Executoren erfüllen diesen Vertrag.
/// Ein Reclaim wird dadurch hinter den gehaltenen Seiteneffekt serialisiert
/// und findet danach eine Lease, die
/// dem alten Worker nicht mehr gehört (sein nächster Flush scheitert
/// geschlossen). Gleichzeitige Permits (parallele Aufrufe einer Antwort)
/// teilen sich einen Halt. Das ist kein Quieszenznachweis: externe Prozesse,
/// entfernte Tools und fremde Executoren brauchen eigene Abschlussverträge.
///
/// Heartbeat: Der Halt erneuert die Lease beim Nehmen um eine volle TTL
/// (`JobStore::hold_live_lease`). Solange er lebt, scheitert das Renew des
/// Runners an der belegten Sperre; `harw_core::DurableJobRunner` behandelt
/// das als vorübergehend und versucht es in kurzen Abständen erneut, bis die
/// Lease nach seiner eigenen Rechnung abgelaufen ist. Ein Werkzeugaufruf
/// (oder eine Kette sich überlappender Aufrufe), der länger hält als die
/// verbleibende Lease, beendet den Job deshalb: der Runner meldet den
/// Lease-Verlust und bricht ab, und der nächste Flush des Ledgers scheitert
/// am Lease-Zaun, statt einen veralteten Worker weiterlaufen zu lassen.
/// Bereits gestartete Blocking-Arbeit wird durch diesen Abbruch nicht gestoppt:
/// ihre Context-Kopie hält den Reclaim-Zaun bis zum tatsächlichen Ende weiter,
/// ohne die TTL zu erneuern. Der Halt ist weder Completion noch Retirement.
///
/// # Concurrency
/// `Send + Sync`: nur ein `Arc`; der Turn-Loop ruft den Meter nacheinander,
/// gleichzeitige Turns eines Ledgers serialisiert dessen Flush-Gate.
struct LedgerToolMeter {
    ledger: Arc<PromptTokenLedger>,
}

impl harw_core::ToolCallMeter for LedgerToolMeter {
    fn admit_tool_call<'a>(&'a self, _tool: &'a str) -> harw_core::ToolCallAdmissionFuture<'a> {
        Box::pin(async move {
            self.ledger.charge_tool_call()?;
            let permit = match self.ledger.book_and_hold().await? {
                Some(hold) => harw_core::ToolCallPermit::guarded(Box::new(hold)),
                None => harw_core::ToolCallPermit::unguarded(),
            };
            Ok::<harw_core::ToolCallPermit, String>(permit)
        })
    }
}

// Der `ToolCallMeter` für den `TurnControl` eines Job-Turns über `ledger`.
fn ledger_tool_meter(ledger: &Arc<PromptTokenLedger>) -> Arc<dyn harw_core::ToolCallMeter> {
    Arc::new(LedgerToolMeter {
        ledger: Arc::clone(ledger),
    })
}

/// Ein [`ModelProvider`], der jede Runde gegen einen [`PromptTokenLedger`]
/// prüft und verbucht.
///
/// # Description
/// Vor der Runde wird zugelassen oder abgewiesen, ohne den inneren Provider zu
/// berühren, und die Runde unter der Lease durabel reserviert
/// ([`PromptTokenLedger::reserve_round`]; scheitert das, wird der innere
/// Provider nicht aufgerufen); nach der Runde wird die Usage verbucht und
/// festgeschrieben. Überschreitet sie das Budget oder lässt sie sich nicht
/// festschreiben, endet der Turn mit einem Modellfehler (die Antwort der Runde
/// wird nicht weitergereicht), damit weder Tool-Runden noch weitere
/// Modellaufrufe folgen. `execute_prompt_claim` ersetzt diesen Fehler durch
/// den Schließgrund des Ledgers (`budget:`, `lease:` oder `usage:`). Endet die
/// Runde nach dem Aufruf des inneren Providers ohne verbuchte Usage (Fehler,
/// Timeout, Abbruch), bleibt sie reserviert und gilt als unbewiesen (siehe
/// [`RoundReservation`]).
///
/// # Concurrency
/// `Send + Sync`: nur `Arc`s.
struct BudgetedModelProvider {
    inner: Arc<dyn ModelProvider>,
    ledger: Arc<PromptTokenLedger>,
}

impl ModelProvider for BudgetedModelProvider {
    fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            self.ledger
                .admit_round()
                .map_err(harw_core::ModelError::RequestFailed)?;
            // Durable Reservierung unter der Lease, bevor der Provider etwas
            // ausgibt (Review B2 zu #151, P1 4394111166); ein Fehler bis
            // hierher gibt sie über `Drop` frei.
            let mut reservation = self
                .ledger
                .reserve_round()
                .await
                .map_err(harw_core::ModelError::RequestFailed)?;
            // Reservation may have waited for a lease. Reject a stale projection
            // while dropping the reservation still releases the unspent budget.
            harw_core::model::check_model_context_freshness()?;
            if request
                .cancel
                .as_ref()
                .is_some_and(harw_core::cancel::CancelToken::is_cancelled)
            {
                return Err(harw_core::ModelError::Cancelled);
            }
            // Ab dem Aufruf beweist kein Fehler und kein Abbruch mehr, dass
            // nichts ausgegeben wurde (Review P1 4394111159): wird dieses
            // Future ab jetzt verworfen (Timeout, Abbruch), bleibt die Runde
            // über `Drop` reserviert.
            reservation.dispatched();
            let response = match self.inner.respond(request).await {
                Ok(response) => response,
                Err(error) => {
                    drop(reservation);
                    // Den unbewiesenen Verbrauch sofort durabel machen (die
                    // angehobene Reservierung trägt ihn). Scheitert das,
                    // schließt `flush` den Ledger; die liegende Reservierung
                    // sperrt den Reclaim auch so.
                    if let Err(flush_error) = self.ledger.flush().await {
                        tracing::warn!(
                            error = %flush_error,
                            "unproven model round could not be marked durably after a provider error"
                        );
                    }
                    return Err(error);
                }
            };
            match self.ledger.charge_round(&response.usage) {
                // Erst nach dem Verbuchen abschließen: ein gleichzeitiger
                // Flush sieht die Runde so entweder offen oder verbucht, nie
                // keines von beiden.
                Ok(()) => reservation.settle(),
                Err(reason) => {
                    reservation.keep_unaccounted();
                    return Err(harw_core::ModelError::RequestFailed(reason));
                }
            }
            // Lässt sich die Usage dieser Runde nicht festschreiben, wird ihre
            // Antwort nicht weitergereicht: nicht verbuchte Arbeit schreitet
            // nicht fort (fail closed; `flush` hat den Ledger geschlossen).
            // Die durable Reservierung fällt erst mit einem Flush, der den
            // verbuchten Stand festgeschrieben hat.
            self.ledger
                .flush()
                .await
                .map_err(|error| harw_core::ModelError::RequestFailed(error.to_string()))?;
            Ok::<harw_core::ModelResponse, harw_core::ModelError>(response)
        })
    }

    /// Reicht die gepinnte Modell-ID des umhüllten Providers durch.
    ///
    /// # Description
    /// Das Budget begrenzt nur die Runden, nicht das angesprochene Modell;
    /// ein Pin des inneren Providers darf hinter der Hülle nicht verloren
    /// gehen.
    ///
    /// # Returns
    /// `self.inner.pinned_model_id()`.
    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }

    /// Reicht die gepinnte Provider-ID des umhüllten Providers durch.
    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }

    /// Reicht die Wartezeit des umhüllten Providers durch.
    ///
    /// # Description
    /// Das Rundenbudget kennt keine Anbieter-Limits; ohne Weiterreichen
    /// würde die Hülle die Drosselung des inneren Providers verschlucken.
    ///
    /// # Returns
    /// `self.inner.pacing_wait()`.
    fn pacing_wait(&self) -> Option<std::time::Duration> {
        self.inner.pacing_wait()
    }
}

// Operator id used to build a plan-node job's own trust principal (R7).
// `PlanNodeServices::actor()` is a mutation *label* recorded on plan changes
// (see its doc comment), never a trust identity, so it must not become the
// job's `Principal::id`. The trust identity instead comes from the job's own
// `JobClaim::scope` — exactly as a prompt job's identity comes from its scope
// (`check_prompt_claim_scope`). A plan node is admitted internally by
// `harw_plan_bridge::PlanJobBridge::admit_ready_nodes`, not by an
// authenticated MCP operator, so its scope carries no meaningful submitter in
// practice: the fixed literal names that plainly instead of smuggling a
// mutation label into an identity field.
fn plan_node_submitter_id(claim: &JobClaim) -> String {
    match claim.scope.submitter() {
        harw_types::ApprovalActor::Operator { id } if is_scope_identifier(id) => id.to_owned(),
        harw_types::ApprovalActor::Operator { .. }
        | harw_types::ApprovalActor::ChannelPeer { .. } => "plan-controller".to_owned(),
    }
}

// The plan-node path: typed payload, contract-derived permissions, role-derived
// registry profile (both applied as a `RuntimeNarrowing` of
// `EntryKind::JobPlanNode`), and a mandatory report back into the plan.
//
// Budget (Review P1-b zu #151): wie die übrigen Job-Arten läuft der Turn über
// einen persistierten `PromptTokenLedger` — offene Usage eines früheren
// Versuchs wird zuerst verrechnet (`settle_claim_usage`), jede Modell-Runde
// reserviert und verbucht (`BudgetedModelProvider`), jeder Werkzeugaufruf vor
// seiner Ausführung gebucht und festgeschrieben (`LedgerToolMeter`), und
// `PromptTokenLedger::finish` schreibt den letzten Stand fest, bevor der
// Ausgang an den Plan geht. Grenzen sind die des Jobs (`claim.job.budget`,
// von der Plan-Brücke gesetzt), nicht die MCP-Obergrenzen der Prompt-Jobs.
async fn execute_plan_node_claim(
    mut claim: JobClaim,
    input: serde_json::Value,
    provider: Arc<dyn ModelProvider>,
    job_store: Arc<JobStore>,
    plan_services: Option<Arc<PlanNodeServices>>,
    control: Arc<WorkerExecutionControl>,
    context: &JobWorkerContext,
) -> JobOutcome {
    let work_id = claim.job.id.as_str().to_owned();
    let callback_claim = PlanNodeCallbackClaim {
        jobs: Arc::clone(&job_store),
        token: claim.token.clone(),
    };

    let Some(services) = plan_services else {
        tracing::error!(
            work_id = %work_id,
            "plan-node job claimed without a configured plan store"
        );
        return JobOutcome::Blocked {
            reason: MISSING_PLAN_SERVICES.to_owned(),
        };
    };

    // Everything below the payload parse is unreportable to the plan: without a
    // task ID there is no node to invalidate.
    let payload = match PlanNodePayload::parse(&input) {
        Ok(payload) => payload,
        Err(reason) => {
            tracing::error!(work_id = %work_id, reason = %reason, "plan-node payload rejected");
            return JobOutcome::Blocked { reason };
        }
    };
    let services = if input.get("artifact_contract").is_some() {
        match plan_receipt::local_services(&services, &job_store, context, &claim.scope, &payload) {
            Ok(bound) => bound,
            Err(reason) => return JobOutcome::Blocked { reason },
        }
    } else {
        services
    };
    let binding_revision = match PlanJobBridge::execution_binding_revision(
        services.plan(),
        &payload.plan_id,
        &payload.task_id,
        &work_id,
        payload.assignment_attempt,
    ) {
        Ok(revision) => revision,
        Err(error) => {
            return JobOutcome::Blocked {
                reason: format!("plan-node admission binding rejected before execution: {error}"),
            };
        }
    };
    let kind = match verify_plan_dispatch(
        &services, &job_store, &claim, &payload, &input, binding_revision,
    ) {
        Ok(kind) => kind,
        Err(reason) => {
            let reason = withhold_part(&job_store, reason);
            tracing::error!(
                task = %payload.task_id,
                work_id = %work_id,
                reason = %reason,
                "plan-node admission is stale, mismatched or unavailable"
            );
            return JobOutcome::Blocked { reason };
        }
    };

    // From here the node exists, so every failure is reportable.
    // The write *request* is the contract's: only a contract that names allowed
    // paths asks for `WriteWorkspace`. Whether it is granted is decided by the
    // derivation (plan-node table ∩ contract ∩ inherited) and read back below.
    // The derived sandbox is a *check* and the source of the narrowed
    // permissions; the session's sandbox itself is built by the assembly.
    let requests_write = !payload.contract.allowed_paths.is_empty();
    let sandbox =
        match derive_plan_node_sandbox(services.sandbox(), &payload.contract, kind, requests_write)
        {
            Ok(sandbox) => sandbox,
            Err(reason) => {
                tracing::error!(
                    task = %payload.task_id,
                    work_id = %work_id,
                    reason = %reason,
                    "plan-node contract demands more authority than the job holds"
                );
                return fail_plan_node(
                    &services,
                    &payload.task_id,
                    &callback_claim,
                    payload.assignment_attempt,
                    reason,
                );
            }
        };

    // A post-hoc diff can detect an unexpected mutation, never isolate it.
    // This legacy route has no authenticated assigned-worker mapping and
    // the local writer cannot publish to an exact file in isolation.
    if requests_write {
        return JobOutcome::Blocked {
            reason: "plan-node write requires a bound worker grant and isolated file writer".into(),
        };
    }
    // This route never snapshots the whole workspace or enters a model
    // turn. A malformed opt-in cannot fall through to the generic worker.
    if input.get("artifact_contract").is_some() {
        return plan_receipt::verify(
            services, job_store, claim, payload, input, binding_revision, sandbox, control,
        ).await;
    }
    if !payload.read_scope.is_empty() || !payload.forbidden_scope.is_empty() {
        return JobOutcome::Blocked {
            reason: "plan-node exact read isolation unavailable on this worker".into(),
        };
    }
    // Preserve the integrity check for the read-only worker.
    let workspace_root = sandbox.workspace().canonical_root().to_path_buf();
    let before_snapshot = snapshot_workspace(&workspace_root);

    let Some(runtime_root) = context.runtime_root.as_ref() else {
        tracing::error!(
            task = %payload.task_id,
            work_id = %work_id,
            "plan-node job claimed by a worker without a HARW home"
        );
        return report_plan_node_outcome(
            &services,
            &payload.task_id,
            &callback_claim,
            payload.assignment_attempt,
            JobOutcome::Blocked {
                reason: MISSING_RUNTIME_ROOT.to_owned(),
            },
        );
    };

    // Offene Usage eines früheren Versuchs zuerst verrechnen, vor dem Ledger:
    // ein Reclaim startet nie mit frischem Budget.
    if let Err(reason) = settle_claim_usage(&job_store, &mut claim).await {
        tracing::error!(
            task = %payload.task_id,
            work_id = %work_id,
            reason = %reason,
            "plan-node job usage accounting unresolved"
        );
        return fail_plan_node(
            &services,
            &payload.task_id,
            &callback_claim,
            payload.assignment_attempt,
            reason,
        );
    }
    let ledger = PromptTokenLedger::persisted(
        claim.job.budget.clone(),
        claim.job.usage.clone(),
        Arc::clone(&job_store),
        claim.token.clone(),
    );
    let _flusher = ledger.spawn_flusher(USAGE_FLUSH_INTERVAL);
    let budgeted: Arc<dyn ModelProvider> = Arc::new(BudgetedModelProvider {
        inner: provider,
        ledger: Arc::clone(&ledger),
    });

    let (entry, narrowing) = plan_node_narrowing(&payload, kind, &sandbox);
    let profile = narrowing.registry_profile;
    let may_write = sandbox.permissions().contains(Permission::WriteWorkspace);
    let dependencies =
        dependency_context::for_claim(&claim, &payload, binding_revision, &services, &job_store)
            .map(|source| Arc::new(source) as Arc<dyn AssemblyContributor>);
    let assembled = assemble_job_turn_with(
        JobAssemblyInputs {
            entry,
            home: &runtime_root.home,
            cwd: sandbox.workspace().canonical_root(),
            principal: job_principal(&plan_node_submitter_id(&claim)),
            session_id: durable_session_id(&claim),
            state_store: job_state_store(&context.transcript_root),
            job_store,
            model: budgeted,
            narrowing: Some(narrowing),
        },
        PauseDisposition::Failed,
        // J1-F, kept as defense in depth: the narrowing binds the assembly's
        // sandbox to the derived workspace root (R0-F); this check only fires
        // on a genuine deviation.
        Some(&sandbox),
        dependencies.into_iter().collect(),
    );
    let (setup, model) = match assembled {
        Ok(assembled) => assembled,
        Err(reason) => {
            tracing::error!(
                task = %payload.task_id,
                work_id = %work_id,
                reason = %reason,
                "plan-node runtime assembly failed"
            );
            return fail_plan_node(
                &services,
                &payload.task_id,
                &callback_claim,
                payload.assignment_attempt,
                reason,
            );
        }
    };

    if let Err(reason) = verify_plan_dispatch(
        &services, &callback_claim.jobs, &claim, &payload, &input, binding_revision,
    ) {
        return ledger.finish(JobOutcome::Blocked { reason }).await;
    }

    tracing::info!(
        task = %payload.task_id,
        work_id = %work_id,
        kind = ?kind,
        profile = ?profile,
        may_write = may_write,
        "plan-node job starting"
    );

    let outcome = execute_turn(
        claim.clone(),
        plan_node_prompt(&payload),
        model,
        control,
        setup,
        ledger_tool_meter(&ledger),
    )
    .await;
    // Wie beim Prompt-Job: ein Abbruch durch den Supervisor bleibt ein
    // Abbruch; jeder andere Ausgang eines Turns, den der Ledger gestoppt hat
    // (Budget, Lease, Buchhaltung), endet mit dessen Grund.
    let outcome = match outcome {
        outcome @ JobOutcome::Cancelled { .. } => outcome,
        outcome => match ledger.exceeded() {
            Some(reason) => {
                tracing::warn!(
                    task = %payload.task_id,
                    work_id = %work_id,
                    reason = %reason,
                    "plan-node job stopped by its ledger (budget, lease or usage accounting)"
                );
                JobOutcome::Failed { reason }
            }
            None => outcome,
        },
    };
    let outcome = enforce_patch_admission(
        &payload.contract,
        &workspace_root,
        &before_snapshot,
        outcome,
    );
    // Letzter Stand vor dem Bericht an den Plan: nicht festschreibbare Usage
    // macht auch einen Erfolg zum Fehlschlag.
    let outcome = ledger.finish(outcome).await;
    if let Err(reason) = verify_plan_dispatch(
        &services, &callback_claim.jobs, &claim, &payload, &input, binding_revision,
    ) {
        return JobOutcome::Blocked { reason };
    }

    report_plan_node_outcome(
        &services,
        &payload.task_id,
        &callback_claim,
        payload.assignment_attempt,
        outcome,
    )
}

// Fail-closed check of a plan node's assembled sandbox (J1-F). Since R0-F the
// narrowing carries `workspace_root`, so the assembly binds exactly the derived
// workspace root even when `discover_project` finds a marked project above it.
// The check stays as defense in depth: any deviation (a future assembly change,
// a path swapped between canonicalizations) fails closed. The workspace ids differ
// by construction (tenant alias), hence the canonical roots are compared, not
// `SandboxSpec::ensure_child_of`. Both roots are canonical already.
fn ensure_same_workspace_root(
    assembled: &SandboxSpec,
    derived: &SandboxSpec,
) -> Result<(), String> {
    let bound = assembled.workspace().canonical_root();
    let required = derived.workspace().canonical_root();
    if bound != required {
        return Err(format!(
            "plan node workspace root mismatch: assembly bound {}, contract requires {}",
            bound.display(),
            required.display()
        ));
    }
    if !assembled.write_scope().is_subset_of(derived.write_scope()) {
        return Err("plan node file authority exceeds derived contract scope".to_owned());
    }
    Ok(())
}

// Job-Art und Verengung eines Plan-Knotens (docs/design/runtime-contracts.md §extension):
// Profil nach Knotenart und tatsächlich gewährtem Schreibrecht, Identität des
// Plan-Knoten-Agenten, Rechte und Workspace-Root der abgeleiteten Sandbox (R0-F).
fn plan_node_narrowing(
    payload: &PlanNodePayload,
    kind: PlanNodeKind,
    sandbox: &SandboxSpec,
) -> (JobEntry, RuntimeNarrowing) {
    let may_write = sandbox.permissions().contains(Permission::WriteWorkspace);
    let profile = profile_for_node_kind(kind, may_write);
    (
        JobEntry::PlanNode { kind, may_write },
        RuntimeNarrowing {
            registry_profile: profile,
            identity: plan_node_identity(payload, profile, kind),
            permissions: sandbox.permissions().clone(),
            write_scope: sandbox.write_scope().clone(),
            // R0-F: bind the root sandbox to exactly the derived workspace root,
            // not to the project root discovered above it.
            workspace_root: Some(sandbox.workspace().canonical_root().to_path_buf()),
        },
    )
}

// ──────────────────────────────────────────────────────────────────────────────
// Turn execution
// ──────────────────────────────────────────────────────────────────────────────

/// How a turn that paused instead of completing is scored.
///
/// # Description
/// A turn can end in [`TurnOutcome::AwaitingApproval`] (a guardrail wants a
/// user decision) or [`TurnOutcome::AwaitingChild`] (a handoff tool was
/// called).  Neither can ever be resumed inside a durable job, so the job is
/// terminated in both cases — the only question is *how*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseDisposition {
    /// Historical behaviour for `Worker`/`Dream` jobs: the job is blocked.
    Blocked,
    /// Plan-node behaviour: the job failed, and the node is invalidated.
    Failed,
}

/// Everything the turn needs beyond prompt and provider.
struct TurnSetup {
    /// The root session built by `RuntimeAssembly::new_root_session`.
    session: AgentSession,
    /// The durable history store the assembly was built with.
    state_store: Arc<dyn StateStore>,
    /// How a paused turn is scored.
    pause: PauseDisposition,
}

// The durable session id of a job: `durable-job-<work id>`. The same id is the
// assembly's registered root and the key of the job transcript.
fn durable_session_id(claim: &JobClaim) -> SessionId {
    durable_job_session_id(&claim.job.id)
}

fn durable_job_session_id(work_id: &harw_types::WorkId) -> SessionId {
    SessionId::from_str(format!("durable-job-{}", work_id.as_str()))
}

// The durable transcript store of all job sessions below `transcript_root`.
fn job_state_store(transcript_root: &Path) -> Arc<dyn StateStore> {
    Arc::new(TranscriptStateStore::new(
        TranscriptStore::new(transcript_root),
        job_thread,
    ))
}

// Assembles the job runtime and builds its root session (W2d-2 J1). The
// assembly is a local of this synchronous function and is dropped before any
// `await`: the root session owns its registry, and the model is handed out as
// a pointer. No responder is mounted — neither job entry has
// `AskResolution::Interactive`. The event receivers are dropped on purpose: a
// durable job has no live observer; its record is the transcript.
//
// `required_sandbox` (plan nodes only, J1-F): the assembled sandbox must be
// bound to exactly its workspace root, checked before any session exists.
//
// Returns the turn setup and the assembly's model, or the sanitized `Failed`
// reason of a failed assembly, workspace-root check or root session.
//
// R3: the assembly and root-session failure reasons below are fixed literals,
// never the `RuntimeError`/`Display` text itself. That text can name paths,
// config files or trust details (the reason this job worker returns is a
// `JobOutcome::Failed{reason}` that goes back to the MCP client verbatim via
// the `harw_job_status` tool — see `check_prompt_claim_scope`'s comment on
// scope values for the same rule). The full detail is logged locally instead.
fn assemble_job_turn(
    inputs: JobAssemblyInputs<'_>,
    pause: PauseDisposition,
    required_sandbox: Option<&SandboxSpec>,
) -> Result<(TurnSetup, Arc<dyn ModelProvider>), String> {
    assemble_job_turn_with(inputs, pause, required_sandbox, Vec::new())
}

// `assemble_job_turn` plus extra `AssemblyContributor`s for exactly this
// turn. The WorkDriver worker uses it to add `work_driver.report` (R18 D-E)
// to its own turns only. Both go through `runtime_jobs::job_assembly_with`, the
// one builder chain of all jobs. A contributor adds tools, never rights
// (`harw_runtime::contributors`).
fn assemble_job_turn_with(
    inputs: JobAssemblyInputs<'_>,
    pause: PauseDisposition,
    required_sandbox: Option<&SandboxSpec>,
    contributors: Vec<Arc<dyn AssemblyContributor>>,
) -> Result<(TurnSetup, Arc<dyn ModelProvider>), String> {
    let session_id = inputs.session_id.clone();
    let state_store = Arc::clone(&inputs.state_store);
    let ledger = Arc::clone(&inputs.job_store);
    // Jobs intentionally never read `uia_provider`/`uia_model`: those pin the
    // interactive TUI's root session only (see `chat::apply_uia_model_pin`),
    // and `job_assembly_with` below reads the real `default_provider`/
    // `default_model` unmodified.
    let assembly: RuntimeAssembly = job_assembly_with(inputs, contributors).map_err(|error| {
        tracing::error!(
            job_id = %session_id.as_str(),
            error = %error,
            "job runtime assembly failed"
        );
        RUNTIME_ASSEMBLY_FAILED_REASON.to_owned()
    })?;
    if let Some(required) = required_sandbox {
        ensure_same_workspace_root(assembly.sandbox(), required)
            .map_err(|reason| sanitize_failure(&reason))?;
    }
    let model = Arc::clone(assembly.model());
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
    let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
    let root = assembly
        .new_root_session(session_id.clone(), event_tx, turn_tx, None)
        .map_err(|error| {
            let error = withhold_part(&ledger, error);
            tracing::error!(
                job_id = %session_id.as_str(),
                error = %error,
                "job root session creation failed"
            );
            RUNTIME_SESSION_FAILED_REASON.to_owned()
        })?;
    Ok((
        TurnSetup {
            session: root.session,
            state_store,
            pause,
        },
        model,
    ))
}

// Führt einen Job-Turn aus. `tool_meter` (Review P1-b zu #151) sitzt am
// `TurnControl` des Turns und bucht jeden Werkzeugaufruf unter der Lease,
// bevor er läuft ([`LedgerToolMeter`]); ohne Meter läuft kein Job-Turn.
async fn execute_turn(
    claim: JobClaim,
    prompt: String,
    provider: Arc<dyn ModelProvider>,
    control: Arc<WorkerExecutionControl>,
    setup: TurnSetup,
    tool_meter: Arc<dyn harw_core::ToolCallMeter>,
) -> JobOutcome {
    let TurnSetup {
        mut session,
        state_store,
        pause,
    } = setup;

    let session_id = durable_session_id(&claim);
    let durable_store = Arc::clone(&state_store);
    let input = TurnInput::user(prompt)
        .with_control(harw_core::turn_loop::TurnControl::new().with_tool_call_meter(tool_meter));

    let mut turn = tokio::spawn(async move {
        run_turn(&mut session, provider.as_ref(), state_store.as_ref(), input)
            .await
            .map(|outcome| (outcome, session))
    });
    control.set_abort_handle(turn.abort_handle());
    let mut cancellation = control.cancellation();
    let result = tokio::select! {
        result = &mut turn => result,
        changed = cancellation.changed() => {
            if changed.is_ok() && *cancellation.borrow() {
                turn.abort();
                let _ = turn.await;
                control.clear_abort_handle();
                return JobOutcome::Cancelled { reason: "cancelled by trusted supervisor".to_owned() };
            }
            turn.await
        }
    };
    control.clear_abort_handle();
    match result {
        Ok(Ok((TurnOutcome::Completed, _session))) => {
            match durable_store.load_history(&session_id).await {
                Ok(history) => JobOutcome::Succeeded {
                    result: serde_json::json!({ "assistant": last_assistant_text(&history) }),
                },
                Err(error) => JobOutcome::Failed {
                    reason: sanitize_failure(&error.to_string()),
                },
            }
        }
        Ok(Ok((paused, _session))) => paused_turn_outcome(&paused, pause),
        Ok(Err(error)) => JobOutcome::Failed {
            reason: sanitize_failure(&error.to_string()),
        },
        Err(error) if error.is_cancelled() => JobOutcome::Cancelled {
            reason: "cancelled by trusted supervisor".to_owned(),
        },
        Err(error) => JobOutcome::Failed {
            reason: sanitize_failure(&error.to_string()),
        },
    }
}

// Scores a turn that did not complete. Both pause variants are handled fail
// closed; nothing here ever waits for a decision that cannot arrive.
fn paused_turn_outcome(outcome: &TurnOutcome, disposition: PauseDisposition) -> JobOutcome {
    let reason = match outcome {
        // Unreachable in practice — `Completed` is handled by the caller — but
        // keeping the match total means a new variant is a compile error.
        TurnOutcome::Completed => "job turn reported a pause without pausing".to_owned(),
        TurnOutcome::AwaitingApproval { call_id, .. } => format!(
            "tool call '{call_id}' asked for user approval; a durable job has no user to ask"
        ),
        TurnOutcome::AwaitingChild { child, role, .. } => format!(
            "turn handed off to child session '{child}' in role '{role}'; the job worker cannot resume a child"
        ),
        // Terminale Ausgänge sind keine Pause, landen hier aber im selben
        // Bericht: der Job endet, und der Grund steht im Klartext darin.
        TurnOutcome::Cancelled { reason } => format!("job turn was cancelled: {reason:?}"),
        TurnOutcome::Truncated => "job turn stopped: model output was truncated".to_owned(),
        TurnOutcome::Refused { detail } => match detail {
            Some(detail) => format!("job turn was refused: {detail}"),
            None => "job turn was refused".to_owned(),
        },
        TurnOutcome::Failed { reason } => format!("job turn failed: {reason}"),
    };
    match disposition {
        PauseDisposition::Blocked => JobOutcome::Blocked { reason },
        PauseDisposition::Failed => JobOutcome::Failed { reason },
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Plan payload
// ──────────────────────────────────────────────────────────────────────────────

/// The execution contract a plan-node job carries in `StoredJob::input`.
///
/// # Description
/// Mirrors exactly what `harw_plan_bridge::job_bridge::node_payload` writes.
/// Execution fields are required: a plan job whose payload lost a field is a
/// broken contract between bridge and worker. Only the new `dispatch_owner`
/// field may be absent for existing legacy jobs; that routing default grants
/// no authority and never relaxes the remaining contract checks.
///
/// The node's *kind* is deliberately absent from the payload — it is read from
/// the live plan instead (see [`verify_plan_dispatch`]), because the plan, not a stored
/// payload, is the authority on what a node is.
struct PlanNodePayload {
    /// The plan the node belongs to.
    plan_id: String,
    /// The node this job executes.
    task_id: TaskId,
    /// The plan revision the payload was produced from.
    plan_revision: u64,
    /// Immutable assignment attempt captured at admission (not a JobClaim attempt).
    assignment_attempt: u32,
    /// The mutation contract; the only source of the derived sandbox.
    contract: MutationContract,
    /// Human-readable objective of the node.
    objective: String,
    /// Acceptance criteria that must hold before the node may complete.
    acceptance_criteria: Vec<Criterion>,
    /// Paths/symbols the node may read.
    read_scope: Vec<String>,
    /// Paths/symbols the node may write.
    write_scope: Vec<String>,
    /// Paths/symbols the node may neither read nor write.
    forbidden_scope: Vec<String>,
}

impl PlanNodePayload {
    // Parses the payload field by field so a missing or ill-typed field names
    // itself in the error. Nested values are handed to `serde_json` typed, so
    // there is no `value["key"]` guessing anywhere in this module.
    fn parse(input: &serde_json::Value) -> Result<Self, String> {
        let Some(object) = input.as_object() else {
            return Err(format!(
                "'{PLAN_NODE_JOB_KIND}' job input must be a server-resolved object"
            ));
        };

        harw_plan_bridge::job_bridge::PlanDispatchOwner::from_job_input(input)?
            .require_legacy_execution()?;

        let plan_id = required_str(object, "plan_id")?.to_owned();
        let task_id = TaskId::new(required_str(object, "task_id")?);
        let plan_revision = required_u64(object, "plan_revision")?;
        if !object.contains_key("assignment_attempt") {
            return Err("legacy plan-node payload missing assignment_attempt; blocked without execution; cancel the old job, explicitly invalidate then reopen its unfinished plan node and re-admit it with the current runtime".to_owned());
        }
        let assignment_attempt = u32::try_from(required_u64(object, "assignment_attempt")?)
            .map_err(|_| field_error("assignment_attempt", "must fit u32"))?;
        let contract: MutationContract =
            serde_json::from_value(required_field(object, "contract")?.clone())
                .map_err(|error| field_error("contract", &error.to_string()))?;
        let objective = required_str(object, "objective")?.to_owned();
        let acceptance_criteria: Vec<Criterion> =
            serde_json::from_value(required_field(object, "acceptance_criteria")?.clone())
                .map_err(|error| field_error("acceptance_criteria", &error.to_string()))?;
        let read_scope = required_strings(object, "read_scope")?;
        let write_scope = required_strings(object, "write_scope")?;
        let forbidden_scope = required_strings(object, "forbidden_scope")?;

        if contract.task_id != task_id {
            return Err(format!(
                "'{PLAN_NODE_JOB_KIND}' job input names task '{task_id}' but its contract names '{}'",
                contract.task_id
            ));
        }

        Ok(Self {
            plan_id,
            task_id,
            plan_revision,
            assignment_attempt,
            contract,
            objective,
            acceptance_criteria,
            read_scope,
            write_scope,
            forbidden_scope,
        })
    }
}

// Uniform wording for a rejected payload field.
fn field_error(name: &str, detail: &str) -> String {
    format!(
        "'{PLAN_NODE_JOB_KIND}' job input field '{name}' is invalid: {}",
        sanitize_failure(detail)
    )
}

// Borrows a required field or names the one that is missing.
fn required_field<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Result<&'a serde_json::Value, String> {
    object.get(name).ok_or_else(|| {
        format!("'{PLAN_NODE_JOB_KIND}' job input is missing the required field '{name}'")
    })
}

// A required, non-blank string field.
fn required_str<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Result<&'a str, String> {
    let value = required_field(object, name)?;
    let text = value
        .as_str()
        .ok_or_else(|| field_error(name, "expected a string"))?
        .trim();
    if text.is_empty() {
        return Err(field_error(name, "expected a non-empty string"));
    }
    Ok(text)
}

// A required unsigned integer field.
fn required_u64(
    object: &serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Result<u64, String> {
    required_field(object, name)?
        .as_u64()
        .ok_or_else(|| field_error(name, "expected an unsigned integer"))
}

// A required array-of-strings field.
fn required_strings(
    object: &serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Result<Vec<String>, String> {
    let parsed: Vec<String> = serde_json::from_value(required_field(object, name)?.clone())
        .map_err(|error| field_error(name, &error.to_string()))?;
    Ok(parsed)
}

/// Continuity pin for one explicit local CLI admission. Neither this digest
/// nor a matching UID is an approval, lease, or independent effect receipt.
pub(crate) fn local_artifact_base(
    root: &std::path::Path, scope: &harw_job_runtime::JobScope,
    plan: &str, task: &str, revision: u64,
) -> Result<RepoRevision, String> {
    let local = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, root)
        .map_err(|_| "local project unavailable")?;
    let workspace = local.workspace();
    let principal = crate::runtime_entry::local_principal(harw_types::IngressSurface::Cli);
    if scope.tenant() != workspace.tenant() || scope.workspace() != workspace.workspace()
        || !matches!(scope.submitter(), harw_types::ApprovalActor::Operator { id } if id == principal.id())
        || workspace.canonical_root() != root || plan.trim().is_empty() || task.trim().is_empty()
        || revision == 0
    {
        return Err("artifact request is outside the local operator scope".into());
    }
    PlanJobBridge::artifact_base(root, scope, plan, task, revision)
}

// Reads the node's kind from the live plan. The payload does not carry it on
// purpose: a stale payload must not be able to claim a different role.
fn verify_plan_dispatch(
    services: &PlanNodeServices, jobs: &JobStore, claim: &JobClaim,
    payload: &PlanNodePayload, input: &serde_json::Value, revision: harw_plan::RevisionId,
) -> Result<PlanNodeKind, String> {
    let current = services.plan().current().map_err(|_| "plan snapshot unavailable".to_owned())?;
    let meta = services.plan().plan_meta(&current.id)
        .map_err(|_| "plan approval unavailable".to_owned())?;
    if meta.archived || meta.approval != harw_plan::PlanApproval::Confirmed
        || current.id.as_str() != payload.plan_id || current.goal_id.is_some()
    {
        // Legacy workers have no authenticated goal reader. Goal-bound work
        // requires the WorkDriver or the typed host with a current Goal view.
        return Err("plan approval or current goal binding unavailable".into());
    }
    let record = jobs.get(&claim.job.id).map_err(|_| "plan job unavailable".to_owned())?;
    harw_runtime::task_selection::scoped::verify_worker_claim(
        &current, revision, &payload.task_id, payload.assignment_attempt,
        services.sandbox(), &record, claim, input, Timestamp::now(),
    ).map_err(|reason| format!("plan-node admission rejected: {reason:?}"))
}

// ──────────────────────────────────────────────────────────────────────────────
// Authority derivation
// ──────────────────────────────────────────────────────────────────────────────

/// The permission ceiling a mutation contract authorises.
///
/// # Description
/// The contract speaks about exactly one axis: which repository paths the node
/// may change.  It therefore authorises reading the workspace, and writing it
/// only when it actually names allowed paths.  Everything else
/// (`ExecuteProcess`, `NetworkAccess`, `ReadSecrets`, `ManagePlugins`,
/// `ReadCargoRegistry`) is *not* mentioned by the contract and is consequently
/// not part of the ceiling — a plan node never gains authority this worker was
/// not told to grant.
fn contract_permission_ceiling(contract: &MutationContract) -> PermissionSet {
    let mut granted = vec![Permission::ReadWorkspace];
    if !contract.allowed_paths.is_empty() {
        granted.push(Permission::WriteWorkspace);
    }
    PermissionSet::from_policy(granted)
}

// The literal pattern a path rule is built from.
fn rule_pattern(rule: &PathRule) -> &str {
    match rule {
        PathRule::Exact(pattern)
        | PathRule::DirectoryPrefix(pattern)
        | PathRule::ExtensionSuffix(pattern)
        | PathRule::Glob(pattern) => pattern,
    }
}

// Purely lexical containment check: no filesystem access, so an unwritten path
// is judged exactly like an existing one. Absolute paths, drive prefixes, home
// expansion and `..` all leave the workspace and are rejected.
fn leaves_workspace(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || trimmed.starts_with('~') {
        return true;
    }
    Path::new(trimmed).components().any(|component| {
        matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    })
}

/// Derives the sandbox a plan node runs under by reducing the inherited one.
///
/// # Description
/// The permissions are not chosen freely from `inherited`.  They come from the
/// shared plan-node table (`crate::runtime_jobs::job_sandbox` with
/// [`crate::runtime_jobs::JobEntry::PlanNode`], i.e.
/// `harw_runtime::plan_node_sandbox`), are cut by the contract ceiling
/// ([`contract_permission_ceiling`]) and are never more than
/// `inherited.permissions()`:
///
/// `result ⊆ inherited ∩ plan-node table(kind, may_write) ∩ contract`.
///
/// The workspace binding stays the inherited one (the table sandbox is bound
/// to the same canonical root, but under its own tenant alias), and the
/// network scope is cut to the table's (empty) scope.  Every demand the
/// contract makes that `inherited` does not already hold is an error rather
/// than a grant, and a write scope that lexically leaves the workspace is
/// rejected, because such a path could never be a *reduction* of a
/// workspace-bound sandbox.
///
/// # Arguments
/// - `inherited` (`&SandboxSpec`): the authority the job itself holds.
/// - `contract` (`&MutationContract`): the node's mutation contract.
/// - `kind` (`PlanNodeKind`): the node's kind; non-writing kinds never keep
///   [`Permission::WriteWorkspace`].
/// - `may_write` (`bool`): whether the caller requests write access for this
///   node (the worker passes "the contract names allowed paths").
///
/// # Returns
/// The narrowed [`SandboxSpec`]; it always passes
/// [`SandboxSpec::ensure_child_of`] against `inherited`.
///
/// # Errors
/// Returns a human-readable reason when the contract names a path outside the
/// workspace, when it needs a permission the job does not hold, when the
/// plan-node table sandbox cannot be bound to the inherited workspace root, or
/// when the derived sandbox would not be a child of `inherited`.
///
/// # Concurrency
/// Synchronous; canonicalizes the inherited workspace root once (filesystem
/// read), otherwise pure.
fn derive_plan_node_sandbox(
    inherited: &SandboxSpec,
    contract: &MutationContract,
    kind: PlanNodeKind,
    may_write: bool,
) -> Result<SandboxSpec, String> {
    for rule in &contract.allowed_paths {
        let pattern = rule_pattern(rule);
        if leaves_workspace(pattern) {
            return Err(format!(
                "write scope '{pattern}' leaves the workspace; a plan contract may only narrow authority"
            ));
        }
    }

    // Befund W11 (Z2d-1-Review): diese Prüfung — Vertragsforderung ⊆ geerbte
    // Sandbox — läuft bewusst *vor* dem Knotenart-Schnitt weiter unten
    // (`job_sandbox`/`PlanNodeKind`-Tabelle) und ist fail-closed: sie sieht nur
    // die geerbte Sandbox, nicht das Zielprofil der Knotenart. Ein
    // Research-Knoten mit `allowed_paths` unter einer nur lesenden geerbten
    // Sandbox scheitert deshalb hier bereits mit einem Fehler, statt später
    // still auf `{Read}` zurückgeschnitten zu werden — Autorität wird nie
    // stillschweigend erweitert, ein zu weiter Vertrag wird abgelehnt statt
    // klammheimlich verengt.
    let ceiling = contract_permission_ceiling(contract);
    for permission in ceiling.iter() {
        if !inherited.permissions().contains(permission) {
            return Err(format!(
                "plan contract requires {permission:?}, which this job's sandbox does not grant; authority is only ever reduced"
            ));
        }
    }

    let root = inherited.workspace().canonical_root();
    let node = crate::runtime_jobs::job_sandbox(
        crate::runtime_jobs::JobEntry::PlanNode { kind, may_write },
        root,
    )
    .map_err(|error| {
        format!(
            "could not build the plan-node sandbox: {}",
            sanitize_failure(&error)
        )
    })?;

    // Table ∩ contract ∩ inherited on the permission axis; the inherited
    // binding is kept so the result is a child of `inherited`, and the network
    // scope is cut to the table's.
    let node_permissions = node
        .restrict(&PermissionRequest::from_permissions(ceiling.iter()))
        .restrict(&PermissionRequest::from_permissions(
            inherited.permissions().iter(),
        ))
        .permissions()
        .clone();
    // Even a workspace-wide parent does not erase the task's file bounds.
    let write_scope = if node_permissions.contains(Permission::WriteWorkspace) {
        let paths = contract.allowed_paths.iter().map(|rule| match rule {
            PathRule::Exact(path) => Ok(path.clone()),
            _ => Err("writable plan nodes require exact-file contracts; directory, suffix and glob rules are not isolated".to_owned()),
        }).collect::<Result<Vec<_>, _>>()?;
        let scope = harw_authority::FileWriteScope::exact_files(paths)
            .map_err(|error| format!("invalid plan-node write scope: {error}"))?;
        if !scope.is_subset_of(inherited.write_scope()) {
            return Err("plan contract write paths exceed inherited file authority".to_owned());
        }
        scope
    } else {
        inherited.write_scope().clone()
    };
    let derived = inherited.restrict(
        &PermissionRequest::from_permissions(node_permissions.iter())
            .with_network_scope(node.network_scope().clone())
            .with_write_scope(write_scope),
    );
    derived.ensure_child_of(inherited).map_err(|error| {
        format!(
            "derived plan-node sandbox is not a reduction of the job sandbox: {}",
            sanitize_failure(&error.to_string())
        )
    })?;
    Ok(derived)
}

/// Picks the tool registry profile for a node kind.
///
/// # Description
/// A coding node is not a research node: only kinds that actually produce code
/// or documents get the writing profile, and only when the derived sandbox
/// really grants [`Permission::WriteWorkspace`].  Everything else stays
/// read-only.
///
/// [`RegistryProfile::Research`] is intentionally never selected: the derived
/// sandbox never carries [`Permission::NetworkAccess`] (the mutation contract
/// says nothing about the network), so advertising web tools would advertise
/// tools that must fail.
fn profile_for_node_kind(kind: PlanNodeKind, may_write: bool) -> RegistryProfile {
    match kind {
        PlanNodeKind::Coding
        | PlanNodeKind::Integration
        | PlanNodeKind::Verification
        | PlanNodeKind::Docs
        | PlanNodeKind::Contract => {
            if may_write {
                RegistryProfile::WorkspaceEdit
            } else {
                RegistryProfile::ReadOnlyExplore
            }
        }
        PlanNodeKind::Research
        | PlanNodeKind::Explore
        | PlanNodeKind::Analysis
        | PlanNodeKind::Synthesis
        | PlanNodeKind::Composite => RegistryProfile::ReadOnlyExplore,
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Patch admission (Befund K36)
// ──────────────────────────────────────────────────────────────────────────────

/// Günstiger Fingerabdruck einer Datei, um "hat sich geändert" ohne Hashing
/// des Inhalts zu entscheiden.
///
/// # Description
/// Größe und Änderungszeit reichen aus, um einen echten Vorher/Nachher-
/// Vergleich zu führen, ohne jede Datei im Schreibbereich einzulesen. Ein
/// böswilliger Turn, der Inhalt bei gleicher Größe und Zeit exakt tauscht,
/// wäre ohnehin durch die Sandbox-Rechte begrenzt — diese Struktur dient der
/// Diff-*Erkennung*, nicht der Autorisierung selbst.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FileFingerprint {
    /// Dateigröße in Bytes.
    len: u64,
    /// Letzte Änderungszeit laut Dateisystem-Metadaten.
    modified: SystemTime,
}

/// Nimmt einen Schnappschuss aller regulären Dateien im Arbeitsverzeichnis auf.
///
/// # Description
/// Der Schnappschuss deckt das **gesamte** Arbeitsverzeichnis ab, nicht nur
/// die von `contract.allowed_paths` benannten Pfade. Legacy-Worker besitzen
/// Workspace-Schreibrechte; der Schnappschuss erkennt nachträgliche Änderungen,
/// garantiert aber keine Isolation zwischen parallelen Workern. Explizit
/// dateibeschränkte Autorität bleibt erhalten; ihr Schreib-Backend-Pilot ist
/// bis zu einer isolierten Implementierung fail-closed.
///
/// # Arguments
/// - `workspace_root` (`&Path`): kanonische Wurzel der abgeleiteten Sandbox.
///
/// # Returns
/// Abbildung von Repo-relativem, vorwärts-Slash-normalisiertem Pfad auf
/// [`FileFingerprint`]. Ein nicht (mehr) existierendes Arbeitsverzeichnis
/// liefert eine leere Abbildung.
///
/// # Concurrency
/// Synchrones Dateisystem-I/O; wird aus einem Job-Worker-Task heraus
/// aufgerufen, der ohnehin schon Sandbox-Pfade kanonisiert.
fn snapshot_workspace(workspace_root: &Path) -> BTreeMap<String, FileFingerprint> {
    let mut out = BTreeMap::new();
    walk_into(workspace_root, workspace_root, &mut out);
    out
}

// Rekursiver Durchlauf: Verzeichnisse werden aufgeklappt, reguläre Dateien
// tragen ihren Fingerabdruck ein. Symlinks und Spezialdateien werden bewusst
// nicht verfolgt — dieselbe Zurückhaltung wie bei der rein lexikalischen
// Pfadprüfung in `leaves_workspace`. Nicht lesbare Einträge werden
// übersprungen statt den ganzen Lauf abzubrechen: ein fehlendes Verzeichnis
// bedeutet hier nur "keine Dateien darunter", kein Fehler.
fn walk_into(path: &Path, workspace_root: &Path, out: &mut BTreeMap<String, FileFingerprint>) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };

    if metadata.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            walk_into(&entry.path(), workspace_root, out);
        }
        return;
    }

    if !metadata.is_file() {
        return;
    }

    let Ok(relative) = path.strip_prefix(workspace_root) else {
        return;
    };
    let Some(relative_str) = relative.to_str() else {
        return;
    };
    let normalized = relative_str.replace('\\', "/");
    let fingerprint = FileFingerprint {
        len: metadata.len(),
        modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    };
    out.insert(normalized, fingerprint);
}

/// Baut aus zwei Schnappschüssen einen [`UnifiedDiff`].
///
/// # Description
/// Ein Pfad, der nur nachher existiert, ist [`FileChange::Added`]; ein Pfad,
/// der nur vorher existiert, ist [`FileChange::Deleted`]; ein Pfad mit
/// abweichendem [`FileFingerprint`] ist [`FileChange::Modified`]. Umbenennungen
/// werden nicht erkannt — sie erscheinen als ein `Added`- und ein
/// `Deleted`-Eintrag, was für die Zweckprüfung hier sogar strenger ist: beide
/// Endpunkte werden unabhängig gegen den Vertrag geprüft.
fn diff_snapshots(
    base_revision: RepoRevision,
    before: &BTreeMap<String, FileFingerprint>,
    after: &BTreeMap<String, FileFingerprint>,
) -> UnifiedDiff {
    let mut files = Vec::new();

    for (path, after_fp) in after {
        match before.get(path) {
            None => files.push(PatchFile {
                path: path.clone(),
                source_path: None,
                change: FileChange::Added,
            }),
            Some(before_fp) if before_fp != after_fp => files.push(PatchFile {
                path: path.clone(),
                source_path: None,
                change: FileChange::Modified,
            }),
            Some(_) => {}
        }
    }

    for path in before.keys() {
        if !after.contains_key(path) {
            files.push(PatchFile {
                path: path.clone(),
                source_path: None,
                change: FileChange::Deleted,
            });
        }
    }

    UnifiedDiff {
        base_revision,
        files,
    }
}

// Menschenlesbare, aber immer noch typisierte Zusammenfassung aller
// `ScopeViolation`-Befunde. Bleibt eine Übersetzung des typisierten Enums,
// keine Ad-hoc-Freitextmeldung.
fn describe_violations(violations: &[ScopeViolation]) -> String {
    let parts: Vec<String> = violations
        .iter()
        .map(|violation| match violation {
            ScopeViolation::OutsideAllowed { path } => {
                format!("'{path}' liegt außerhalb der erlaubten Pfade")
            }
            ScopeViolation::Forbidden { path, rule } => {
                format!("'{path}' trifft die verbotene Regel {rule:?}")
            }
            ScopeViolation::BaseRevisionMismatch { contract, patch } => format!(
                "Basis-Revision weicht ab: Vertrag erwartet '{}', Diff hat '{}'",
                contract.0, patch.0
            ),
        })
        .collect();
    format!(
        "plan node patch rejected by admission: {}",
        parts.join("; ")
    )
}

/// Prüft einen erfolgreichen Turn gegen seinen eigenen Mutationsvertrag
/// (Befund K36).
///
/// # Description
/// Nur eine [`JobOutcome::Succeeded`] kann überhaupt etwas geschrieben haben —
/// jede andere Ausprägung geht unverändert durch. Bei Erfolg wird der
/// Nachher-Schnappschuss genommen, ein [`UnifiedDiff`] gebaut und über
/// [`validate_patch`] gegen `contract` geprüft. Ein Verstoß ersetzt das
/// Ergebnis durch ein `JobOutcome::Failed` mit den typisierten
/// `ScopeViolation`-Befunden im Klartext (`describe_violations`) — nicht durch
/// ein Log allein, das den Knoten trotzdem als abgeschlossen durchließe.
///
/// # Arguments
/// - `contract` (`&MutationContract`): der Mutationsvertrag des Knotens.
/// - `workspace_root` (`&Path`): kanonische Wurzel, gegen die normalisiert wird.
/// - `before` (`&BTreeMap<String, FileFingerprint>`): Schnappschuss vor dem Turn.
/// - `outcome` (`JobOutcome`): das rohe Turn-Ergebnis.
///
/// # Returns
/// `outcome` unverändert, außer bei einem admittierten Verstoß eines
/// erfolgreichen Turns — dann `JobOutcome::Failed`.
///
/// # Concurrency
/// Synchrones Dateisystem-I/O für den Nachher-Schnappschuss, sonst rein
/// funktional.
fn enforce_patch_admission(
    contract: &MutationContract,
    workspace_root: &Path,
    before: &BTreeMap<String, FileFingerprint>,
    outcome: JobOutcome,
) -> JobOutcome {
    let JobOutcome::Succeeded { result } = outcome else {
        return outcome;
    };

    let after = snapshot_workspace(workspace_root);
    let diff = diff_snapshots(contract.base_revision.clone(), before, &after);
    let report = validate_patch(contract, &diff);

    if report.admitted {
        return JobOutcome::Succeeded { result };
    }

    tracing::error!(
        task = %contract.task_id,
        violations = report.violations.len(),
        "plan-node patch rejected by admission"
    );
    JobOutcome::Failed {
        reason: sanitize_failure(&describe_violations(&report.violations)),
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Plan reporting
// ──────────────────────────────────────────────────────────────────────────────

// Fixtures for the lower bridge. No live turn may use the success
// projection until an independent completion owner supplies a receipt.
#[cfg(test)]
struct ReadyNodeAdmission {
    /// Job-Speicher, in den neu bereite Folgeknoten als Jobs eingereiht werden.
    job_store: Arc<JobStore>,
    /// Mandant, Workspace und Einreicher-Identität, geerbt vom laufenden Job.
    scope: JobScope,
    /// Ressourcendeckel, geerbt vom laufenden Job.
    budget: Budget,
    /// Wiederholungspolitik, geerbt vom laufenden Job.
    retry: RetryPolicy,
    /// Basis-Revision, gegen die der Mutationsvertrag des abschließenden
    /// Knotens galt.
    base_revision: RepoRevision,
}

// Reicht neu bereite Folgeknoten als Jobs ein, nachdem ein Knoten erfolgreich
// abgeschlossen wurde (Befund K37). Bestmöglich (best effort): ein Fehler hier
// darf den bereits gemeldeten Job-Ausgang nicht mehr verändern, er wird nur
// laut geloggt — dieselbe Regel wie bei `report_plan_node_failure`.
// `PlanBridgeError::NoReadyNodes` ist der Normalfall, wenn dieser Knoten kein
// Geschwister entsperrt hat.
#[cfg(test)]
fn admit_newly_ready_nodes(
    services: &PlanNodeServices,
    admission: &ReadyNodeAdmission,
    work_id: &str,
) {
    // Nicht allein dem Aufrufer vertrauen: der persistierte Quelljob entscheidet
    // über das Routing. Prerequisites dürfen nie den Legacy-Coding-Pfad starten.
    let source = WorkId::try_from_str(work_id)
        .map_err(|error| error.to_string())
        .and_then(|id| {
            admission
                .job_store
                .get(&id)
                .map_err(|error| error.to_string())
        });
    let allowed = source.and_then(|record| {
        if !is_plan_node_kind(&record.job.kind) {
            return Err("follow-up source is not a plan-node job".to_owned());
        }
        // Ein fehlender Owner ist nur mit einem vollständigen alten
        // Ausführungsvertrag zulässig, nicht als Default für beliebige Jobs.
        PlanNodePayload::parse(&record.input).map(|_| ())
    });
    if let Err(error) = allowed {
        let error = withhold_part(&admission.job_store, error);
        tracing::error!(work_id = %work_id, error = %error, "legacy plan follow-up refused");
        return;
    }
    let template = JobAdmissionTemplate::new(
        admission.scope.clone(),
        admission.budget.clone(),
        admission.retry.clone(),
        admission.base_revision.clone(),
        Timestamp::now(),
    );
    match PlanJobBridge::admit_ready_nodes(
        services.plan(),
        admission.job_store.as_ref(),
        &template,
        services.actor(),
    ) {
        Ok(admitted) => {
            if !admitted.is_empty() {
                tracing::info!(
                    work_id = %work_id,
                    admitted = admitted.len(),
                    "follow-up plan nodes admitted after job completion"
                );
            }
        }
        Err(PlanBridgeError::NoReadyNodes) => {
            tracing::debug!(work_id = %work_id, "no further plan node became ready");
        }
        Err(error) => {
            let error = withhold_part(&admission.job_store, error);
            tracing::error!(
                work_id = %work_id,
                error = %error,
                "could not admit newly ready plan nodes"
            );
        }
    }
}

// Trusted claim credential retained separately from the model payload.
struct PlanNodeCallbackClaim {
    jobs: Arc<JobStore>,
    token: harw_job_runtime::LeaseToken,
}

// Invalidates the node and returns the matching job outcome.
fn fail_plan_node(
    services: &PlanNodeServices,
    task: &TaskId,
    claim: &PlanNodeCallbackClaim,
    assignment_attempt: u32,
    reason: String,
) -> JobOutcome {
    report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
    JobOutcome::Failed { reason }
}

// Best-effort invalidation. A failure here is loud but must not mask the
// original job outcome.
fn report_plan_node_failure(
    services: &PlanNodeServices,
    task: &TaskId,
    claim: &PlanNodeCallbackClaim,
    assignment_attempt: u32,
    reason: &str,
) {
    if let Err(error) = PlanJobBridge::on_job_failed_claimed(
        services.plan(),
        &claim.jobs,
        &claim.token,
        task,
        assignment_attempt,
        reason,
        services.actor(),
    ) {
        let error = withhold_part(&claim.jobs, error);
        tracing::error!(
            task = %task,
            work_id = %claim.token.work_id,
            error = %error,
            "could not invalidate the plan node of a failed job"
        );
    }
}

// Maps a terminal job outcome onto the plan while its exact claim is live.
// Revoked claims deliberately leave the plan untouched; a trusted recovery
// path must reconcile a node left InProgress after cancellation or reclaim.
fn report_plan_node_outcome(
    services: &PlanNodeServices,
    task: &TaskId,
    claim: &PlanNodeCallbackClaim,
    assignment_attempt: u32,
    outcome: JobOutcome,
) -> JobOutcome {
    match outcome {
        // A successful turn and the absence of observed out-of-scope writes
        // do not prove the acceptance criteria. The legacy job format carries
        // no verified receipt. Do not publish a locator, complete the node or
        // admit successors. Preserve the assignment for reconciliation.
        JobOutcome::Succeeded { .. } => JobOutcome::Blocked {
            reason: "plan-node verification unavailable: no independent criterion receipt".into(),
        },
        JobOutcome::Failed { reason } => {
            report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
            JobOutcome::Failed { reason }
        }
        JobOutcome::Blocked { reason } => {
            report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
            JobOutcome::Blocked { reason }
        }
        JobOutcome::Cancelled { reason } => {
            report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
            JobOutcome::Cancelled { reason }
        }
    }
}

// Isolated bridge fixture. Simulates the old successful callback to keep
// testing its downstream routing logic without enabling it in a worker.
#[cfg(test)]
fn simulate_bridge_callback(
    services: &PlanNodeServices,
    task: &TaskId,
    claim: &PlanNodeCallbackClaim,
    assignment_attempt: u32,
    outcome: JobOutcome,
    admission: &ReadyNodeAdmission,
) -> JobOutcome {
    match outcome {
        JobOutcome::Succeeded { result } => {
            let summary = plan_node_summary(&result);
            match PlanJobBridge::on_job_completed_claimed(
                services.plan(),
                &claim.jobs,
                &claim.token,
                task,
                assignment_attempt,
                &summary,
                services.actor(),
                offset_from_timestamp(Timestamp::now()),
            ) {
                Ok(()) => {
                    tracing::info!(
                        task = %task,
                        work_id = %claim.token.work_id,
                        "plan node completed by durable job"
                    );
                    // Befund K37: erst jetzt, mit dem Knoten sicher `Completed`,
                    // können Folgeknoten überhaupt bereit geworden sein.
                    admit_newly_ready_nodes(services, admission, claim.token.work_id.as_str());
                    JobOutcome::Succeeded { result }
                }
                Err(error) => {
                    let error = withhold_part(&claim.jobs, error);
                    tracing::error!(
                        task = %task,
                        work_id = %claim.token.work_id,
                        error = %error,
                        "job succeeded but the plan node could not be completed"
                    );
                    let reason = format!(
                        "job succeeded but the plan node could not be completed: {}",
                        sanitize_failure(&error)
                    );
                    report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
                    JobOutcome::Failed { reason }
                }
            }
        }
        JobOutcome::Failed { reason } => {
            report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
            JobOutcome::Failed { reason }
        }
        JobOutcome::Blocked { reason } => {
            report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
            JobOutcome::Blocked { reason }
        }
        JobOutcome::Cancelled { reason } => {
            report_plan_node_failure(services, task, claim, assignment_attempt, &reason);
            JobOutcome::Cancelled { reason }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Prompt and identity
// ──────────────────────────────────────────────────────────────────────────────

// Identity of the plan-node agent. It advertises exactly the profile's tools
// and says out loud that nobody can be asked anything.
//
// `organizational_role` (Addendum F+G, Agent F-FIX): every plan-node kind
// except `Composite` runs its own turn directly against a bounded write/read
// scope, i.e. it *is* the leaf worker doing the work, so it gets
// `AgentRoleId::Worker` and the worker rulebook. A `Composite` node never
// itself executes leaf work — it only completes once all of its expanded
// child nodes are done (see `harw-plan-bridge/src/controller.rs`, the
// composite-completion step) — so it carries no organizational role here and
// gets no attached rulebook.
fn plan_node_identity(
    payload: &PlanNodePayload,
    profile: RegistryProfile,
    kind: PlanNodeKind,
) -> IdentityOverrides {
    IdentityOverrides {
        agent_name: Some(format!("plan-node-{}", payload.task_id)),
        role_description: Some(format!(
            "{} executing plan node '{}'",
            profile.role_description(),
            payload.task_id
        )),
        extra_context: vec![
            "You run unattended inside a durable job. There is no user: an approval request ends the job as failed."
                .to_owned(),
            format!(
                "You may only modify paths inside the write scope of plan node '{}'.",
                payload.task_id
            ),
        ],
        organizational_role: if kind == PlanNodeKind::Composite {
            None
        } else {
            Some(AgentRoleId::Worker)
        },
    }
}

// Renders the node contract as the turn's user prompt.
fn plan_node_prompt(payload: &PlanNodePayload) -> String {
    let mut prompt = format!(
        "You are executing plan node '{}' of plan '{}' at plan revision {}.\n\nObjective:\n{}\n",
        payload.task_id, payload.plan_id, payload.plan_revision, payload.objective
    );

    if payload.acceptance_criteria.is_empty() {
        prompt.push_str("\nAcceptance criteria: none were recorded for this node.\n");
    } else {
        prompt.push_str("\nAcceptance criteria:\n");
        for criterion in &payload.acceptance_criteria {
            prompt.push_str(&format!("- {}\n", criterion.description));
            for step in &criterion.verification {
                prompt.push_str(&format!("  verify: {}\n", verification_line(step)));
            }
        }
    }

    push_scope(
        &mut prompt,
        "Write scope (the only paths you may change)",
        &payload.write_scope,
    );
    push_scope(&mut prompt, "Read scope", &payload.read_scope);
    push_scope(
        &mut prompt,
        "Forbidden scope (never read, never write)",
        &payload.forbidden_scope,
    );

    prompt.push_str(
        "\nThis turn runs unattended as a durable job. No user is available, so do not ask for \
         approval or confirmation — an approval request ends this job as failed. If the objective \
         cannot be reached inside the scope above, say so plainly and stop.\n",
    );
    prompt
}

// Appends one scope section; an empty scope is stated rather than omitted.
fn push_scope(prompt: &mut String, title: &str, entries: &[String]) {
    prompt.push_str(&format!("\n{title}:\n"));
    if entries.is_empty() {
        prompt.push_str("- (empty)\n");
        return;
    }
    for entry in entries {
        prompt.push_str(&format!("- {entry}\n"));
    }
}

// One-line rendering of a verification step.
fn verification_line(step: &VerificationStep) -> String {
    match step {
        VerificationStep::Command { cmd, expect_exit } => {
            format!("run `{cmd}` and expect exit code {expect_exit}")
        }
        VerificationStep::Artifact { path } => format!("artifact `{path}` must exist"),
        VerificationStep::TraceEvent { name } => format!("trace event `{name}` must be emitted"),
        VerificationStep::Manual { note } => format!("manual check: {note}"),
        VerificationStep::CollectSources { sources } => format!(
            "collect {} admitted sources through the parent prerequisite runner",
            sources.len()
        ),
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Shared helpers
// ──────────────────────────────────────────────────────────────────────────────

fn prompt_from_input(input: &serde_json::Value) -> Result<String, String> {
    let Some(object) = input.as_object() else {
        return Err("job input must be a server-resolved object".to_owned());
    };
    for key in ["prompt", "task"] {
        if let Some(value) = object.get(key).and_then(serde_json::Value::as_str) {
            let prompt = value.trim();
            if !prompt.is_empty() {
                return Ok(prompt.to_owned());
            }
        }
    }
    Err("job input requires a non-empty prompt or task".to_owned())
}

fn job_thread(session_id: &SessionId) -> ThreadRef {
    ThreadRef::from_str(format!("durable-job-{}", session_id.as_str()))
}

fn last_assistant_text(history: &harw_core::ConversationHistory) -> String {
    history
        .to_model_messages()
        .into_iter()
        .rev()
        .find_map(|message| match message {
            ModelMessage::Assistant { text } if !text.trim().is_empty() => Some(text),
            _ => None,
        })
        .unwrap_or_else(|| "(no assistant text)".to_owned())
}

fn sanitize_failure(detail: &str) -> String {
    let first_line = detail.lines().next().unwrap_or("job turn failed");
    first_line.chars().take(MAX_REASON_BYTES).collect()
}

// Condenses the job result into the one-line summary the plan records as the
// reason of the `Completed` status change.
#[cfg(test)]
fn plan_node_summary(result: &serde_json::Value) -> String {
    let text = result
        .get("assistant")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return "job completed without assistant text".to_owned();
    }
    text.lines()
        .next()
        .unwrap_or(text)
        .chars()
        .take(MAX_REASON_BYTES)
        .collect()
}

/// Per-claim cancellation control registered under the exact fenced lease.
struct WorkerExecutionControl {
    #[cfg(all(target_os = "linux", feature = "onion"))]
    personal_success: Arc<crate::personal_uia_cycle::execution::SuccessGuard>,
    cancelled: watch::Sender<bool>,
    cancellation: watch::Receiver<bool>,
    completed: watch::Sender<bool>,
    completion: watch::Receiver<bool>,
    abort_handle: Mutex<Option<tokio::task::AbortHandle>>,
}

impl WorkerExecutionControl {
    fn new() -> Arc<Self> {
        let (cancelled, cancellation) = watch::channel(false);
        let (completed, completion) = watch::channel(false);
        Arc::new(Self {
            #[cfg(all(target_os = "linux", feature = "onion"))]
            personal_success: Arc::default(),
            cancelled,
            cancellation,
            completed,
            completion,
            abort_handle: Mutex::new(None),
        })
    }

    fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancellation.clone()
    }

    fn set_abort_handle(&self, handle: tokio::task::AbortHandle) {
        if let Ok(mut slot) = self.abort_handle.lock() {
            *slot = Some(handle);
        }
    }

    fn clear_abort_handle(&self) {
        if let Ok(mut slot) = self.abort_handle.lock() {
            *slot = None;
        }
    }

    fn signal_completion(&self) {
        let _ = self.completed.send(true);
    }
}

impl ExecutionControl for WorkerExecutionControl {
    fn request_graceful_cancel(&self) {
        let _ = self.cancelled.send(true);
    }

    fn force_abort(&self) {
        if let Ok(slot) = self.abort_handle.lock()
            && let Some(handle) = slot.as_ref()
        {
            handle.abort();
        }
    }

    fn completion(&self) -> watch::Receiver<bool> {
        self.completion.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_jobs::job_assembly;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_authority::{WorkspaceRegistration, WorkspaceRegistry};
    use harw_core::{EchoModelProvider, JobExecutionRegistry, RecordingModelProvider};
    use harw_job_runtime::{Job, StoredJob};
    use harw_plan::ids::RevisionId;
    use harw_plan::{InMemoryPlanStore, PlanAction, PlanId, PlanNodeStatus};
    use harw_types::{ApprovalActor, ItemId, TenantId, ToolCallId, WorkId, WorkspaceId};

    // ── Fixtures ──────────────────────────────────────────────────────────

    fn temp_dir() -> TestResult<tempfile::TempDir> {
        tempfile::tempdir().map_err(ctx("temp directory"))
    }

    fn ready_record(id: &str, input: serde_json::Value) -> TestResult<StoredJob> {
        ready_record_of_kind(id, JobKind::Worker, input)
    }

    fn ready_record_of_kind(
        id: &str,
        kind: JobKind,
        input: serde_json::Value,
    ) -> TestResult<StoredJob> {
        let now = Timestamp::now();
        let mut job = Job::new(
            WorkId::from_str(id),
            kind,
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            now,
        );
        job.mark_ready(now).map_err(ctx("mark_ready"))?;
        Ok(StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str("tenant"),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator {
                    id: "operator".to_owned(),
                },
            ),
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

    fn admit(store: &JobStore, record: &StoredJob) -> TestResult {
        store.admit(record).map_err(ctx("admit"))?;
        Ok(())
    }

    fn completion_of(store: &JobStore, id: &str) -> TestResult<JobOutcome> {
        let stored = store.get(&WorkId::from_str(id)).map_err(ctx("get job"))?;
        match stored.completion {
            Some(completion) => Ok(completion.outcome),
            None => Err(TestError::Unexpected(format!(
                "job '{id}' has no completion record"
            ))),
        }
    }

    // Builds a real workspace binding under `root/workspace`.
    fn sandbox_with(root: &Path, permissions: &[Permission]) -> TestResult<SandboxSpec> {
        let workspace_root = root.join("workspace");
        std::fs::create_dir_all(&workspace_root).map_err(ctx("create workspace"))?;
        let tenant = TenantId::from_str("tenant");
        let workspace = WorkspaceId::from_str("workspace");
        let registry = WorkspaceRegistry::build(
            root,
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from("workspace"),
            }],
        )
        .map_err(ctx("workspace registry"))?;
        let binding = registry
            .resolve(&tenant, &workspace)
            .map_err(ctx("resolve workspace"))?;
        Ok(SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy(permissions.iter().copied()),
        ))
    }

    fn contract_for(task: &str, allowed: &[PathRule]) -> MutationContract {
        MutationContract {
            base_revision: RepoRevision("sha".to_owned()),
            plan_revision: RevisionId::new(2),
            task_id: TaskId::new(task),
            allowed_paths: allowed.to_vec(),
            forbidden_paths: Vec::new(),
        }
    }

    // The exact payload shape `PlanJobBridge::admit_ready_nodes` writes.
    fn plan_node_input(
        task: Option<&str>,
        contract: &MutationContract,
    ) -> TestResult<serde_json::Value> {
        let contract_value = serde_json::to_value(contract).map_err(ctx("serialize contract"))?;
        let mut object = serde_json::Map::new();
        object.insert("plan_id".to_owned(), serde_json::json!("p-test"));
        if let Some(task) = task {
            object.insert("task_id".to_owned(), serde_json::json!(task));
        }
        object.insert("plan_revision".to_owned(), serde_json::json!(2));
        object.insert("assignment_attempt".to_owned(), serde_json::json!(0));
        object.insert("contract".to_owned(), contract_value);
        object.insert("objective".to_owned(), serde_json::json!("do the thing"));
        object.insert("acceptance_criteria".to_owned(), serde_json::json!([]));
        object.insert("read_scope".to_owned(), serde_json::json!(["src"]));
        object.insert("write_scope".to_owned(), serde_json::json!(["src/lib.rs"]));
        object.insert("forbidden_scope".to_owned(), serde_json::json!([]));
        Ok(serde_json::Value::Object(object))
    }

    // Die Einreicher-Menge passend zu `ready_record` (Operator `operator`).
    fn operator_submitters() -> Arc<BTreeSet<String>> {
        Arc::new(BTreeSet::from(["operator".to_owned()]))
    }

    // Worker-Kontext mit Temp-Home (`harw_home::ensure_home`) und Temp-cwd
    // unter `root`; Transkripte liegen direkt unter `root`.
    fn job_context(root: &Path) -> TestResult<Arc<JobWorkerContext>> {
        Ok(Arc::new(JobWorkerContext {
            transcript_root: root.to_path_buf(),
            configured_submitters: operator_submitters(),
            runtime_root: Some(runtime_root_under(root)?),
            knowledge: None,
            verify_runner: None,
        }))
    }

    // Legt Home und cwd der Job-Runtime unter `root` an.
    fn runtime_root_under(root: &Path) -> TestResult<JobRuntimeRoot> {
        let home = root.join("runtime-home");
        let cwd = root.join("runtime-cwd");
        harw_home::ensure_home(&home).map_err(ctx("scaffold home"))?;
        std::fs::create_dir_all(&cwd).map_err(ctx("create cwd"))?;
        Ok(JobRuntimeRoot { home, cwd })
    }

    fn plan_services(root: &Path, permissions: &[Permission]) -> TestResult<Arc<PlanNodeServices>> {
        let plan: Arc<dyn PlanStore> = Arc::new(InMemoryPlanStore::new());
        Ok(Arc::new(PlanNodeServices::new(
            plan,
            sandbox_with(root, permissions)?,
            "test-runtime".to_owned(),
        )))
    }

    // ── Kind dispatch ─────────────────────────────────────────────────────

    #[test]
    fn test_is_supported_kind_accepts_plan_node_and_rejects_other_custom_kinds() {
        assert!(is_supported_kind(&JobKind::Worker));
        assert!(is_supported_kind(&JobKind::Dream));
        assert!(is_supported_kind(&JobKind::Custom(
            PLAN_NODE_JOB_KIND.to_owned()
        )));
        assert!(!is_supported_kind(&JobKind::Custom(
            "etwas-anderes".to_owned()
        )));
        assert!(!is_supported_kind(&JobKind::Custom(String::new())));
        let released = JobKind::Custom(RELEASED_SOURCE_JOB_KIND.to_owned());
        assert!(is_supported_kind(&released));
        assert!(needs_assembly(&released));
        // `harw_job_runtime::lanes::profile` führt dasselbe Literal.
        assert_eq!(RELEASED_SOURCE_JOB_KIND, "released_source_work");
    }

    #[tokio::test]
    async fn reserved_jobs_without_host_never_enter_prompt_or_claim() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let provider = Arc::new(RecordingModelProvider::new());
        let services = WorkerServices::new(
            Arc::clone(&store), Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>, None, job_context(temp.path())?,
        );
        let mut lane = WorkDriverLane::new(1);
        for (index, kind) in [
            JobKind::FRONTEND_PROJECTION, "frontend.projection.v10", "frontend.build",
            JobKind::ASSIGNED_READ, "assigned-read.v2", JobKind::PYTHON_REVIEWED, "python.exec", "py3.run", "nodejs.eval",
        ].into_iter().enumerate() {
            let record = ready_record_of_kind(
                &format!("reserved-{index}"), JobKind::Custom(kind.to_owned()),
                serde_json::json!({"prompt": "must not run", "approved": true}),
            )?;
            assert!(!is_supported_kind(&record.job.kind));
            admit(&store, &record)?;
            assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
            assert_eq!(store.get(&record.job.id).map_err(ctx("unchanged job"))?, record);
        }
        assert!(provider.recorded().is_empty());
        Ok(())
    }

    #[cfg(all(unix, feature = "frontend-projection-worker"))]
    #[tokio::test]
    async fn reviewed_registry_binds_boot_handles_reviewer_revision_and_shutdown() -> TestResult {
        let temp = temp_dir()?;
        let root = temp.path().canonicalize().map_err(ctx("root"))?;
        let store = Arc::new(JobStore::new(&root));
        let knowledge = Arc::new(harw_knowledge::KnowledgeStore::new(&harw_home::knowledge_dir(&root)));
        let human = harw_types::Principal::trusted_ingress(
            harw_types::PrincipalKind::Human, "local-tui", harw_types::IngressSurface::Tui,
            harw_types::PermissionTier::Operator,
        );
        let mut row = ready_record_of_kind("reviewed", JobKind::Custom(JobKind::FRONTEND_PROJECTION.into()),
            serde_json::json!({"frontend_review_v1":harw_types::ContentDigest::of(b"test")}))?;
        row.scope = JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("workspace"),
            ApprovalActor::Operator { id: "local-tui".into() });
        row.job.budget = Budget {
            max_tokens: Some(0), max_tool_calls: Some(0), max_wall: Some(SignedDuration::from_secs(8)),
        };
        admit(&store, &row)?;
        let (owners, offers) = reviewed::ReviewedOwners::bind(Arc::clone(&store), Arc::clone(&knowledge))
            .map_err(TestError::Unexpected)?;
        let mut context = job_context(&root)?;
        Arc::get_mut(&mut context).ok_or(TestError::Missing("context"))?.knowledge =
            Some(Arc::clone(&knowledge));
        let provider = Arc::new(RecordingModelProvider::new());
        let mut services = WorkerServices::new(
            Arc::clone(&store), Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>, None, context,
        );
        assert!(owners.bound_to(&services));
        assert!(!owners.matches_profile(&Arc::new(JobStore::new(&root)), &knowledge));
        assert!(!owners.matches_profile(&store,
            &Arc::new(harw_knowledge::KnowledgeStore::new(&harw_home::knowledge_dir(&root)))));
        let (_shutdown, live) = watch::channel(false);
        services.projection = Some(owners.projection_slot(live));
        let runner = harw_job_runtime::RunnerId::new("reviewed").map_err(ctx("runner"))?;
        let offer = |principal: &harw_types::Principal, expected: StoredJob| offers.offer_projection(
            principal, expected, runner.clone(), SignedDuration::from_secs(5), move |_consume| {},
        );
        assert!(offer(&human.child_of("model"), row.clone()).is_err());
        let other_user = harw_types::Principal::trusted_ingress(
            harw_types::PrincipalKind::Human, "uid:7", harw_types::IngressSurface::Tui,
            harw_types::PermissionTier::Operator,
        );
        // Same channel label does not make two humans interchangeable.
        assert_eq!(human.approval_actor(), other_user.approval_actor());
        assert!(offer(&other_user, row.clone()).is_err());
        let mut stale = row.clone();
        stale.revision += 1;
        assert!(offer(&human, stale.clone()).is_err());
        assert!(offer(&human, row.clone()).is_ok());
        assert!(offer(&human, row.clone()).is_err());
        assert!(!offers.withdraw(&stale));
        assert!(offers.withdraw(&row));
        assert!(!offers.withdraw(&row));
        assert!(offer(&human, row.clone()).is_ok());
        let mut lane = WorkDriverLane::new(1);
        assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
        assert_eq!(store.get(&row.job.id).map_err(ctx("unchanged"))?, row);
        assert!(!offers.withdraw(&row));
        drop(owners);
        assert!(offer(&human, row).is_err());
        assert!(provider.recorded().is_empty());
        Ok(())
    }

    #[cfg(feature = "frontend-projection-worker")]
    #[tokio::test]
    async fn projection_offer_is_exact_one_shot_and_cannot_report_its_own_success() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let provider = Arc::new(RecordingModelProvider::new());
        let mut services = WorkerServices::new(
            Arc::clone(&store), Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>, None, job_context(temp.path())?,
        );
        let kind = JobKind::Custom(JobKind::FRONTEND_PROJECTION.to_owned());
        let row = ready_record_of_kind("projection", kind, serde_json::json!({}))?;
        admit(&store, &row)?;
        let calls = Arc::new(AtomicUsize::new(0));
        let (_shutdown, live) = watch::channel(false);
        let offer = |expected: StoredJob, jobs: Arc<JobStore>| -> TestResult<projection::Slot> {
            let count = Arc::clone(&calls);
            let host = projection::Registration {
                store: jobs, expected,
                runner: harw_job_runtime::RunnerId::new("test-host").map_err(ctx("runner"))?,
                lease_ttl: SignedDuration::from_secs(5),
                offer: Box::new(move |_consume| { count.fetch_add(1, Ordering::SeqCst); }),
            };
            Ok(projection::Slot::new(host, live.clone()))
        };
        let mut lane = WorkDriverLane::new(1);
        let mut stale = row.clone();
        stale.revision += 1;
        services.projection = Some(offer(stale, Arc::clone(&store))?);
        assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
        services.projection = Some(offer(row.clone(), Arc::new(JobStore::new(temp.path())))?);
        assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        services.projection = Some(offer(row.clone(), Arc::clone(&store))?);
        assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
        assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.get(&row.job.id).map_err(ctx("unclaimed"))?, row);
        assert!(provider.recorded().is_empty());
        Ok(())
    }

    /// Eine Umhüllung, die nicht gelesen werden kann, ist weder ein Prompt noch
    /// ein gewöhnlicher Job.
    #[tokio::test]
    async fn malformed_released_work_stays_ready_and_fails_once_claimed() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let record = ready_record_of_kind(
            "released-bad",
            JobKind::Custom(RELEASED_SOURCE_JOB_KIND.to_owned()),
            serde_json::json!({"prompt": "must not run as an ordinary prompt"}),
        )?;
        admit(&store, &record)?;
        let provider = Arc::new(RecordingModelProvider::new());
        let services = WorkerServices::new(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            None,
            job_context(temp.path())?,
        );

        let mut lane = WorkDriverLane::new(1);
        assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
        assert_eq!(lane.drain().await, 0);
        assert_eq!(store.get(&record.job.id).map_err(ctx("ready job"))?, record);

        assert!(
            services
                .run_one(record.job.id.clone(), record.input.clone(), None)
                .await
        );
        assert_eq!(
            completion_of(&store, "released-bad")?,
            JobOutcome::Failed {
                reason: MALFORMED_RELEASED_WORK.to_owned()
            }
        );
        assert!(provider.recorded().is_empty());
        Ok(())
    }

    #[test]
    fn test_is_supported_kind_accepts_the_telegram_work_request_kind() {
        let telegram =
            JobKind::Custom(harw_channel_telegram::TELEGRAM_WORK_REQUEST_JOB_KIND.to_owned());
        assert!(is_supported_kind(&telegram));
        assert!(is_telegram_work_kind(&telegram));
        assert!(!is_plan_node_kind(&telegram));
        assert!(!is_telegram_work_kind(&JobKind::Worker));
        assert!(!is_telegram_work_kind(&JobKind::Custom(
            PLAN_NODE_JOB_KIND.to_owned()
        )));
        assert!(!is_telegram_work_kind(&JobKind::Custom(
            "telegram_work_request".to_owned()
        )));
    }

    // ── Telegram work requests ────────────────────────────────────────────

    fn telegram_kind() -> JobKind {
        JobKind::Custom(harw_channel_telegram::TELEGRAM_WORK_REQUEST_JOB_KIND.to_owned())
    }

    // Die exakte Eingabe, die der Launcher über `encode_payload` erzeugt.
    fn telegram_input(task: &str) -> TestResult<serde_json::Value> {
        let payload = crate::telegram_launcher::TelegramWorkPayload {
            work_id: "wr-1".to_owned(),
            task: task.to_owned(),
            requested_by: "telegram:peer-1".to_owned(),
        };
        let bytes =
            crate::telegram_launcher::encode_payload(&payload).map_err(ctx("encode payload"))?;
        serde_json::from_slice(&bytes).map_err(ctx("payload as json value"))
    }

    // Ein Telegram-Auftrag mit `ChannelPeer`-Einreicher, wie ihn der Launcher
    // zulässt.
    fn telegram_record(id: &str, input: serde_json::Value) -> TestResult<StoredJob> {
        let mut record = ready_record_of_kind(id, telegram_kind(), input)?;
        record.scope = JobScope::new(
            TenantId::from_str("tenant"),
            WorkspaceId::from_str("workspace"),
            ApprovalActor::ChannelPeer {
                channel: harw_types::ChannelId::from_str("telegram"),
                peer: harw_types::PeerId::from_str("peer-1"),
            },
        );
        Ok(record)
    }

    #[test]
    fn test_telegram_payload_from_input_rejects_malformed_payloads() -> TestResult {
        for input in [
            serde_json::json!({"unexpected": true}),
            serde_json::json!("not json"),
            serde_json::json!(42),
            telegram_input("   ")?,
        ] {
            assert_eq!(
                telegram_payload_from_input(&input),
                Err(MALFORMED_TELEGRAM_PAYLOAD.to_owned())
            );
        }
        let payload = telegram_payload_from_input(&telegram_input("  fix it  ")?)
            .map_err(TestError::Unexpected)?;
        assert_eq!(payload.task, "fix it");
        Ok(())
    }

    #[tokio::test]
    async fn test_telegram_work_job_with_malformed_payload_fails_without_model_call() -> TestResult
    {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &telegram_record("tg-bad", serde_json::json!({"prompt": "hello"}))?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            None,
            job_context(temp.path())?,
        )
        .await;
        assert_eq!(completed, 1);
        assert!(provider.recorded().is_empty());
        assert_eq!(
            completion_of(&store, "tg-bad")?,
            JobOutcome::Failed {
                reason: MALFORMED_TELEGRAM_PAYLOAD.to_owned()
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_telegram_work_job_runs_the_task_as_a_prompt_turn() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(&store, &telegram_record("tg-ok", telegram_input("hello")?)?)?;
        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::new(EchoModelProvider::new("telegram done")),
            None,
            job_context(temp.path())?,
        )
        .await;
        assert_eq!(completed, 1);
        let JobOutcome::Succeeded { result } = completion_of(&store, "tg-ok")? else {
            return Err(TestError::Unexpected(
                "approved telegram work job should durably succeed".into(),
            ));
        };
        assert_eq!(result["assistant"], "telegram done");
        Ok(())
    }

    #[test]
    fn test_is_plan_node_kind_matches_only_the_plan_node_discriminator() {
        assert!(is_plan_node_kind(&JobKind::Custom(
            PLAN_NODE_JOB_KIND.to_owned()
        )));
        assert!(!is_plan_node_kind(&JobKind::Worker));
        assert!(!is_plan_node_kind(&JobKind::Custom("plan_node".to_owned())));
    }

    // ── Payload parsing ───────────────────────────────────────────────────

    #[test]
    fn test_plan_node_payload_parse_rejects_a_missing_task_id() -> TestResult {
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let result = PlanNodePayload::parse(&plan_node_input(None, &contract)?);
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "a payload without 'task_id' must not parse".into(),
            ));
        };
        assert!(error.contains("task_id"), "unclear message: {error}");
        assert!(error.contains("missing"), "unclear message: {error}");
        Ok(())
    }

    #[test]
    fn test_plan_node_payload_rejects_missing_or_invalid_assignment_attempt() -> TestResult {
        let contract = contract_for("t-1", &[]);
        for value in [
            None,
            Some(serde_json::json!(-1)),
            Some(serde_json::json!(4294967296_u64)),
            Some(serde_json::json!("0")),
        ] {
            let mut input = plan_node_input(Some("t-1"), &contract)?;
            let object = input.as_object_mut().ok_or(TestError::Missing("object"))?;
            object.remove("assignment_attempt");
            if let Some(value) = value {
                object.insert("assignment_attempt".to_owned(), value);
            }
            assert!(PlanNodePayload::parse(&input).is_err());
        }
        Ok(())
    }

    #[test]
    fn test_plan_node_payload_rejects_nonlegacy_dispatch_owner() -> TestResult {
        let contract = contract_for("t-1", &[]);
        for owner in [
            serde_json::json!({"kind": "work_driver_prerequisite", "parent_work_id": "parent", "parent_lease_epoch": 1}),
            serde_json::json!({"kind": "unknown"}),
            serde_json::Value::Null,
            serde_json::json!({"kind": "legacy_plan_jobs", "parent_work_id": "forged"}),
        ] {
            let mut input = plan_node_input(Some("t-1"), &contract)?;
            input
                .as_object_mut()
                .ok_or(TestError::Missing("object"))?
                .insert("dispatch_owner".to_owned(), owner);
            assert!(
                PlanNodePayload::parse(&input).is_err(),
                "owner must not authorize legacy execution"
            );
        }
        Ok(())
    }

    #[test]
    fn test_plan_node_payload_parse_accepts_a_bridge_payload() -> TestResult {
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let payload = PlanNodePayload::parse(&plan_node_input(Some("t-1"), &contract)?)
            .map_err(ctx("bridge payload must parse"))?;
        assert_eq!(payload.task_id, TaskId::new("t-1"));
        assert_eq!(payload.plan_id, "p-test");
        assert_eq!(payload.plan_revision, 2);
        assert_eq!(payload.assignment_attempt, 0);
        assert_eq!(payload.objective, "do the thing");
        assert_eq!(payload.write_scope, vec!["src/lib.rs".to_owned()]);
        assert_eq!(payload.contract.allowed_paths.len(), 1);
        Ok(())
    }

    #[test]
    fn test_plan_node_payload_parse_rejects_a_contract_for_another_task() -> TestResult {
        let contract = contract_for("t-other", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let result = PlanNodePayload::parse(&plan_node_input(Some("t-1"), &contract)?);
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "a contract naming another task must not parse".into(),
            ));
        };
        assert!(error.contains("t-other"), "unclear message: {error}");
        Ok(())
    }

    #[test]
    fn test_plan_node_payload_parse_rejects_a_non_object_input() -> TestResult {
        let result = PlanNodePayload::parse(&serde_json::json!("just a string"));
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "a non-object payload must not parse".into(),
            ));
        };
        assert!(error.contains("object"), "unclear message: {error}");
        Ok(())
    }

    // ── Authority derivation ──────────────────────────────────────────────

    #[test]
    fn test_derive_plan_node_sandbox_reduces_to_read_and_write_only() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[
                Permission::ReadWorkspace,
                Permission::WriteWorkspace,
                Permission::ExecuteProcess,
                Permission::NetworkAccess,
            ],
        )?;
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);

        let derived = derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Coding, true)
            .map_err(ctx("derivation must succeed"))?;

        assert!(derived.permissions().contains(Permission::ReadWorkspace));
        assert!(derived.permissions().contains(Permission::WriteWorkspace));
        assert!(!derived.permissions().contains(Permission::ExecuteProcess));
        assert!(!derived.permissions().contains(Permission::NetworkAccess));
        assert!(derived.ensure_child_of(&inherited).is_ok());
        assert!(!derived.write_scope().is_workspace());
        assert!(derived.write_scope().allows_path(Path::new("src/lib.rs")));
        assert!(!derived.write_scope().allows_path(Path::new("Cargo.toml")));
        Ok(())
    }

    #[test]
    fn legacy_plan_directory_contract_cannot_widen_to_workspace() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;
        let contract = contract_for("legacy", &[PathRule::DirectoryPrefix("src".to_owned())]);
        assert!(derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Coding, true).is_err());
        Ok(())
    }

    #[test]
    fn writable_plan_nodes_reject_non_exact_contract_rules() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;
        let inherited = inherited.restrict(
            &PermissionRequest::from_permissions(inherited.permissions().iter()).with_write_scope(
                harw_authority::FileWriteScope::exact_files(["src/lib.rs"])
                    .map_err(ctx("exact scope"))?,
            ),
        );
        let exact_contract = contract_for("exact", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let exact =
            derive_plan_node_sandbox(&inherited, &exact_contract, PlanNodeKind::Coding, true)
                .map_err(ctx("explicit exact contract"))?;
        assert!(!exact.write_scope().is_workspace());
        assert!(exact.write_scope().allows_path(Path::new("src/lib.rs")));
        assert!(!exact.write_scope().allows_path(Path::new("Cargo.toml")));
        let payload = PlanNodePayload::parse(&plan_node_input(Some("exact"), &exact_contract)?)
            .map_err(ctx("explicit exact payload"))?;
        let (_, narrowing) = plan_node_narrowing(&payload, PlanNodeKind::Coding, &exact);
        assert_eq!(narrowing.registry_profile, RegistryProfile::WorkspaceEdit);
        assert_eq!(narrowing.write_scope, exact.write_scope().clone());
        for rule in [
            PathRule::DirectoryPrefix("src".to_owned()),
            PathRule::Glob("src/*.rs".to_owned()),
            PathRule::ExtensionSuffix(".rs".to_owned()),
        ] {
            let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned()), rule]);
            assert!(
                derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Coding, true)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn test_derive_plan_node_sandbox_without_write_scope_keeps_only_read() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;
        let contract = contract_for("t-1", &[]);

        let derived = derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Coding, false)
            .map_err(ctx("derivation must succeed"))?;
        assert!(derived.permissions().contains(Permission::ReadWorkspace));
        assert!(!derived.permissions().contains(Permission::WriteWorkspace));
        Ok(())
    }

    #[test]
    fn test_derive_plan_node_sandbox_rejects_a_write_scope_beyond_the_inherited_sandbox()
    -> TestResult {
        let dir = temp_dir()?;
        // The job may only read; the contract demands writing.
        let inherited = sandbox_with(dir.path(), &[Permission::ReadWorkspace])?;
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);

        let result = derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Coding, true);
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "a contract may never widen the inherited sandbox".into(),
            ));
        };
        assert!(error.contains("WriteWorkspace"), "unclear message: {error}");
        Ok(())
    }

    #[test]
    fn test_derive_plan_node_sandbox_rejects_a_write_scope_escaping_the_workspace() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;
        for escaping in [
            PathRule::Exact("../outside.rs".to_owned()),
            PathRule::DirectoryPrefix("/etc".to_owned()),
            PathRule::Glob("~/secrets/**".to_owned()),
            PathRule::Exact("   ".to_owned()),
        ] {
            let pattern = rule_pattern(&escaping).to_owned();
            let contract = contract_for("t-1", &[escaping]);
            let result =
                derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Coding, true);
            let Err(error) = result else {
                return Err(TestError::Unexpected(format!(
                    "write scope '{pattern}' must be rejected"
                )));
            };
            assert!(
                error.contains("leaves the workspace"),
                "unclear message for '{pattern}': {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_derive_plan_node_sandbox_research_node_drops_write() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;
        // The contract asks for writing, but a research node never writes.
        let contract = contract_for("t-1", &[PathRule::DirectoryPrefix("src".to_owned())]);

        let derived = derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Research, true)
            .map_err(ctx("derivation must succeed"))?;
        assert!(derived.permissions().contains(Permission::ReadWorkspace));
        assert!(!derived.permissions().contains(Permission::WriteWorkspace));
        assert!(derived.ensure_child_of(&inherited).is_ok());
        Ok(())
    }

    #[test]
    fn test_derive_plan_node_sandbox_never_exceeds_inherited() -> TestResult {
        let dir = temp_dir()?;
        let inherited = sandbox_with(
            dir.path(),
            &[
                Permission::ReadWorkspace,
                Permission::WriteWorkspace,
                Permission::ExecuteProcess,
                Permission::NetworkAccess,
                Permission::ReadSecrets,
            ],
        )?;
        let kinds = [
            PlanNodeKind::Research,
            PlanNodeKind::Explore,
            PlanNodeKind::Analysis,
            PlanNodeKind::Synthesis,
            PlanNodeKind::Contract,
            PlanNodeKind::Coding,
            PlanNodeKind::Integration,
            PlanNodeKind::Verification,
            PlanNodeKind::Docs,
            PlanNodeKind::Composite,
        ];
        let write_contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let read_contract = contract_for("t-1", &[]);
        for kind in kinds {
            for may_write in [false, true] {
                for contract in [&write_contract, &read_contract] {
                    let derived = derive_plan_node_sandbox(&inherited, contract, kind, may_write)
                        .map_err(ctx("derivation must succeed"))?;
                    assert!(
                        derived.permissions().is_subset_of(inherited.permissions()),
                        "{kind:?}/{may_write}: result exceeds the inherited sandbox"
                    );
                    assert!(derived.ensure_child_of(&inherited).is_ok());
                    assert_eq!(derived.workspace(), inherited.workspace());
                    assert!(derived.network_scope().is_empty());
                    for forbidden in [
                        Permission::ExecuteProcess,
                        Permission::NetworkAccess,
                        Permission::ReadSecrets,
                    ] {
                        assert!(
                            !derived.permissions().contains(forbidden),
                            "{kind:?}/{may_write}: {forbidden:?} must never survive"
                        );
                    }
                    let writes = derived.permissions().contains(Permission::WriteWorkspace);
                    let expected = may_write
                        && !contract.allowed_paths.is_empty()
                        && profile_for_node_kind(kind, true) == RegistryProfile::WorkspaceEdit;
                    assert_eq!(writes, expected, "{kind:?}/{may_write}: write mismatch");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn test_contract_permission_ceiling_names_only_workspace_permissions() {
        let with_write = contract_permission_ceiling(&contract_for(
            "t-1",
            &[PathRule::Exact("src/lib.rs".to_owned())],
        ));
        let granted: Vec<Permission> = with_write.iter().collect();
        assert_eq!(
            granted,
            vec![Permission::ReadWorkspace, Permission::WriteWorkspace]
        );

        let read_only = contract_permission_ceiling(&contract_for("t-1", &[]));
        assert_eq!(
            read_only.iter().collect::<Vec<_>>(),
            vec![Permission::ReadWorkspace]
        );
    }

    #[test]
    fn test_profile_for_node_kind_separates_coding_from_research() {
        assert_eq!(
            profile_for_node_kind(PlanNodeKind::Coding, true),
            RegistryProfile::WorkspaceEdit
        );
        assert_eq!(
            profile_for_node_kind(PlanNodeKind::Docs, true),
            RegistryProfile::WorkspaceEdit
        );
        // Without write authority even a coding node stays read-only.
        assert_eq!(
            profile_for_node_kind(PlanNodeKind::Coding, false),
            RegistryProfile::ReadOnlyExplore
        );
        assert_eq!(
            profile_for_node_kind(PlanNodeKind::Research, true),
            RegistryProfile::ReadOnlyExplore
        );
        assert_eq!(
            profile_for_node_kind(PlanNodeKind::Analysis, true),
            RegistryProfile::ReadOnlyExplore
        );
    }

    // ── Approval handling ─────────────────────────────────────────────────

    #[test]
    fn test_paused_turn_outcome_fails_a_plan_node_on_awaiting_approval() -> TestResult {
        let paused = TurnOutcome::AwaitingApproval {
            call_id: ToolCallId::from_str("call-1"),
            request: ItemId::from_str("item-1"),
        };
        let JobOutcome::Failed { reason } = paused_turn_outcome(&paused, PauseDisposition::Failed)
        else {
            return Err(TestError::Unexpected(
                "an approval request must fail a plan-node job".into(),
            ));
        };
        assert!(reason.contains("call-1"), "unclear message: {reason}");
        assert!(reason.contains("no user"), "unclear message: {reason}");
        Ok(())
    }

    #[test]
    fn test_paused_turn_outcome_fails_a_plan_node_on_awaiting_child() {
        let paused = TurnOutcome::AwaitingChild {
            child: SessionId::from_str("child-1"),
            call_id: ToolCallId::from_str("call-2"),
            role: "worker".to_owned(),
        };
        assert!(matches!(
            paused_turn_outcome(&paused, PauseDisposition::Failed),
            JobOutcome::Failed { .. }
        ));
    }

    #[test]
    fn test_paused_turn_outcome_blocks_a_prompt_job_on_awaiting_approval() {
        let paused = TurnOutcome::AwaitingApproval {
            call_id: ToolCallId::from_str("call-3"),
            request: ItemId::from_str("item-3"),
        };
        assert!(matches!(
            paused_turn_outcome(&paused, PauseDisposition::Blocked),
            JobOutcome::Blocked { .. }
        ));
    }

    // ── Patch admission (Befund K36) ─────────────────────────────────────

    #[test]
    fn test_snapshot_workspace_finds_every_file_below_the_root() -> TestResult {
        let temp = temp_dir()?;
        let workspace_root = temp.path().to_path_buf();
        std::fs::create_dir_all(workspace_root.join("src")).map_err(ctx("create src"))?;
        std::fs::write(workspace_root.join("src/lib.rs"), "fn main() {}")
            .map_err(ctx("write lib.rs"))?;
        std::fs::write(workspace_root.join("outside.rs"), "// unrelated")
            .map_err(ctx("write outside.rs"))?;

        let snapshot = snapshot_workspace(&workspace_root);
        assert_eq!(
            snapshot.keys().cloned().collect::<Vec<_>>(),
            vec!["outside.rs".to_owned(), "src/lib.rs".to_owned()],
            "der ganze Workspace muss erfasst werden, nicht nur die erlaubten Pfade \
             (Befund K36: vollständige Erkennung unabhängig von Autorisierung)"
        );
        Ok(())
    }

    #[test]
    fn test_snapshot_workspace_of_a_missing_root_is_empty() -> TestResult {
        let temp = temp_dir()?;
        let missing = temp.path().join("does-not-exist");
        assert!(snapshot_workspace(&missing).is_empty());
        Ok(())
    }

    #[test]
    fn test_diff_snapshots_detects_added_modified_and_deleted_files() {
        let mut before = BTreeMap::new();
        before.insert(
            "src/kept.rs".to_owned(),
            FileFingerprint {
                len: 10,
                modified: SystemTime::UNIX_EPOCH,
            },
        );
        before.insert(
            "src/gone.rs".to_owned(),
            FileFingerprint {
                len: 5,
                modified: SystemTime::UNIX_EPOCH,
            },
        );
        let mut after = BTreeMap::new();
        after.insert(
            "src/kept.rs".to_owned(),
            FileFingerprint {
                len: 11,
                modified: SystemTime::UNIX_EPOCH,
            },
        );
        after.insert(
            "src/new.rs".to_owned(),
            FileFingerprint {
                len: 3,
                modified: SystemTime::UNIX_EPOCH,
            },
        );

        let diff = diff_snapshots(RepoRevision("sha".to_owned()), &before, &after);
        assert_eq!(diff.base_revision, RepoRevision("sha".to_owned()));
        assert_eq!(diff.files.len(), 3, "added + modified + deleted");
        assert!(diff.files.contains(&PatchFile {
            path: "src/kept.rs".to_owned(),
            source_path: None,
            change: FileChange::Modified,
        }));
        assert!(diff.files.contains(&PatchFile {
            path: "src/new.rs".to_owned(),
            source_path: None,
            change: FileChange::Added,
        }));
        assert!(diff.files.contains(&PatchFile {
            path: "src/gone.rs".to_owned(),
            source_path: None,
            change: FileChange::Deleted,
        }));
    }

    #[test]
    fn test_diff_snapshots_reports_no_files_for_an_unchanged_snapshot() {
        let mut snapshot = BTreeMap::new();
        snapshot.insert(
            "src/lib.rs".to_owned(),
            FileFingerprint {
                len: 1,
                modified: SystemTime::UNIX_EPOCH,
            },
        );
        let diff = diff_snapshots(RepoRevision("sha".to_owned()), &snapshot, &snapshot);
        assert!(diff.files.is_empty());
    }

    #[test]
    fn test_describe_violations_formats_each_violation_kind() {
        let violations = vec![
            ScopeViolation::OutsideAllowed {
                path: "src/outside.rs".to_owned(),
            },
            ScopeViolation::Forbidden {
                path: "src/secret.rs".to_owned(),
                rule: PathRule::Exact("src/secret.rs".to_owned()),
            },
            ScopeViolation::BaseRevisionMismatch {
                contract: RepoRevision("expected".to_owned()),
                patch: RepoRevision("actual".to_owned()),
            },
        ];
        let message = describe_violations(&violations);
        assert!(message.contains("src/outside.rs"));
        assert!(message.contains("src/secret.rs"));
        assert!(message.contains("expected"));
        assert!(message.contains("actual"));
    }

    #[test]
    fn test_enforce_patch_admission_passes_through_a_non_succeeded_outcome() -> TestResult {
        let temp = temp_dir()?;
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let outcome = JobOutcome::Blocked {
            reason: "irrelevant".to_owned(),
        };
        let result = enforce_patch_admission(&contract, temp.path(), &BTreeMap::new(), outcome);
        assert!(matches!(result, JobOutcome::Blocked { reason } if reason == "irrelevant"));
        Ok(())
    }

    #[test]
    fn test_enforce_patch_admission_admits_a_write_inside_scope() -> TestResult {
        let temp = temp_dir()?;
        let workspace_root = temp.path().to_path_buf();
        std::fs::create_dir_all(workspace_root.join("src")).map_err(ctx("create src"))?;
        let contract = contract_for("t-1", &[PathRule::DirectoryPrefix("src".to_owned())]);
        let before = snapshot_workspace(&workspace_root);

        std::fs::write(workspace_root.join("src/lib.rs"), "fn main() {}")
            .map_err(ctx("write lib.rs"))?;

        let outcome = JobOutcome::Succeeded {
            result: serde_json::json!({"assistant": "done"}),
        };
        let result = enforce_patch_admission(&contract, &workspace_root, &before, outcome);
        assert!(
            matches!(result, JobOutcome::Succeeded { .. }),
            "ein Schreibvorgang innerhalb des Vertrags darf nicht abgelehnt werden: {result:?}"
        );
        Ok(())
    }

    #[test]
    fn test_enforce_patch_admission_rejects_a_write_outside_scope() -> TestResult {
        let temp = temp_dir()?;
        let workspace_root = temp.path().to_path_buf();
        std::fs::create_dir_all(workspace_root.join("src")).map_err(ctx("create src"))?;
        // Nur `src/lib.rs` ist erlaubt; der Schnappschuss deckt trotzdem den
        // ganzen Workspace ab (Befund K36), sonst bliebe ein Schreibvorgang
        // außerhalb der erlaubten Datei unsichtbar.
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let before = snapshot_workspace(&workspace_root);

        std::fs::write(workspace_root.join("src/rogue.rs"), "// nope")
            .map_err(ctx("write rogue.rs"))?;

        let outcome = JobOutcome::Succeeded {
            result: serde_json::json!({"assistant": "done"}),
        };
        let result = enforce_patch_admission(&contract, &workspace_root, &before, outcome);
        let JobOutcome::Failed { reason } = result else {
            return Err(TestError::Unexpected(
                "ein Verstoß gegen den Mutationsvertrag muss den Job scheitern lassen".into(),
            ));
        };
        assert!(
            reason.contains("rogue.rs"),
            "der typisierte Verstoß muss im Grund benannt sein: {reason}"
        );
        Ok(())
    }

    // ── Ready-node admission (Befund K37) ────────────────────────────────

    #[test]
    fn test_admit_newly_ready_nodes_admits_a_dependent_after_completion() -> TestResult {
        let temp = temp_dir()?;
        let node_a = harw_plan::plan_node!("t-1", write: ["src/t-1.rs"]);
        let node_b = harw_plan::plan_node!("t-2", deps: ["t-1"], write: ["src/t-2.rs"]);

        let plan = InMemoryPlanStore::new();
        plan.apply(
            PlanAction::Create {
                plan_id: PlanId::new("p-test"),
                goal: "test goal".to_owned(),
            },
            "test",
        )
        .map_err(ctx("create plan"))?;
        let expected_rev = plan.revision();
        plan.apply_batch(
            &PlanId::new("p-test"),
            vec![
                PlanAction::AddNode { node: node_a },
                PlanAction::AddNode { node: node_b },
            ],
            "test",
            expected_rev,
        )
        .map_err(ctx("add nodes"))?;
        let plan: Arc<dyn PlanStore> = Arc::new(plan);

        let jobs = Arc::new(JobStore::new(temp.path()));
        let initial_template = JobAdmissionTemplate::new(
            JobScope::new(
                TenantId::from_str("tenant"),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator {
                    id: "operator".to_owned(),
                },
            ),
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            RepoRevision("sha".to_owned()),
            Timestamp::now(),
        );

        // Nur `t-1` hat keine offenen Dependencies und wird admittiert; `t-2`
        // bleibt vorerst blockiert.
        let admitted = PlanJobBridge::admit_ready_nodes(
            plan.as_ref(),
            jobs.as_ref(),
            &initial_template,
            "test-runtime",
        )
        .map_err(ctx("admit_ready_nodes"))?;
        assert_eq!(admitted.len(), 1);
        let (task, work_id) = admitted[0].clone();
        assert_eq!(task, TaskId::new("t-1"));

        let services = PlanNodeServices::new(
            Arc::clone(&plan),
            sandbox_with(temp.path(), &[Permission::ReadWorkspace])?,
            "test-runtime".to_owned(),
        );
        let admission = ReadyNodeAdmission {
            job_store: Arc::clone(&jobs),
            scope: initial_template.scope.clone(),
            budget: initial_template.budget.clone(),
            retry: initial_template.retry.clone(),
            base_revision: initial_template.base_revision.clone(),
        };

        // Simuliert den erfolgreichen Abschluss des `t-1`-Jobs — genau der
        // Aufruf, den `execute_plan_node_claim` nach einem erfolgreichen Turn
        // macht.
        let live_claim = jobs
            .claim(
                &WorkId::from_str(&work_id),
                &ClaimRequest {
                    worker_id: "callback-test".to_owned(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("callback claim"))?;
        let callback_claim = PlanNodeCallbackClaim {
            jobs: Arc::clone(&jobs),
            token: live_claim.token,
        };
        let outcome = simulate_bridge_callback(
            &services,
            &task,
            &callback_claim,
            0,
            JobOutcome::Succeeded {
                result: serde_json::json!({"assistant": "t-1 done"}),
            },
            &admission,
        );
        assert!(matches!(outcome, JobOutcome::Succeeded { .. }));

        let snapshot = plan.current().map_err(ctx("current"))?;
        let node_a_after = snapshot
            .nodes
            .iter()
            .find(|node| node.id == TaskId::new("t-1"))
            .ok_or(TestError::Missing("t-1 fehlt im Plan"))?;
        assert_eq!(node_a_after.status, PlanNodeStatus::Completed);

        let node_b_after = snapshot
            .nodes
            .iter()
            .find(|node| node.id == TaskId::new("t-2"))
            .ok_or(TestError::Missing("t-2 fehlt im Plan"))?;
        assert_eq!(
            node_b_after.status,
            PlanNodeStatus::InProgress,
            "t-2 muss nach Abschluss von t-1 automatisch admittiert werden"
        );
        let assignment = node_b_after
            .assignment
            .as_ref()
            .ok_or(TestError::Missing("t-2 hat kein Assignment"))?;
        let assigned_job = assignment
            .job
            .clone()
            .ok_or(TestError::Missing("t-2 hat keine Job-Zuweisung"))?;
        jobs.get(&WorkId::from_str(assigned_job.as_str()))
            .map_err(ctx(
                "der für t-2 admittierte Job muss im Job-Speicher stehen",
            ))?;
        Ok(())
    }

    #[test]
    fn test_followup_refuses_prerequisite_unknown_and_missing_source() -> TestResult {
        for owner in [
            serde_json::json!({"kind": "work_driver_prerequisite", "parent_work_id": "parent", "parent_lease_epoch": 1}),
            serde_json::json!({"kind": "unknown"}),
            serde_json::Value::Null,
        ] {
            let temp = temp_dir()?;
            let plan = InMemoryPlanStore::new();
            plan.apply(
                PlanAction::Create {
                    plan_id: PlanId::new("p-test"),
                    goal: "test".into(),
                },
                "test",
            )
            .map_err(ctx("create"))?;
            plan.apply(
                PlanAction::AddNode {
                    node: harw_plan::plan_node!("ready", write: ["src/ready.rs"]),
                },
                "test",
            )
            .map_err(ctx("node"))?;
            let plan: Arc<dyn PlanStore> = Arc::new(plan);
            let revision = plan.revision();
            let services = PlanNodeServices::new(
                Arc::clone(&plan),
                sandbox_with(temp.path(), &[Permission::ReadWorkspace])?,
                "test".into(),
            );
            let jobs = Arc::new(JobStore::new(temp.path()));
            let mut input =
                plan_node_input(Some("source-task"), &contract_for("source-task", &[]))?;
            input
                .as_object_mut()
                .ok_or(TestError::Missing("object"))?
                .insert("dispatch_owner".into(), owner);
            let record =
                ready_record_of_kind("source", JobKind::Custom(PLAN_NODE_JOB_KIND.into()), input)?;
            let admission = ReadyNodeAdmission {
                job_store: Arc::clone(&jobs),
                scope: record.scope.clone(),
                budget: record.job.budget.clone(),
                retry: record.job.retry.clone(),
                base_revision: RepoRevision("sha".into()),
            };
            admit_newly_ready_nodes(&services, &admission, "missing-source");
            assert_eq!(
                plan.revision(),
                revision,
                "missing source must not dispatch"
            );
            admit(
                &jobs,
                &ready_record_of_kind(
                    "malformed-ownerless",
                    JobKind::Custom(PLAN_NODE_JOB_KIND.into()),
                    serde_json::json!({}),
                )?,
            )?;
            admit_newly_ready_nodes(&services, &admission, "malformed-ownerless");
            assert_eq!(
                plan.revision(),
                revision,
                "missing owner must not legitimize malformed source"
            );
            admit(&jobs, &record)?;
            admit_newly_ready_nodes(&services, &admission, "source");
            assert_eq!(
                plan.revision(),
                revision,
                "nonlegacy owner must not dispatch coding"
            );
            assert!(
                plan.current().map_err(ctx("current"))?.nodes[0]
                    .assignment
                    .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn test_admit_newly_ready_nodes_is_best_effort_when_no_node_becomes_ready() -> TestResult {
        // Ein einzelner Knoten ohne Nachfolger: `admit_ready_nodes` meldet
        // `NoReadyNodes` — das darf `report_plan_node_outcome` nicht scheitern
        // lassen, es ist der Normalfall am Ende eines Plans.
        let temp = temp_dir()?;
        let node_a = harw_plan::plan_node!("t-1", write: ["src/t-1.rs"]);
        let plan = InMemoryPlanStore::new();
        plan.apply(
            PlanAction::Create {
                plan_id: PlanId::new("p-test"),
                goal: "test goal".to_owned(),
            },
            "test",
        )
        .map_err(ctx("create plan"))?;
        let expected_rev = plan.revision();
        plan.apply_batch(
            &PlanId::new("p-test"),
            vec![PlanAction::AddNode { node: node_a }],
            "test",
            expected_rev,
        )
        .map_err(ctx("add node"))?;
        let plan: Arc<dyn PlanStore> = Arc::new(plan);

        let jobs = Arc::new(JobStore::new(temp.path()));
        let template = JobAdmissionTemplate::new(
            JobScope::new(
                TenantId::from_str("tenant"),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator {
                    id: "operator".to_owned(),
                },
            ),
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            RepoRevision("sha".to_owned()),
            Timestamp::now(),
        );
        let admitted = PlanJobBridge::admit_ready_nodes(
            plan.as_ref(),
            jobs.as_ref(),
            &template,
            "test-runtime",
        )
        .map_err(ctx("admit_ready_nodes"))?;
        let (task, work_id) = admitted[0].clone();

        let services = PlanNodeServices::new(
            Arc::clone(&plan),
            sandbox_with(temp.path(), &[Permission::ReadWorkspace])?,
            "test-runtime".to_owned(),
        );
        let admission = ReadyNodeAdmission {
            job_store: Arc::clone(&jobs),
            scope: template.scope.clone(),
            budget: template.budget.clone(),
            retry: template.retry.clone(),
            base_revision: template.base_revision.clone(),
        };

        // Darf weder scheitern noch panicken, obwohl kein Folgeknoten bereit
        // wird.
        let live_claim = jobs
            .claim(
                &WorkId::from_str(&work_id),
                &ClaimRequest {
                    worker_id: "callback-test".to_owned(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("callback claim"))?;
        let callback_claim = PlanNodeCallbackClaim {
            jobs: Arc::clone(&jobs),
            token: live_claim.token,
        };
        let outcome = simulate_bridge_callback(
            &services,
            &task,
            &callback_claim,
            0,
            JobOutcome::Succeeded {
                result: serde_json::json!({"assistant": "done"}),
            },
            &admission,
        );
        assert!(matches!(outcome, JobOutcome::Succeeded { .. }));
        Ok(())
    }

    // ── Worker loop ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_run_job_worker_once_completes_a_ready_job_with_durable_assistant_text()
    -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &ready_record("ready-job", serde_json::json!({"prompt": "hello"}))?,
        )?;
        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::new(EchoModelProvider::new("done")),
            None,
            job_context(temp.path())?,
        )
        .await;
        assert_eq!(completed, 1);
        let JobOutcome::Succeeded { result } = completion_of(&store, "ready-job")? else {
            return Err(TestError::Unexpected(
                "ready job should durably succeed".into(),
            ));
        };
        assert_eq!(result["assistant"], "done");
        Ok(())
    }

    #[tokio::test]
    async fn malformed_native_selection_never_enters_the_local_prompt_path() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &ready_record(
                "invalid-native",
                serde_json::json!({
                    "embedded_worker": null,
                    "prompt": "must not run as an ordinary prompt"
                }),
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        run_job_worker_once(
            store.clone(),
            Arc::new(JobExecutionRegistry::new()),
            provider.clone(),
            None,
            job_context(temp.path())?,
        )
        .await;
        assert!(provider.recorded().is_empty());
        assert!(matches!(
            completion_of(&store, "invalid-native")?,
            JobOutcome::Failed { .. }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_run_job_worker_once_blocks_malformed_input_without_calling_model() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &ready_record("bad-input", serde_json::json!({"prompt": "  "}))?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            None,
            job_context(temp.path())?,
        )
        .await;
        assert!(provider.recorded().is_empty());
        assert!(matches!(
            completion_of(&store, "bad-input")?,
            JobOutcome::Blocked { .. }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_run_job_worker_once_blocks_a_plan_node_without_task_id_without_calling_model()
    -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        admit(
            &store,
            &ready_record_of_kind(
                "plan-job",
                JobKind::Custom(PLAN_NODE_JOB_KIND.to_owned()),
                plan_node_input(None, &contract)?,
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        let services = plan_services(
            temp.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;

        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Some(services),
            job_context(temp.path())?,
        )
        .await;

        assert_eq!(completed, 1, "the plan job must reach a terminal state");
        assert!(
            provider.recorded().is_empty(),
            "a malformed plan payload must never reach the model"
        );
        let JobOutcome::Blocked { reason } = completion_of(&store, "plan-job")? else {
            return Err(TestError::Unexpected(
                "a plan job without 'task_id' must block".into(),
            ));
        };
        assert!(reason.contains("task_id"), "unclear message: {reason}");
        Ok(())
    }

    #[tokio::test]
    async fn test_prerequisite_owner_blocks_before_model_without_parent_authority() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        admit(
            &store,
            &ready_record_of_kind(
                "plan-job",
                JobKind::Custom(PLAN_NODE_JOB_KIND.to_owned()),
                {
                    let mut input = plan_node_input(Some("t-1"), &contract)?;
                    input.as_object_mut().ok_or(TestError::Missing("object"))?.insert("dispatch_owner".into(), serde_json::json!({"kind": "work_driver_prerequisite", "parent_work_id": "forged-parent", "parent_lease_epoch": 1}));
                    input
                },
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        let services = plan_services(
            temp.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;

        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Some(services),
            job_context(temp.path())?,
        )
        .await;

        assert_eq!(completed, 1, "the plan job must reach a terminal state");
        assert!(
            provider.recorded().is_empty(),
            "a malformed plan payload must never reach the model"
        );
        let JobOutcome::Blocked { reason } = completion_of(&store, "plan-job")? else {
            return Err(TestError::Unexpected(
                "a prerequisite job must block".into(),
            ));
        };
        assert!(reason.contains("parent-claim"), "unclear message: {reason}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn local_artifact_pin_rejects_another_operator_and_changes_with_revision() -> TestResult {
        let temp = temp_dir()?;
        let root = temp.path().canonicalize().map_err(ctx("canonical root"))?;
        let target = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, &root)
            .map_err(ctx("workspace"))?;
        let scope = |id: &str| JobScope::new(target.workspace().tenant().clone(),
            target.workspace().workspace().clone(), harw_types::ApprovalActor::Operator { id: id.into() });
        let owner = crate::runtime_entry::local_principal(harw_types::IngressSurface::Cli);
        let pin = |id: &str, revision| local_artifact_base(&root, &scope(id), "p", "n", revision);
        assert!(pin("foreign", 1).is_err());
        assert_ne!(pin(owner.id(), 1).map_err(ctx("pin"))?, pin(owner.id(), 2).map_err(ctx("revision"))?);
        Ok(())
    }

    #[test]
    fn real_bridge_claim_is_bound_to_plan_tenant_payload_and_live_epoch() -> TestResult {
        let temp = temp_dir()?;
        let jobs = JobStore::new(temp.path());
        let plan = InMemoryPlanStore::new();
        plan.create_for_tenant(PlanId::new("dispatch"), "scope".into(),
            Some(TenantId::from_str("tenant")), "test").map_err(ctx("create"))?;
        let mut node = harw_plan::testing::base_node("leaf");
        node.write_scope.clear();
        plan.apply(PlanAction::AddNode { node }, "test").map_err(ctx("add"))?;
        plan.apply(PlanAction::SetStatus {
            id: TaskId::new("leaf"), status: PlanNodeStatus::Ready, reason: None,
        }, "test").map_err(ctx("ready"))?;
        let seed = ready_record("fixture", serde_json::json!({}))?;
        let template = JobAdmissionTemplate::new(
            seed.scope, seed.job.budget, seed.job.retry, RepoRevision("base".into()), Timestamp::now(),
        );
        let assigned = PlanJobBridge::admit_ready_nodes(&plan, &jobs, &template, "test")
            .map_err(ctx("admission"))?;
        let (_, work) = assigned.first().ok_or(TestError::Missing("work"))?;
        let id = WorkId::from_str(work);
        let claim = jobs.claim(&id, &ClaimRequest {
            worker_id: "fixture".into(), lease_ttl: SignedDuration::from_secs(60), now: Timestamp::now(),
        }).map_err(ctx("claim"))?;
        let input = jobs.get(&id).map_err(ctx("record"))?.input;
        let payload = PlanNodePayload::parse(&input).map_err(ctx("payload"))?;
        let revision = plan.revision();
        let services = PlanNodeServices::new(Arc::new(plan),
            sandbox_with(temp.path(), &[Permission::ReadWorkspace])?, "test".into());
        let verify = |c, i| verify_plan_dispatch(&services, &jobs, c, &payload, i, revision);
        assert_eq!(verify(&claim, &input), Ok(PlanNodeKind::Coding));
        let mut edited = input.clone();
        edited["objective"] = serde_json::json!("replacement");
        assert!(verify(&claim, &edited).is_err());
        let mut stale = claim.clone();
        stale.token.epoch += 1;
        assert!(verify(&stale, &input).is_err());
        let mut other = claim.clone();
        other.scope = JobScope::new(TenantId::from_str("foreign"), claim.scope.workspace().clone(),
            claim.scope.submitter().clone());
        assert!(verify(&other, &input).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_poller_recovers_bound_pending_plan_job_after_publication_gap() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let plan = InMemoryPlanStore::new();
        plan.create_for_tenant(
            PlanId::new("p-test"), "test".into(), Some(TenantId::from_str("tenant")), "test",
        ).map_err(ctx("create scoped plan"))?;
        let mut node = harw_plan::testing::base_node("t-1");
        node.write_scope.clear();
        node.kind = PlanNodeKind::Coding;
        plan.apply(PlanAction::AddNode { node }, "test").map_err(ctx("add"))?;
        plan.apply(PlanAction::SetStatus {
            id: TaskId::new("t-1"), status: PlanNodeStatus::Ready, reason: None,
        }, "test").map_err(ctx("ready"))?;
        // Build the actual deterministic admission with a second fixture store.
        let staged = JobStore::new(&temp.path().join("admission"));
        let seed = ready_record("seed", serde_json::json!({}))?;
        let template = JobAdmissionTemplate::new(
            seed.scope, seed.job.budget, seed.job.retry, RepoRevision("sha".into()), Timestamp::now(),
        );
        let assigned = PlanJobBridge::admit_ready_nodes(&plan, &staged, &template, "test")
            .map_err(ctx("admit ready"))?;
        let (_, work) = assigned.first().ok_or(TestError::Missing("assigned plan job"))?;
        let mut record = staged.get(&WorkId::from_str(work)).map_err(ctx("staged job"))?;
        record.job.state = JobState::Pending;
        record.revision = 0;
        admit(&store, &record)?;
        let plan: Arc<dyn PlanStore> = Arc::new(plan);
        let services = Arc::new(PlanNodeServices::new(
            Arc::clone(&plan),
            sandbox_with(temp.path(), &[Permission::ReadWorkspace])?,
            "test".to_owned(),
        ));
        // Isolate recovery from first-use scaffold writes: project bootstrap
        // otherwise adds .gitignore during assembly and the empty contract
        // correctly rejects that unrelated write in the patch diff.
        std::fs::write(
            temp.path().join("workspace/.gitignore"),
            format!("{}/\n", harw_home::paths::project_dir_name()),
        )
        .map_err(ctx("initialize ignore rule"))?;
        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::new(EchoModelProvider::new("done")),
            Some(services),
            job_context(temp.path())?,
        )
        .await;
        assert_eq!(completed, 1, "poll must publish and run the staged job");
        let outcome = completion_of(&store, work.as_str())?;
        assert!(matches!(outcome, JobOutcome::Blocked { reason }
            if reason.contains("independent criterion receipt")));
        let current = plan.current().map_err(ctx("current"))?;
        assert_eq!(current.nodes[0].status, PlanNodeStatus::InProgress);
        assert!(current.nodes[0].evidence.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_plan_node_legacy_or_stale_attempt_is_durably_blocked_before_model() -> TestResult
    {
        for attempt in [None, Some(1_u32)] {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let mut input = plan_node_input(Some("t-1"), &contract_for("t-1", &[]))?;
            let object = input.as_object_mut().ok_or(TestError::Missing("object"))?;
            object.remove("assignment_attempt");
            if let Some(attempt) = attempt {
                object.insert("assignment_attempt".to_owned(), serde_json::json!(attempt));
            }
            admit(
                &store,
                &ready_record_of_kind(
                    "stale-plan-job",
                    JobKind::Custom(PLAN_NODE_JOB_KIND.to_owned()),
                    input,
                )?,
            )?;
            let plan = InMemoryPlanStore::new();
            plan.apply(
                PlanAction::Create {
                    plan_id: PlanId::new("p-test"),
                    goal: "test".to_owned(),
                },
                "test",
            )
            .map_err(ctx("create"))?;
            let mut node = harw_plan::testing::base_node("t-1");
            node.assignment = Some(harw_plan::types::Assignment {
                worker: "test".to_owned(),
                attempt: 2,
                job: Some("stale-plan-job".to_owned()),
            });
            plan.apply(PlanAction::AddNode { node }, "test")
                .map_err(ctx("add"))?;
            for status in [PlanNodeStatus::Ready, PlanNodeStatus::InProgress] {
                plan.apply(
                    PlanAction::SetStatus {
                        id: TaskId::new("t-1"),
                        status,
                        reason: None,
                    },
                    "test",
                )
                .map_err(ctx("status"))?;
            }
            let plan: Arc<dyn PlanStore> = Arc::new(plan);
            let revision = plan.revision();
            let services = Arc::new(PlanNodeServices::new(
                Arc::clone(&plan),
                sandbox_with(temp.path(), &[Permission::ReadWorkspace])?,
                "test".to_owned(),
            ));
            let provider = Arc::new(RecordingModelProvider::new());
            assert_eq!(
                run_job_worker_once(
                    Arc::clone(&store),
                    Arc::new(JobExecutionRegistry::new()),
                    Arc::clone(&provider) as Arc<dyn ModelProvider>,
                    Some(services),
                    job_context(temp.path())?
                )
                .await,
                1
            );
            assert!(provider.recorded().is_empty());
            assert_eq!(plan.revision(), revision);
            let JobOutcome::Blocked { reason } = completion_of(&store, "stale-plan-job")? else {
                return Err(TestError::Unexpected(
                    "stale or legacy job must remain durably blocked".to_owned(),
                ));
            };
            if attempt.is_none() {
                assert!(
                    reason.contains("assignment_attempt") && reason.contains("re-admit"),
                    "{reason}"
                );
            } else {
                assert!(reason.contains("attempt differs"), "{reason}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_run_job_worker_once_blocks_a_plan_node_without_plan_services() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        admit(
            &store,
            &ready_record_of_kind(
                "orphan-plan-job",
                JobKind::Custom(PLAN_NODE_JOB_KIND.to_owned()),
                plan_node_input(Some("t-1"), &contract)?,
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());

        run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            None,
            job_context(temp.path())?,
        )
        .await;

        assert!(provider.recorded().is_empty());
        let JobOutcome::Blocked { reason } = completion_of(&store, "orphan-plan-job")? else {
            return Err(TestError::Unexpected(
                "a plan job without plan services must block, never be skipped".into(),
            ));
        };
        assert_eq!(reason, MISSING_PLAN_SERVICES);
        Ok(())
    }

    #[tokio::test]
    async fn test_run_job_worker_once_blocks_a_plan_node_missing_from_the_plan() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let contract = contract_for("t-ghost", &[PathRule::Exact("src/lib.rs".to_owned())]);
        admit(
            &store,
            &ready_record_of_kind(
                "ghost-plan-job",
                JobKind::Custom(PLAN_NODE_JOB_KIND.to_owned()),
                plan_node_input(Some("t-ghost"), &contract)?,
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        let services = plan_services(temp.path(), &[Permission::ReadWorkspace])?;

        run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Some(services),
            job_context(temp.path())?,
        )
        .await;

        assert!(provider.recorded().is_empty());
        assert!(matches!(
            completion_of(&store, "ghost-plan-job")?,
            JobOutcome::Blocked { .. }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_job_execution_registry_uses_the_exact_fenced_token() -> TestResult {
        use std::time::Duration;

        let control = WorkerExecutionControl::new();
        let token = harw_job_runtime::LeaseToken {
            work_id: WorkId::from_str("fenced"),
            epoch: 7,
            nonce: "nonce".to_owned(),
        };
        let registry = JobExecutionRegistry::new();
        // Methodensyntax statt `Arc::clone(&control)`: die UFCS-Form würde ihren
        // Typparameter aus dem erwarteten `Arc<dyn ExecutionControl>` inferieren
        // und bereits ein Trait-Objekt als Argument verlangen — die
        // Unsized-Coercion käme zu spät.
        let control_dyn: Arc<dyn harw_core::ExecutionControl> = control.clone();
        registry
            .register(token.clone(), control_dyn)
            .map_err(ctx("register"))?;
        assert!(registry.contains(&token));
        control.signal_completion();
        let cancelled = registry
            .cancel(&token, Duration::from_millis(1))
            .await
            .map_err(ctx("cancel"))?;
        assert_eq!(cancelled, harw_core::CancellationResult::Graceful);
        assert!(!registry.contains(&token));
        assert!(!registry.contains(&harw_job_runtime::LeaseToken {
            work_id: WorkId::from_str("fenced"),
            epoch: 8,
            nonce: "nonce".to_owned(),
        }));
        Ok(())
    }

    // ── Work-driver lane ──────────────────────────────────────────────────

    mod intent_cycle_e2e {
        use super::*;
        use std::collections::{BTreeMap, VecDeque};

        use harw_core::{ModelError, ModelFuture, ModelRequest, ModelResponse};
        use harw_ops::intent_cycle::{INTENT_CYCLE_INPUT_SCHEMA_VERSION, IntentCycleJobInput};
        use harw_plan_bridge::{
            ContentCheck, CycleStore, CycleTerminal, INTENT_CYCLE_JOB_KIND, ReadOnlyCycleSpec,
        };

        /// Replays scripted proposals, one per model call, and records the
        /// user prompt (the debug rendering of the request history) of every
        /// call.
        struct Scripted {
            replies: Mutex<VecDeque<String>>,
            prompts: Mutex<Vec<String>>,
        }

        impl Scripted {
            fn new(replies: impl IntoIterator<Item = String>) -> Self {
                Self {
                    replies: Mutex::new(replies.into_iter().collect()),
                    prompts: Mutex::new(Vec::new()),
                }
            }

            fn prompts(&self) -> Vec<String> {
                self.prompts
                    .lock()
                    .map_or_else(|_| Vec::new(), |prompts| prompts.clone())
            }
        }

        impl ModelProvider for Scripted {
            fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
                if let Ok(mut prompts) = self.prompts.lock() {
                    prompts.push(format!("{:?}", request.history));
                }
                let next = self
                    .replies
                    .lock()
                    .ok()
                    .and_then(|mut queue| queue.pop_front())
                    .ok_or_else(|| ModelError::RequestFailed("script exhausted".to_owned()));
                Box::pin(async move { next.map(ModelResponse::text) })
            }
        }

        /// [`Scripted`] that rewrites one workspace file right before the
        /// reply with index `at`: the repository changes under the running
        /// cycle, between two of its steps.
        struct RewritingScripted {
            inner: Scripted,
            at: usize,
            path: PathBuf,
            content: &'static str,
        }

        impl ModelProvider for RewritingScripted {
            fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
                if self.inner.prompts().len() == self.at {
                    // A failed write surfaces as a missing completion below.
                    if let Err(error) = std::fs::write(&self.path, self.content) {
                        tracing::warn!(error = %error, "test workspace rewrite failed");
                    }
                }
                self.inner.respond(request)
            }
        }

        /// Objective of the marker cycle used by most tests.
        const MARKER_OBJECTIVE: &str = "does lib.rs define the marker?";

        /// Writes `src/lib.rs` into the job's cwd and configures the default
        /// model the proposer runs on; returns the cwd.
        fn cycle_workspace(context: &JobWorkerContext, lib: &str) -> TestResult<PathBuf> {
            let root = context
                .runtime_root
                .as_ref()
                .ok_or(TestError::Missing("runtime root"))?;
            std::fs::create_dir_all(root.cwd.join("src")).map_err(ctx("mkdir src"))?;
            std::fs::write(root.cwd.join("src/lib.rs"), lib).map_err(ctx("write lib"))?;
            let config = root.home.join("config.toml");
            // Top-level keys must precede the first table.
            let text = std::fs::read_to_string(&config).map_err(ctx("read config"))?;
            std::fs::write(
                &config,
                format!("default_model = \"cycle-test-model\"\n{text}"),
            )
            .map_err(ctx("write config"))?;
            Ok(root.cwd.clone())
        }

        /// Contents of the `pl90-*.md` lesson files under `<root>/facts`.
        fn lesson_files(root: &Path) -> TestResult<Vec<String>> {
            let mut lessons = Vec::new();
            for entry in std::fs::read_dir(root.join("facts")).map_err(ctx("read facts dir"))? {
                let entry = entry.map_err(ctx("facts dir entry"))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("pl90-") && name.ends_with(".md") {
                    lessons.push(std::fs::read_to_string(entry.path()).map_err(ctx("read fact"))?);
                }
            }
            Ok(lessons)
        }

        fn cycle_record(
            id: &str,
            objective: &str,
            workspace_root: &Path,
            learning_root: Option<PathBuf>,
        ) -> TestResult<StoredJob> {
            let spec = ReadOnlyCycleSpec::new(
                objective.to_owned(),
                BTreeMap::from([("lib".to_owned(), "src/lib.rs".to_owned())]),
                BTreeMap::from([(
                    "marker-defined".to_owned(),
                    ContentCheck {
                        target: "lib".to_owned(),
                        must_contain: vec!["fn cycle_marker".to_owned()],
                        must_not_contain: Vec::new(),
                    },
                )]),
                None,
            );
            let input = IntentCycleJobInput {
                schema_version: INTENT_CYCLE_INPUT_SCHEMA_VERSION,
                cycle_id: id.to_owned(),
                intent_id: format!("intent-{id}"),
                spec,
                requested_by: "operator".to_owned(),
                tenant: None,
                workspace_root: Some(
                    std::fs::canonicalize(workspace_root).map_err(ctx("canonical root"))?,
                ),
                learning_root,
                personal_execution: None,
            };
            let mut row = ready_record_of_kind(
                id,
                JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned()),
                serde_json::to_value(input).map_err(ctx("input json"))?,
            )?;
            let sandbox = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, workspace_root)
                .map_err(ctx("operator workspace"))?;
            row.scope = JobScope::new(
                sandbox.workspace().tenant().clone(),
                sandbox.workspace().workspace().clone(),
                row.scope.submitter().clone(),
            );
            Ok(row)
        }

        #[tokio::test]
        async fn worker_drives_a_cycle_to_completion_proposed() -> TestResult {
            let temp = temp_dir()?;
            let context = job_context(temp.path())?;
            // The second line is a sentinel only the file read can put into a
            // prompt: the intent text and the checks never mention it.
            let cwd = cycle_workspace(
                &context,
                "pub fn cycle_marker() {}\n// excerpt-sentinel-4711\n",
            )?;
            let store = Arc::new(JobStore::new(&temp.path().join("jobs")));
            admit(
                &store,
                &cycle_record("cycle-e2e", MARKER_OBJECTIVE, &cwd, None)?,
            )?;
            let provider = Arc::new(Scripted::new([
                r#"{"kind":"advance","segments":[{"kind":"read","target":"lib"}]}"#.to_owned(),
                r#"{"kind":"verify","evidence_id":"cycle-e2e-0:lib"}"#.to_owned(),
                r#"{"kind":"complete"}"#.to_owned(),
            ]));
            let completed = run_job_worker_once(
                Arc::clone(&store),
                Arc::new(JobExecutionRegistry::new()),
                Arc::clone(&provider) as Arc<dyn ModelProvider>,
                None,
                context,
            )
            .await;
            assert_eq!(completed, 1);
            // The executor's read text reaches the proposer as an excerpt: the
            // first prompt precedes any read, the second one shows the file.
            let prompts = provider.prompts();
            let first = prompts.first().ok_or(TestError::Missing("first prompt"))?;
            let second = prompts.get(1).ok_or(TestError::Missing("second prompt"))?;
            assert!(
                !first.contains("excerpt-sentinel-4711"),
                "nothing was read before the first prompt"
            );
            assert!(
                second.contains("EXCERPT") && second.contains("excerpt-sentinel-4711"),
                "the second prompt must carry the read file as an excerpt: {second}"
            );
            let outcome = completion_of(&store, "cycle-e2e")?;
            let JobOutcome::Succeeded { result } = outcome else {
                return Err(TestError::Unexpected(format!("{outcome:?}")));
            };
            assert_eq!(result["terminal"], "completion_proposed");
            assert_eq!(result["requires_owner_acceptance"], true);
            let cycles = CycleStore::open_existing_in_job_root(store.root())
                .map_err(ctx("open cycle store"))?
                .ok_or(TestError::Missing("cycle store"))?;
            let status = cycles.load("cycle-e2e").map_err(ctx("cycle"))?.status();
            assert_eq!(status.terminal, Some(CycleTerminal::CompletionProposed));
            assert_eq!(status.criteria_covered, vec!["marker-defined".to_owned()]);
            Ok(())
        }

        #[tokio::test]
        async fn worker_learns_project_pitfalls_from_failed_verifications() -> TestResult {
            let temp = temp_dir()?;
            let context = job_context(temp.path())?;
            // The marker is missing at first, so verifying the first read fails.
            let cwd = cycle_workspace(&context, "pub fn other() {}\n")?;
            let learning_root = temp.path().join("project-memories");
            let store = Arc::new(JobStore::new(&temp.path().join("jobs")));
            admit(
                &store,
                &cycle_record(
                    "cycle-learn",
                    MARKER_OBJECTIVE,
                    &cwd,
                    Some(learning_root.clone()),
                )?,
            )?;
            let provider = Arc::new(RewritingScripted {
                inner: Scripted::new([
                    r#"{"kind":"advance","segments":[{"kind":"read","target":"lib"}]}"#.to_owned(),
                    // `unmet:` claim: committed as a VerificationFailed observation.
                    r#"{"kind":"verify","evidence_id":"cycle-learn-0:lib"}"#.to_owned(),
                    // The file gains the marker before this reply (see `at`).
                    r#"{"kind":"advance","segments":[{"kind":"read","target":"lib"}]}"#.to_owned(),
                    r#"{"kind":"verify","evidence_id":"cycle-learn-2:lib"}"#.to_owned(),
                    r#"{"kind":"complete"}"#.to_owned(),
                ]),
                at: 2,
                path: cwd.join("src/lib.rs"),
                content: "pub fn cycle_marker() {}\n",
            });
            let completed = run_job_worker_once(
                Arc::clone(&store),
                Arc::new(JobExecutionRegistry::new()),
                Arc::clone(&provider) as Arc<dyn ModelProvider>,
                None,
                Arc::clone(&context),
            )
            .await;
            assert_eq!(completed, 1);
            let outcome = completion_of(&store, "cycle-learn")?;
            let JobOutcome::Succeeded { result } = outcome else {
                return Err(TestError::Unexpected(format!("{outcome:?}")));
            };
            assert_eq!(result["terminal"], "completion_proposed");
            let first = provider.inner.prompts();
            assert!(
                first.iter().all(|prompt| !prompt.contains("LESSONS")),
                "nothing was learned before the first cycle"
            );

            // The failed verification became exactly one project pitfall ...
            let lessons = lesson_files(&learning_root)?;
            assert_eq!(lessons.len(), 1, "{lessons:?}");
            let lesson = lessons.first().ok_or(TestError::Missing("lesson"))?;
            assert!(
                lesson.contains("verification_failed/verification_unmet"),
                "{lesson}"
            );
            assert!(lesson.contains("scope: project"), "{lesson}");
            // ... and the outbox was acknowledged under the job's lease.
            let cycles = CycleStore::open_existing_in_job_root(store.root())
                .map_err(ctx("open cycle store"))?
                .ok_or(TestError::Missing("cycle store"))?;
            let status = cycles.load("cycle-learn").map_err(ctx("cycle"))?.status();
            assert_eq!(status.terminal, Some(CycleTerminal::CompletionProposed));
            assert_eq!(status.pending_observations, 0);

            // A later cycle of the project is shown the lesson as data.
            admit(
                &store,
                &cycle_record(
                    "cycle-recall",
                    "verify that lib.rs defines the marker",
                    &cwd,
                    Some(learning_root.clone()),
                )?,
            )?;
            let recall = Arc::new(Scripted::new([
                r#"{"kind":"advance","segments":[{"kind":"read","target":"lib"}]}"#.to_owned(),
                r#"{"kind":"verify","evidence_id":"cycle-recall-0:lib"}"#.to_owned(),
                r#"{"kind":"complete"}"#.to_owned(),
            ]));
            let completed = run_job_worker_once(
                Arc::clone(&store),
                Arc::new(JobExecutionRegistry::new()),
                Arc::clone(&recall) as Arc<dyn ModelProvider>,
                None,
                context,
            )
            .await;
            assert_eq!(completed, 1);
            let prompts = recall.prompts();
            let opening = prompts.first().ok_or(TestError::Missing("recall prompt"))?;
            assert!(
                opening.contains("LESSONS")
                    && opening.contains("verification_failed/verification_unmet"),
                "the recalled lesson must reach the proposer: {opening}"
            );
            assert!(matches!(
                completion_of(&store, "cycle-recall")?,
                JobOutcome::Succeeded { .. }
            ));
            assert_eq!(lesson_files(&learning_root)?.len(), 1);
            Ok(())
        }

        #[test]
        fn cycle_eligibility_rejects_foreign_scope_root_owner_and_partial_launches() -> TestResult {
            let temp = temp_dir()?;
            let root = runtime_root_under(temp.path())?;
            let store = JobStore::new(temp.path());
            let cycle = cycle_record("local", MARKER_OBJECTIVE, &root.cwd, None)?;
            admit(&store, &cycle)?;
            let eligible = |row: &StoredJob| profile::may_serve(&store, Some(&root), row);
            assert!(eligible(&cycle));
            let mut foreign = cycle.clone();
            foreign.scope = JobScope::new(
                TenantId::from_str("foreign"),
                cycle.scope.workspace().clone(),
                cycle.scope.submitter().clone(),
            );
            assert!(!eligible(&foreign));
            foreign.scope = JobScope::new(
                cycle.scope.tenant().clone(),
                WorkspaceId::from_str("foreign"),
                cycle.scope.submitter().clone(),
            );
            assert!(!eligible(&foreign));
            for (name, value) in [
                ("workspace_root", serde_json::json!(temp.path())),
                ("requested_by", serde_json::json!("another-owner")),
                ("tenant", serde_json::json!("foreign")),
                ("personal_execution", serde_json::Value::Null),
            ] {
                let mut row = cycle.clone();
                row.input[name] = value;
                assert!(!eligible(&row), "{name}");
            }
            harw_job_store::RecordStore::<StoredJob>::create_ambient(store.root())
                .map_err(ctx("metadata"))?
                .write_sidecar("personal-cycle-launches", cycle.job.id.as_str(), b"partial")
                .map_err(ctx("partial launch"))?;
            assert!(!eligible(&cycle));
            assert_eq!(store.get(&cycle.job.id).map_err(ctx("unchanged"))?, cycle);
            Ok(())
        }

        /// The memory of a cycle checks the owner of the part itself; a cycle
        /// it would refuse is not claimed.
        #[test]
        fn a_cycle_of_a_part_is_only_served_if_its_memory_accepts_the_ledger() -> TestResult {
            use harw_ops::memory_job::{JobMemory, JobMemoryError};

            let world = crate::runtime_entry::memory_fixture::World::new()?;
            let garden = world.isolated("garden")?;
            let root = JobRuntimeRoot {
                home: world.home.clone(),
                cwd: garden.clone(),
            };
            let profile = crate::runtime_entry::profile_memory_context(&world.home, &garden)
                .map_err(ctx("resolve project"))?;
            harw_runtime::prepare_project_home(&profile).map_err(ctx("prepare part"))?;
            let chat = world.memory(&garden)?;
            for (memory, known) in [(&profile, true), (chat.context().as_ref(), false)] {
                let layout = memory
                    .memory
                    .part_layout()
                    .ok_or(TestError::Missing("isolated part"))?;
                let jobs = JobStore::new(&layout.root);
                let cycle = cycle_record("part-cycle", MARKER_OBJECTIVE, &garden, None)?;
                admit(&jobs, &cycle)?;
                let accepted = !matches!(
                    JobMemory::open(&jobs, &root.home, &root.cwd, &cycle),
                    Err(JobMemoryError::WrongLedger)
                );
                assert!(accepted || !known, "the profile owns its part");
                assert_eq!(profile::may_serve(&jobs, Some(&root), &cycle), accepted);
            }
            Ok(())
        }

        #[tokio::test]
        async fn malformed_cycle_input_fails_without_a_model_call() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(&temp.path().join("jobs")));
            let mut row = cycle_record("cycle-bad", MARKER_OBJECTIVE, temp.path(), None)?;
            row.input = serde_json::json!({"objective": "x"});
            admit(&store, &row)?;
            let provider = Arc::new(RecordingModelProvider::new());
            run_job_worker_once(
                Arc::clone(&store),
                Arc::new(JobExecutionRegistry::new()),
                Arc::clone(&provider) as Arc<dyn ModelProvider>,
                None,
                job_context(temp.path())?,
            )
            .await;
            assert!(provider.recorded().is_empty());
            assert!(matches!(
                completion_of(&store, "cycle-bad")?,
                JobOutcome::Failed { .. }
            ));
            Ok(())
        }
    }

    mod work_driver_lane {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        const WAIT: Duration = Duration::from_secs(10);

        fn driver_record(id: &str) -> TestResult<StoredJob> {
            let mut row = ready_record_of_kind(
                id,
                JobKind::Custom(harw_runtime::job_ledger::WORK_DRIVER_JOB_KIND.to_owned()),
                serde_json::json!({}),
            )?;
            row.scope = JobScope::new(
                TenantId::from_str("tui"),
                WorkspaceId::from_str("project"),
                row.scope.submitter().clone(),
            );
            Ok(row)
        }

        fn state_of(store: &JobStore, id: &str) -> TestResult<JobState> {
            Ok(store
                .get(&WorkId::from_str(id))
                .map_err(ctx("get job"))?
                .job
                .state)
        }

        // Resolves once the watched flag is set (or its sender is gone).
        async fn until_set(mut flag: watch::Receiver<bool>) {
            loop {
                if *flag.borrow() {
                    return;
                }
                if flag.changed().await.is_err() {
                    return;
                }
            }
        }

        // Controls of the test executor: every `work_driver` claim counts
        // itself in `started`, records its fenced lease token and then holds
        // its claim until `release` is set or its control is cancelled. Every
        // other claim succeeds at once, without a model.
        struct GatedDrivers {
            started: Arc<AtomicUsize>,
            tokens: Arc<Mutex<Vec<harw_job_runtime::LeaseToken>>>,
            release: watch::Sender<bool>,
        }

        impl GatedDrivers {
            async fn wait_started(&self, count: usize) -> TestResult {
                tokio::time::timeout(WAIT, async {
                    while self.started.load(Ordering::SeqCst) < count {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .map_err(ctx("driver runs did not start"))
            }
        }

        fn gated_services(
            store: &Arc<JobStore>,
            executions: &Arc<JobExecutionRegistry>,
            context: Arc<JobWorkerContext>,
        ) -> (WorkerServices, GatedDrivers) {
            let started = Arc::new(AtomicUsize::new(0));
            let tokens = Arc::new(Mutex::new(Vec::new()));
            let (release, release_rx) = watch::channel(false);
            let executor: ClaimExecutor = {
                let started = Arc::clone(&started);
                let tokens = Arc::clone(&tokens);
                Arc::new(move |task: ClaimTask| -> ClaimFuture {
                    let started = Arc::clone(&started);
                    let tokens = Arc::clone(&tokens);
                    let release = release_rx.clone();
                    Box::pin(async move {
                        let work_id = task.claim.job.id.as_str().to_owned();
                        let outcome = if work_driver_job::is_work_driver_kind(&task.claim.job.kind)
                        {
                            if let Ok(mut tokens) = tokens.lock() {
                                tokens.push(task.claim.token.clone());
                            }
                            started.fetch_add(1, Ordering::SeqCst);
                            tokio::select! {
                                () = until_set(release) => JobOutcome::Succeeded {
                                    result: serde_json::json!({ "driver": work_id }),
                                },
                                () = until_set(task.control.cancellation()) => JobOutcome::Cancelled {
                                    reason: "cancelled by trusted supervisor".to_owned(),
                                },
                            }
                        } else {
                            JobOutcome::Succeeded {
                                result: serde_json::json!({ "job": work_id }),
                            }
                        };
                        task.control.signal_completion();
                        outcome
                    })
                })
            };
            let services = WorkerServices {
                #[cfg(feature = "reviewed-python-worker")]
                python: None,
                #[cfg(feature = "frontend-projection-worker")]
                projection: None,
                store: Arc::clone(store),
                executions: Arc::clone(executions),
                provider: Arc::new(EchoModelProvider::new("unused")),
                plan_services: None,
                context,
                executor,
                #[cfg(target_os = "linux")]
                checkout: None,
                #[cfg(target_os = "linux")]
                checkout_review: None,
                #[cfg(target_os = "linux")]
                job_policy_review: None,
                driver_model_route: WorkDriverModelRoute::Configured,
            };
            (
                services,
                GatedDrivers {
                    started,
                    tokens,
                    release,
                },
            )
        }

        #[tokio::test]
        async fn work_driver_claim_requires_the_observed_input_and_live_launch() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            drivers.release.send_replace(true);

            let mut observed = driver_record("old-row")?;
            admit(&store, &observed)?;
            observed.input["goal_id"] = serde_json::json!("different-goal");
            assert!(!services.run_ready_driver(observed, None).await);
            assert_eq!(state_of(&store, "old-row")?, JobState::Ready);

            let id = format!("work-driver-{}", harw_types::ContentDigest::of(b"prepared"));
            let mut missing = driver_record(&id)?;
            missing.input["admitted_launch_digest"] =
                serde_json::json!(harw_types::ContentDigest::of(b"lost launch"));
            admit(&store, &missing)?;
            assert!(!services.run_ready_driver(missing.clone(), None).await);
            let unchanged = store
                .get(&missing.job.id)
                .map_err(ctx("job after refusal"))?;
            assert_eq!(unchanged.lease_epoch, 0);
            assert_eq!(unchanged.job.state, JobState::Ready);
            assert_eq!(drivers.started.load(Ordering::SeqCst), 0);
            Ok(())
        }

        #[tokio::test]
        async fn test_work_driver_poll_advances_past_unsupported_ready_jobs() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            for index in 0..JobListQuery::default().limit {
                let record = ready_record_of_kind(
                    &format!("a-unsupported-{index:04}"),
                    JobKind::Custom("other-worker-only".to_owned()),
                    serde_json::json!({}),
                )?;
                admit(&store, &record)?;
            }
            admit(&store, &driver_record("b-driver")?)?;
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            let mut lane = WorkDriverLane::new(MAX_CONCURRENT_WORK_DRIVER_RUNS);

            let _ = poll_ready_jobs(&services, &mut lane).await;
            assert_eq!(state_of(&store, "b-driver")?, JobState::Ready);
            let _ = poll_ready_jobs(&services, &mut lane).await;
            drivers.wait_started(1).await?;
            assert_eq!(state_of(&store, "b-driver")?, JobState::Running);
            assert_eq!(state_of(&store, "a-unsupported-0000")?, JobState::Ready);

            drivers.release.send_replace(true);
            let drained = tokio::time::timeout(WAIT, lane.drain())
                .await
                .map_err(ctx("driver run did not finish"))?;
            assert_eq!(drained, 1);
            Ok(())
        }

        #[tokio::test]
        async fn profile_admission_outage_keeps_driver_ready_but_allows_the_prompt() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            admit(&store, &driver_record("a-driver")?)?;
            admit(
                &store,
                &ready_record("b-prompt", serde_json::json!({"prompt": "hello"}))?,
            )?;
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            let mut lane = WorkDriverLane::new(MAX_CONCURRENT_WORK_DRIVER_RUNS);
            lane.admission_available = false;
            assert_eq!(poll_ready_jobs(&services, &mut lane).await, 1);
            assert_eq!(drivers.started.load(Ordering::SeqCst), 0);
            assert_eq!(state_of(&store, "a-driver")?, JobState::Ready);
            assert!(matches!(
                completion_of(&store, "b-prompt")?,
                JobOutcome::Succeeded { .. }
            ));
            assert!(executions.is_empty());
            lane.admission_available = true;
            assert_eq!(poll_ready_jobs(&services, &mut lane).await, 0);
            drivers.wait_started(1).await?;
            drivers.release.send_replace(true);
            assert_eq!(
                tokio::time::timeout(WAIT, lane.drain())
                    .await
                    .map_err(ctx("driver did not recover after admission resumed"))?,
                1
            );
            Ok(())
        }

        #[tokio::test]
        async fn test_long_running_work_driver_does_not_block_other_jobs() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            // Listed first (work-ID order): inline it would block the prompt.
            admit(&store, &driver_record("a-driver")?)?;
            admit(
                &store,
                &ready_record("b-prompt", serde_json::json!({"prompt": "hello"}))?,
            )?;
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            let mut lane = WorkDriverLane::new(MAX_CONCURRENT_WORK_DRIVER_RUNS);

            let completed = tokio::time::timeout(WAIT, poll_ready_jobs(&services, &mut lane))
                .await
                .map_err(ctx("the poll waited for the driver run"))?;
            assert_eq!(completed, 1, "only the prompt job finishes in this poll");
            let JobOutcome::Succeeded { result } = completion_of(&store, "b-prompt")? else {
                return Err(TestError::Unexpected("prompt job should succeed".into()));
            };
            assert_eq!(result["job"], "b-prompt");

            drivers.wait_started(1).await?;
            assert_eq!(state_of(&store, "a-driver")?, JobState::Running);
            assert_eq!(executions.len(), 1, "the driver run stays registered");

            drivers.release.send_replace(true);
            let drained = tokio::time::timeout(WAIT, lane.drain())
                .await
                .map_err(ctx("driver run did not finish"))?;
            assert_eq!(drained, 1);
            let JobOutcome::Succeeded { result } = completion_of(&store, "a-driver")? else {
                return Err(TestError::Unexpected("driver job should succeed".into()));
            };
            assert_eq!(result["driver"], "a-driver");
            assert!(executions.is_empty());
            Ok(())
        }

        #[test]
        fn test_job_worker_options_bound_the_lane_by_the_config() {
            assert_eq!(
                JobWorkerOptions::default().max_work_driver_runs,
                MAX_CONCURRENT_WORK_DRIVER_RUNS
            );
            let mut config = harw_config::ResolvedConfig::default();
            assert_eq!(
                JobWorkerOptions::from_config(&config).max_work_driver_runs,
                MAX_CONCURRENT_WORK_DRIVER_RUNS
            );
            config.harness.jobs.max_running = Some(1);
            assert_eq!(
                JobWorkerOptions::from_config(&config).max_work_driver_runs,
                1
            );
            let zero = JobWorkerOptions {
                max_work_driver_runs: 0,
                ..JobWorkerOptions::default()
            };
            assert_eq!(zero.lane_limit(), 1, "a zero-permit lane never runs");
        }

        #[tokio::test]
        async fn test_work_driver_lane_limit_leaves_surplus_driver_jobs_ready() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            for id in ["d1", "d2", "d3"] {
                admit(&store, &driver_record(id)?)?;
            }
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            let mut lane = WorkDriverLane::new(MAX_CONCURRENT_WORK_DRIVER_RUNS);

            let completed = poll_ready_jobs(&services, &mut lane).await;
            assert_eq!(completed, 0);
            drivers
                .wait_started(MAX_CONCURRENT_WORK_DRIVER_RUNS)
                .await?;
            // A second poll while the lane is full claims nothing more.
            let completed = poll_ready_jobs(&services, &mut lane).await;
            assert_eq!(completed, 0);
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            assert_eq!(drivers.started.load(Ordering::SeqCst), 2);
            assert_eq!(state_of(&store, "d1")?, JobState::Running);
            assert_eq!(state_of(&store, "d2")?, JobState::Running);
            assert_eq!(
                state_of(&store, "d3")?,
                JobState::Ready,
                "a driver job beyond the lane limit is not claimed"
            );
            assert_eq!(executions.len(), 2);

            drivers.release.send_replace(true);
            let drained = tokio::time::timeout(WAIT, lane.drain())
                .await
                .map_err(ctx("driver runs did not finish"))?;
            assert_eq!(drained, 2);
            // The freed lane now takes the remaining job.
            let completed = poll_ready_jobs(&services, &mut lane).await;
            let drained = tokio::time::timeout(WAIT, lane.drain())
                .await
                .map_err(ctx("third driver run did not finish"))?;
            assert_eq!(completed + drained, 1);
            for id in ["d1", "d2", "d3"] {
                assert!(
                    matches!(completion_of(&store, id)?, JobOutcome::Succeeded { .. }),
                    "{id} should succeed"
                );
            }
            Ok(())
        }

        #[tokio::test]
        async fn test_cancelling_a_spawned_work_driver_run_commits_cancelled() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            admit(&store, &driver_record("driver")?)?;
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            let mut lane = WorkDriverLane::new(MAX_CONCURRENT_WORK_DRIVER_RUNS);

            let _ = poll_ready_jobs(&services, &mut lane).await;
            drivers.wait_started(1).await?;
            let token = drivers
                .tokens
                .lock()
                .ok()
                .and_then(|tokens| tokens.first().cloned())
                .ok_or(TestError::Missing("lease token of the driver run"))?;
            let cancelled = executions
                .cancel(&token, WAIT)
                .await
                .map_err(ctx("cancel"))?;
            assert_eq!(cancelled, harw_core::CancellationResult::Graceful);
            let drained = tokio::time::timeout(WAIT, lane.drain())
                .await
                .map_err(ctx("cancelled driver run did not finish"))?;
            assert_eq!(drained, 1);
            assert!(matches!(
                completion_of(&store, "driver")?,
                JobOutcome::Cancelled { .. }
            ));
            Ok(())
        }

        #[tokio::test]
        async fn test_worker_shutdown_interrupts_in_flight_work_driver_runs() -> TestResult {
            let temp = temp_dir()?;
            let store = Arc::new(JobStore::new(temp.path()));
            let executions = Arc::new(JobExecutionRegistry::new());
            admit(&store, &driver_record("driver")?)?;
            let (services, drivers) =
                gated_services(&store, &executions, job_context(temp.path())?);
            let (shutdown_tx, shutdown_rx) = watch::channel(false);

            let worker = tokio::spawn(async move {
                drive_worker_loop(&services, shutdown_rx, JobWorkerService::default()).await;
            });
            drivers.wait_started(1).await?;
            assert_eq!(state_of(&store, "driver")?, JobState::Running);
            shutdown_tx.send_replace(true);
            tokio::time::timeout(WAIT, worker)
                .await
                .map_err(ctx("worker loop did not stop"))?
                .map_err(ctx("worker loop task"))?;
            // Interrupted, not finished: no outcome is invented, the
            // execution binding is gone and the lease is left to lapse.
            assert!(executions.is_empty());
            let stored = store
                .get(&WorkId::from_str("driver"))
                .map_err(ctx("get job"))?;
            assert!(stored.completion.is_none());
            Ok(())
        }

        mod project_parts {
            use super::*;
            use crate::runtime_entry::memory_fixture::{World, tree};
            use crate::runtime_entry::profile_memory_context;

            fn source(world: &World) -> PartSource {
                PartSource {
                    home: world.home.clone(),
                    configured_submitters: operator_submitters(),
                }
            }

            // Services of the profile ledger, as `harw serve` builds them, with
            // the gated executor.
            fn profile_services(world: &World) -> TestResult<(WorkerServices, GatedDrivers)> {
                let profile = world.profile_dir();
                let context = Arc::new(JobWorkerContext {
                    transcript_root: profile.join("jobs/transcripts"),
                    configured_submitters: operator_submitters(),
                    runtime_root: Some(JobRuntimeRoot {
                        home: world.home.clone(),
                        cwd: world.folder("service")?,
                    }),
                    knowledge: None,
                    verify_runner: None,
                });
                let store = Arc::new(JobStore::new(&profile));
                let executions = Arc::new(JobExecutionRegistry::new());
                Ok(gated_services(&store, &executions, context))
            }

            fn ledger_of(memory: &harw_home::ResolvedHomeContext) -> TestResult<Arc<JobStore>> {
                let layout = memory
                    .memory
                    .part_layout()
                    .ok_or(TestError::Missing("isolated part"))?;
                Ok(Arc::new(JobStore::new(&layout.root)))
            }

            // The part the profile itself has in `folder`; its ledger appears
            // with the first job.
            fn profile_part(world: &World, folder: &Path) -> TestResult<Arc<JobStore>> {
                let context =
                    profile_memory_context(&world.home, folder).map_err(ctx("resolve project"))?;
                harw_runtime::prepare_project_home(&context).map_err(ctx("prepare part"))?;
                ledger_of(&context)
            }

            fn part_id_of(jobs: &JobStore) -> TestResult<String> {
                let part = jobs.root().parent().and_then(Path::file_name);
                part.and_then(|part| part.to_str())
                    .map(str::to_owned)
                    .ok_or(TestError::Missing("part directory"))
            }

            fn scan(world: &World, base: &WorkerServices) -> PartScan {
                scan_parts(&source(world), base, &BTreeMap::new(), &BTreeSet::new())
            }

            fn charged(in_use: usize) -> Vec<LaneStatus> {
                vec![LaneStatus {
                    lane: harw_job_runtime::lanes::LANE_WORK_DRIVER.to_owned(),
                    limit: 1,
                    in_use,
                    available: 0,
                }]
            }

            #[tokio::test]
            async fn a_scan_opens_only_parts_with_a_ledger_and_creates_none() -> TestResult {
                let world = World::new()?;
                let (base, _drivers) = profile_services(&world)?;
                let parts = world.profile_dir().join("project-parts");
                assert!(scan(&world, &base).opened.is_empty());

                let garden = world.isolated("garden")?;
                let before = tree(&parts)?;
                assert!(scan(&world, &base).opened.is_empty(), "no part yet");
                assert_eq!(tree(&parts)?, before);

                let jobs = profile_part(&world, &garden)?;
                let before = tree(&parts)?;
                assert!(scan(&world, &base).opened.is_empty(), "no ledger yet");
                assert_eq!(tree(&parts)?, before);

                admit(&jobs, &ready_record("job", serde_json::json!({}))?)?;
                let found = scan(&world, &base);
                assert!(found.readable && found.refused.is_empty());
                let [open] = found.opened.as_slice() else {
                    return Err(TestError::Missing("one open part"));
                };
                assert_eq!(open.services.store.root(), jobs.root());
                let root = open
                    .services
                    .context
                    .runtime_root
                    .as_ref()
                    .ok_or(TestError::Missing("runtime root"))?;
                assert_eq!(root.cwd, garden);
                assert_eq!(open.services.context.transcript_root, world.sessions()?);
                assert!(!Arc::ptr_eq(&open.services.executions, &base.executions));
                Ok(())
            }

            #[tokio::test]
            async fn a_job_of_a_part_runs_in_its_project_and_leaves_the_profile_empty() -> TestResult
            {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                admit(&jobs, &ready_record("job", serde_json::json!({}))?)?;
                let (mut services, _drivers) = profile_services(&world)?;
                let profile = Arc::clone(&services.store);
                let seen = Arc::new(Mutex::new(Vec::new()));
                services.executor = {
                    let seen = Arc::clone(&seen);
                    Arc::new(move |task: ClaimTask| -> ClaimFuture {
                        let seen = Arc::clone(&seen);
                        Box::pin(async move {
                            let cwd = task
                                .context
                                .runtime_root
                                .as_ref()
                                .map(|root| root.cwd.clone());
                            if let Ok(mut seen) = seen.lock() {
                                seen.push((cwd, task.job_store.root().to_path_buf()));
                            }
                            task.control.signal_completion();
                            JobOutcome::Succeeded {
                                result: serde_json::json!({}),
                            }
                        })
                    })
                };
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let service = JobWorkerService {
                    parts: Some(source(&world)),
                    ..JobWorkerService::default()
                };

                let worker = tokio::spawn(async move {
                    drive_worker_loop(&services, shutdown_rx, service).await;
                });
                tokio::time::timeout(WAIT, async {
                    while !state_of(&jobs, "job").is_ok_and(|state| state == JobState::Completed) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .map_err(ctx("the job of the part did not run"))?;
                shutdown_tx.send_replace(true);
                tokio::time::timeout(WAIT, worker)
                    .await
                    .map_err(ctx("worker loop did not stop"))?
                    .map_err(ctx("worker loop task"))?;

                assert_eq!(state_of(&jobs, "job")?, JobState::Completed);
                let seen = seen
                    .lock()
                    .map_err(|_| TestError::Missing("recorded claims"))?;
                assert_eq!(*seen, vec![(Some(garden), jobs.root().to_path_buf())]);
                let rows = profile
                    .list(&JobListQuery::default())
                    .map_err(ctx("list profile jobs"))?;
                assert!(rows.jobs.is_empty());
                Ok(())
            }

            #[tokio::test]
            async fn a_deleted_part_is_closed_and_its_job_stays_ready() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                admit(&jobs, &ready_record("job", serde_json::json!({}))?)?;
                let (services, _drivers) = profile_services(&world)?;
                let (_shutdown_tx, shutdown) = watch::channel(false);
                let mut lane = WorkDriverLane::new(1);
                let mut parts = PartLanes::new(source(&world));
                parts.refresh(&services, &mut lane, Vec::new()).await;
                assert_eq!(parts.open.len(), 1);

                let store = ProjectPartStore::new(project_parts_dir(&world.profile_dir()));
                let part =
                    harw_memory::PartId::parse(&part_id_of(&jobs)?).map_err(ctx("part id"))?;
                let record = store
                    .load(&part)
                    .map_err(ctx("load part"))?
                    .ok_or(TestError::Missing("part record"))?;
                store
                    .begin_delete(&part, record.project())
                    .map_err(ctx("begin delete"))?;
                parts.scanned = None;
                parts.refresh(&services, &mut lane, Vec::new()).await;
                parts.poll(&shutdown).await;

                assert!(parts.open.is_empty());
                assert!(lane.room.is_none());
                assert_eq!(state_of(&jobs, "job")?, JobState::Ready);
                Ok(())
            }

            #[tokio::test]
            async fn a_damaged_registry_closes_every_part_and_runs_nothing_there() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                admit(&jobs, &ready_record("job", serde_json::json!({}))?)?;
                let (services, _drivers) = profile_services(&world)?;
                let (_shutdown_tx, shutdown) = watch::channel(false);
                let mut lane = WorkDriverLane::new(1);
                let mut parts = PartLanes::new(source(&world));
                parts.refresh(&services, &mut lane, Vec::new()).await;
                assert_eq!(parts.open.len(), 1);

                world.damage_registry()?;
                // Still open, but the check before the poll refuses it.
                parts.poll(&shutdown).await;
                assert_eq!(state_of(&jobs, "job")?, JobState::Ready);
                parts.refresh(&services, &mut lane, Vec::new()).await;

                assert!(parts.open.is_empty());
                assert!(parts.unreadable);
                assert_eq!(state_of(&jobs, "job")?, JobState::Ready);
                Ok(())
            }

            #[tokio::test]
            async fn profile_and_parts_share_one_lane_limit() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                admit(&jobs, &driver_record("in-part")?)?;
                let (services, drivers) = profile_services(&world)?;
                let (_shutdown_tx, shutdown) = watch::channel(false);
                let mut lane = WorkDriverLane::new(1);
                let mut parts = PartLanes::new(source(&world));

                // Another process holds the only place in the profile ledger.
                parts.refresh(&services, &mut lane, charged(1)).await;
                parts.poll(&shutdown).await;
                assert!(parts.open.values().all(|part| part.lane.runs.is_empty()));

                // This worker holds it.
                admit(&services.store, &driver_record("in-profile")?)?;
                parts.refresh(&services, &mut lane, charged(0)).await;
                poll_ready_jobs(&services, &mut lane).await;
                parts.poll(&shutdown).await;
                drivers.wait_started(1).await?;
                assert!(parts.open.values().all(|part| part.lane.runs.is_empty()));
                assert_eq!(state_of(&jobs, "in-part")?, JobState::Ready);

                drivers.release.send_replace(true);
                assert_eq!(lane.drain().await, 1);
                parts.refresh(&services, &mut lane, charged(0)).await;
                parts.poll(&shutdown).await;
                for part in parts.open.values_mut() {
                    assert_eq!(part.lane.drain().await, 1);
                }
                assert_eq!(state_of(&jobs, "in-part")?, JobState::Completed);
                Ok(())
            }

            #[tokio::test]
            async fn the_part_of_an_assistant_runs_its_prompt_job() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = ledger_of(world.memory(&garden)?.context())?;
                assert_ne!(jobs.root(), profile_part(&world, &garden)?.root());
                admit(
                    &jobs,
                    &ready_record("job", serde_json::json!({"prompt": "hello"}))?,
                )?;
                let (base, _drivers) = profile_services(&world)?;
                let services = WorkerServices::new(
                    base.store,
                    base.executions,
                    Arc::new(EchoModelProvider::new("part done")),
                    None,
                    base.context,
                );
                let (_shutdown_tx, shutdown) = watch::channel(false);
                let mut lane = WorkDriverLane::new(1);
                let mut parts = PartLanes::new(source(&world));

                parts.refresh(&services, &mut lane, Vec::new()).await;
                parts.poll(&shutdown).await;

                assert_eq!(parts.open.len(), 1, "the owner of the part was found");
                let JobOutcome::Succeeded { result } = completion_of(&jobs, "job")? else {
                    return Err(TestError::Missing("finished job of the part"));
                };
                assert_eq!(result["assistant"], "part done");
                let session = durable_job_session_id(&WorkId::from_str("job"));
                let bound = harw_session_store::session_part(&world.sessions()?, &session)
                    .map_err(ctx("session route"))?
                    .ok_or(TestError::Missing("bound session"))?;
                assert_eq!(bound.as_str(), part_id_of(&jobs)?);
                let rows = services
                    .store
                    .list(&JobListQuery::default())
                    .map_err(ctx("list profile jobs"))?;
                assert!(rows.jobs.is_empty());
                Ok(())
            }

            #[tokio::test]
            async fn a_part_ledger_gets_the_lane_limits_of_the_profile() -> TestResult {
                use harw_job_runtime::lanes::{LANE_MEMORY, LANE_WORK_DRIVER, write_limit};

                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let part = profile_part(&world, &garden)?;
                let profile = JobStore::new(&world.profile_dir());
                let before = JobWorkerOptions::for_profile(&world.home, &profile)
                    .map_err(TestError::Unexpected)?;
                assert_eq!(
                    JobWorkerOptions::for_profile(&world.home, &part)
                        .map_err(TestError::Unexpected)?,
                    before
                );

                std::fs::create_dir_all(profile.root()).map_err(ctx("profile ledger"))?;
                write_limit(profile.root(), LANE_WORK_DRIVER, 3).map_err(ctx("driver limit"))?;
                write_limit(profile.root(), LANE_MEMORY, 2).map_err(ctx("memory limit"))?;
                let options = JobWorkerOptions::for_profile(&world.home, &part)
                    .map_err(TestError::Unexpected)?;
                assert_eq!(options.max_work_driver_runs, 3);
                assert_eq!(options.max_memory_runs, 2);
                // The profile keeps its defaults; admission reads its overrides.
                assert_eq!(
                    JobWorkerOptions::for_profile(&world.home, &profile)
                        .map_err(TestError::Unexpected)?,
                    before
                );

                for foreign in [
                    world.profile_dir().join("project-parts/no-part"),
                    world.home.join("profiles/other"),
                ] {
                    let foreign = JobStore::new(&foreign);
                    assert!(JobWorkerOptions::for_profile(&world.home, &foreign).is_err());
                }
                Ok(())
            }

            #[tokio::test]
            async fn a_claim_whose_part_is_gone_ends_blocked_without_a_model_call() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                let record = ready_record("job", serde_json::json!({"prompt": "hello"}))?;
                admit(&jobs, &record)?;
                let provider = Arc::new(RecordingModelProvider::new());
                let (base, _drivers) = profile_services(&world)?;
                let base = WorkerServices::new(
                    base.store,
                    base.executions,
                    Arc::clone(&provider) as Arc<dyn ModelProvider>,
                    None,
                    base.context,
                );
                let mut found = scan(&world, &base);
                let open = found
                    .opened
                    .pop()
                    .ok_or(TestError::Missing("open part"))?;

                world.damage_registry()?;
                assert!(
                    open.services
                        .run_one(record.job.id.clone(), record.input.clone(), None)
                        .await
                );

                match completion_of(&jobs, "job")? {
                    JobOutcome::Blocked { reason } => assert_eq!(reason, PART_UNAVAILABLE),
                    other => return Err(TestError::Unexpected(format!("{other:?}"))),
                }
                assert!(provider.recorded().is_empty());
                Ok(())
            }

            // The reason is cut to a fixed length; with a long home the cut
            // falls into the id of the part, which must not survive as a stub.
            #[test]
            fn a_shortened_usage_reason_does_not_name_the_part() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                let part = part_id_of(&jobs)?;
                let start: String = part.chars().take(8).collect();
                let path = jobs.root().display().to_string();
                let id_at = path
                    .find(&part)
                    .ok_or(TestError::Missing("part in the path"))?;
                let room = MAX_REASON_BYTES
                    .saturating_sub(USAGE_UNRESOLVED_PREFIX.len() + id_at + start.len());
                let detail = format!("{}{path}", "x".repeat(room));

                let reason = unresolved_usage_reason(&jobs, &detail);
                assert!(reason.starts_with(USAGE_UNRESOLVED_PREFIX), "{reason}");
                assert!(!reason.contains(&start), "{reason}");
                let shortened = JobOutcome::Failed {
                    reason: sanitize_failure(&format!("{USAGE_UNRESOLVED_PREFIX}{detail}")),
                };
                match withhold_part_in(&jobs, shortened) {
                    JobOutcome::Failed { reason } => assert!(!reason.contains(&start), "{reason}"),
                    other => return Err(TestError::Unexpected(format!("{other:?}"))),
                }

                let profile = JobStore::new(&world.profile_dir());
                assert_eq!(
                    unresolved_usage_reason(&profile, "marker unreadable"),
                    format!("{USAGE_UNRESOLVED_PREFIX}marker unreadable")
                );
                Ok(())
            }

            #[test]
            fn an_outcome_does_not_name_the_part() -> TestResult {
                let world = World::new()?;
                let garden = world.isolated("garden")?;
                let jobs = profile_part(&world, &garden)?;
                let part = part_id_of(&jobs)?;
                let failed = JobOutcome::Failed {
                    reason: format!("cannot open {}", jobs.root().display()),
                };
                match withhold_part_in(&jobs, failed) {
                    JobOutcome::Failed { reason } => assert!(!reason.contains(&part), "{reason}"),
                    other => return Err(TestError::Unexpected(format!("{other:?}"))),
                }
                let profile = JobStore::new(&world.profile_dir());
                let failed = JobOutcome::Failed {
                    reason: "budget: exhausted".to_owned(),
                };
                assert_eq!(withhold_part_in(&profile, failed.clone()), failed);
                Ok(())
            }
        }
    }

    // ── Summary rendering ─────────────────────────────────────────────────

    #[test]
    fn test_plan_node_summary_condenses_the_assistant_text() {
        let summary =
            plan_node_summary(&serde_json::json!({"assistant": "done\nsecond line ignored"}));
        assert_eq!(summary, "done");
    }

    #[test]
    fn test_plan_node_summary_handles_a_missing_assistant_field() {
        let summary = plan_node_summary(&serde_json::json!({}));
        assert_eq!(summary, "job completed without assistant text");
    }

    #[test]
    fn test_plan_node_prompt_states_the_scopes_and_forbids_asking() -> TestResult {
        let contract = contract_for("t-1", &[PathRule::Exact("src/lib.rs".to_owned())]);
        let payload = PlanNodePayload::parse(&plan_node_input(Some("t-1"), &contract)?)
            .map_err(ctx("bridge payload must parse"))?;
        let prompt = plan_node_prompt(&payload);
        assert!(prompt.contains("plan node 't-1'"), "prompt: {prompt}");
        assert!(prompt.contains("src/lib.rs"), "prompt: {prompt}");
        assert!(
            prompt.contains("do not ask for approval"),
            "prompt: {prompt}"
        );
        Ok(())
    }

    // ── Runtime assembly (W2d-2 J1) ───────────────────────────────────────

    #[tokio::test]
    async fn test_prompt_job_without_runtime_root_is_blocked_before_model_call() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &ready_record("homeless-job", serde_json::json!({"prompt": "hello"}))?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());
        let context = Arc::new(JobWorkerContext {
            transcript_root: temp.path().to_path_buf(),
            configured_submitters: operator_submitters(),
            runtime_root: None,
            knowledge: None,
            verify_runner: None,
        });

        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            None,
            context,
        )
        .await;

        assert_eq!(completed, 1, "the job must reach a terminal state");
        assert!(
            provider.recorded().is_empty(),
            "a worker without a HARW home must never reach the model"
        );
        let JobOutcome::Blocked { reason } = completion_of(&store, "homeless-job")? else {
            return Err(TestError::Unexpected(
                "a prompt job without a runtime root must block".into(),
            ));
        };
        assert_eq!(reason, "job runtime requires a HARW home");
        Ok(())
    }

    #[tokio::test]
    async fn test_kanban_card_asks_for_approval_and_runs_only_after_approve() -> TestResult {
        use harw_knowledge::kanban::board::{BlockKind, BoardId, CardId, CardState};
        use harw_knowledge::kanban::lifecycle::JobTransitions;
        use harw_knowledge::kanban::notes::{self, HistoryEvent};

        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let knowledge = Arc::new(harw_knowledge::KnowledgeStore::new(
            &temp.path().join("knowledge"),
        ));
        let transitions = harw_runtime::job_ledger::JobStoreTransitions::new(
            Arc::clone(&store),
            harw_job_runtime::JobScope::new(
                TenantId::from_str("local"),
                WorkspaceId::from_str("kanban"),
                ApprovalActor::Operator {
                    id: "local-tui".to_owned(),
                },
            ),
        );
        let operator = harw_knowledge::AgentId::new("operator");
        let kanban = |tokens: &[&str]| {
            harw_ops::kanban::run_kanban(
                &knowledge,
                Some(&transitions as &dyn JobTransitions),
                &operator,
                &tokens.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>(),
                Timestamp::now(),
            )
            .map(|output| output.text)
        };
        let created = kanban(&["create", "Lesen", "--assignee=explorer"])
            .map_err(|error| TestError::Unexpected(error.to_string()))?;
        assert!(created.contains("(ready)"), "{created}");

        let provider = Arc::new(RecordingModelProvider::new());
        let context = Arc::new(JobWorkerContext {
            transcript_root: temp.path().to_path_buf(),
            configured_submitters: operator_submitters(),
            runtime_root: None,
            knowledge: Some(Arc::clone(&knowledge)),
            verify_runner: None,
        });
        let poll = || {
            run_job_worker_once(
                Arc::clone(&store),
                Arc::new(JobExecutionRegistry::new()),
                Arc::clone(&provider) as Arc<dyn ModelProvider>,
                None,
                Arc::clone(&context),
            )
        };

        // 1. Ohne Freigabe: kein Modellaufruf, Karte wartet.
        assert_eq!(poll().await, 1);
        assert!(provider.recorded().is_empty());
        let board_id = BoardId::new("default");
        let card_id = CardId::new("card-1");
        let card =
            harw_knowledge::kanban::board::load_card(&knowledge, &board_id, &card_id, &transitions)
                .map_err(ctx("load card"))?;
        assert_eq!(
            card.state,
            CardState::Blocked {
                reason_kind: BlockKind::AwaitingApproval
            }
        );
        let history = notes::load_notes(&knowledge, &board_id, &card_id)
            .map_err(ctx("notes"))?
            .history;
        assert_eq!(history[0].event, HistoryEvent::ApprovalRequested);
        assert!(history[0].detail.contains("Risiko low"), "{:?}", history[0]);

        // Ein bloßes unblock am Ledger ist keine Freigabe: erneut anfragen.
        let work_id = card.work_id.clone().ok_or(TestError::Missing("work_id"))?;
        transitions.unblock(&work_id).map_err(ctx("unblock"))?;
        assert_eq!(poll().await, 1);
        assert!(provider.recorded().is_empty());
        let history = notes::load_notes(&knowledge, &board_id, &card_id)
            .map_err(ctx("notes 2"))?
            .history;
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].event, HistoryEvent::ApprovalRequested);

        // 2. Freigabe: der Worker geht in die Ausführung (hier ohne HARW-Home
        //    sichtbar blockiert, weiterhin ohne Modellaufruf).
        kanban(&["approve", "card-1", "los"])
            .map_err(|error| TestError::Unexpected(error.to_string()))?;
        assert_eq!(poll().await, 1);
        assert!(provider.recorded().is_empty());
        let history = notes::load_notes(&knowledge, &board_id, &card_id)
            .map_err(ctx("notes 3"))?
            .history;
        let events: Vec<HistoryEvent> = history.iter().map(|entry| entry.event).collect();
        assert_eq!(
            events,
            vec![
                HistoryEvent::ApprovalRequested,
                HistoryEvent::ApprovalRequested,
                HistoryEvent::Approved,
                HistoryEvent::Blocked,
            ]
        );
        let JobOutcome::Blocked { reason } = completion_of(&store, work_id.as_str())? else {
            return Err(TestError::Unexpected(
                "expected a blocked kanban job".into(),
            ));
        };
        assert_eq!(reason, "kanban:Capability");
        Ok(())
    }

    #[tokio::test]
    async fn test_approved_kanban_card_runs_the_role_agent_and_records_the_result() -> TestResult {
        use harw_knowledge::kanban::board::{BoardId, CardId, CardState};
        use harw_knowledge::kanban::lifecycle::JobTransitions;
        use harw_knowledge::kanban::notes::{self, HistoryEvent, ResultStatus};

        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let knowledge = Arc::new(harw_knowledge::KnowledgeStore::new(
            &temp.path().join("knowledge"),
        ));
        let transitions = harw_runtime::job_ledger::JobStoreTransitions::new(
            Arc::clone(&store),
            harw_job_runtime::JobScope::new(
                TenantId::from_str("local"),
                WorkspaceId::from_str("kanban"),
                ApprovalActor::Operator {
                    id: "local-tui".to_owned(),
                },
            ),
        );
        let operator = harw_knowledge::AgentId::new("operator");
        let kanban = |tokens: &[&str]| {
            harw_ops::kanban::run_kanban(
                &knowledge,
                Some(&transitions as &dyn JobTransitions),
                &operator,
                &tokens.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>(),
                Timestamp::now(),
            )
            .map(|output| output.text)
            .map_err(|error| TestError::Unexpected(error.to_string()))
        };
        kanban(&["create", "Lesen", "--assignee=explorer"])?;
        kanban(&["create", "Schreiben", "--assignee=coding"])?;
        let context = Arc::new(JobWorkerContext {
            transcript_root: temp.path().join("transcripts"),
            configured_submitters: operator_submitters(),
            runtime_root: Some(runtime_root_under(temp.path())?),
            knowledge: Some(Arc::clone(&knowledge)),
            verify_runner: None,
        });
        let provider: Arc<dyn ModelProvider> = Arc::new(EchoModelProvider::new("Karte erledigt"));
        let poll = || {
            run_job_worker_once(
                Arc::clone(&store),
                Arc::new(JobExecutionRegistry::new()),
                Arc::clone(&provider),
                None,
                Arc::clone(&context),
            )
        };
        assert_eq!(poll().await, 2, "both cards ask for approval");
        kanban(&["approve", "card-1"])?;
        kanban(&["approve", "card-2"])?;
        assert_eq!(poll().await, 2, "both approved cards run");

        let board_id = BoardId::new("default");
        for (card, role) in [("card-1", "explorer"), ("card-2", "coding")] {
            let card_id = CardId::new(card);
            let view = harw_knowledge::kanban::board::load_card(
                &knowledge,
                &board_id,
                &card_id,
                &transitions,
            )
            .map_err(ctx("load card"))?;
            assert_eq!(view.state, CardState::Done, "{card}");
            let card_notes =
                notes::load_notes(&knowledge, &board_id, &card_id).map_err(ctx("notes"))?;
            let result = card_notes.result.ok_or(TestError::Missing("result"))?;
            assert_eq!(result.status, ResultStatus::Succeeded);
            assert_eq!(result.summary, "Karte erledigt");
            assert_eq!(result.role.as_deref(), Some(role));
            let events: Vec<HistoryEvent> =
                card_notes.history.iter().map(|entry| entry.event).collect();
            assert_eq!(
                events,
                vec![
                    HistoryEvent::ApprovalRequested,
                    HistoryEvent::Approved,
                    HistoryEvent::Started,
                    HistoryEvent::Completed,
                ],
                "{card}"
            );
        }
        let shown = kanban(&["show", "card-2"])?;
        assert!(shown.contains("Ergebnis (erledigt"), "{shown}");
        assert!(shown.contains("Risiko high"), "{shown}");
        Ok(())
    }

    #[tokio::test]
    async fn test_kanban_jobs_stay_untouched_without_a_knowledge_store() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let knowledge = harw_knowledge::KnowledgeStore::new(&temp.path().join("knowledge"));
        let transitions = harw_runtime::job_ledger::JobStoreTransitions::new(
            Arc::clone(&store),
            harw_job_runtime::JobScope::new(
                TenantId::from_str("local"),
                WorkspaceId::from_str("kanban"),
                ApprovalActor::Operator {
                    id: "local-tui".to_owned(),
                },
            ),
        );
        harw_ops::kanban::run_kanban(
            &knowledge,
            Some(&transitions),
            &harw_knowledge::AgentId::new("operator"),
            &[
                "create".to_owned(),
                "x".to_owned(),
                "--assignee=explorer".to_owned(),
            ],
            Timestamp::now(),
        )
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
        let context = Arc::new(JobWorkerContext {
            transcript_root: temp.path().to_path_buf(),
            configured_submitters: operator_submitters(),
            runtime_root: None,
            knowledge: None,
            verify_runner: None,
        });
        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::new(RecordingModelProvider::new()) as Arc<dyn ModelProvider>,
            None,
            context,
        )
        .await;
        assert_eq!(completed, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_prompt_job_session_id_is_durable_job_id() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &ready_record("session-job", serde_json::json!({"prompt": "hello"}))?,
        )?;

        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::new(EchoModelProvider::new("durable answer")),
            None,
            job_context(temp.path())?,
        )
        .await;

        assert_eq!(completed, 1);
        assert!(matches!(
            completion_of(&store, "session-job")?,
            JobOutcome::Succeeded { .. }
        ));
        // Der Verlauf liegt unter genau der Wurzel-Session-id `durable-job-<id>`,
        // die die Montage registriert und `new_root_session` akzeptiert hat.
        let history = job_state_store(temp.path())
            .load_history(&SessionId::from_str("durable-job-session-job"))
            .await
            .map_err(ctx("load durable job history"))?;
        assert_eq!(last_assistant_text(&history), "durable answer");
        Ok(())
    }

    #[test]
    fn test_plan_node_job_registry_is_narrowed_to_readonly_for_research() -> TestResult {
        let temp = temp_dir()?;
        let inherited = sandbox_with(
            temp.path(),
            &[Permission::ReadWorkspace, Permission::WriteWorkspace],
        )?;
        // The contract asks for writing, but a research node never writes.
        let contract = contract_for("t-1", &[PathRule::DirectoryPrefix("src".to_owned())]);
        let payload = PlanNodePayload::parse(&plan_node_input(Some("t-1"), &contract)?)
            .map_err(ctx("bridge payload must parse"))?;
        let derived = derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Research, true)
            .map_err(ctx("derivation must succeed"))?;

        let (entry, narrowing) = plan_node_narrowing(&payload, PlanNodeKind::Research, &derived);
        assert_eq!(
            entry,
            JobEntry::PlanNode {
                kind: PlanNodeKind::Research,
                may_write: false,
            }
        );
        assert_eq!(narrowing.registry_profile, RegistryProfile::ReadOnlyExplore);
        assert!(!narrowing.permissions.contains(Permission::WriteWorkspace));

        let runtime = runtime_root_under(temp.path())?;
        let assembly = job_assembly(JobAssemblyInputs {
            entry,
            home: &runtime.home,
            cwd: derived.workspace().canonical_root(),
            principal: job_principal("test-runtime"),
            session_id: SessionId::from_str("durable-job-research"),
            state_store: job_state_store(temp.path()),
            job_store: Arc::new(JobStore::new(temp.path())),
            model: Arc::new(EchoModelProvider::new("x")),
            narrowing: Some(narrowing),
        })
        .map_err(ctx("narrowed plan-node assembly must build"))?;

        let tools = assembly.rights_snapshot().tools;
        assert!(
            tools.iter().any(|tool| tool == "fs.read"),
            "tools: {tools:?}"
        );
        for forbidden in ["fs.write", "fs.edit", "shell.exec"] {
            assert!(
                !tools.iter().any(|tool| tool == forbidden),
                "a research node must not see '{forbidden}': {tools:?}"
            );
        }
        let permissions = assembly.sandbox().permissions();
        assert!(permissions.contains(Permission::ReadWorkspace));
        assert!(!permissions.contains(Permission::WriteWorkspace));
        assert!(!permissions.contains(Permission::ExecuteProcess));
        // R7: `EntryKind::JobPlanNode` has `OperationSurface::None`
        // (harw-runtime/src/spec.rs) regardless of registry profile, so a
        // plan-node assembly never has an operations surface for the
        // principal's `PermissionTier` (now `Observer`, see `job_principal`)
        // to gate.
        assert_eq!(assembly.operations().iter().count(), 0);
        Ok(())
    }

    // ── Workspace-root check (W2d-2 J1-F) ─────────────────────────────────

    // Binds a sandbox to `harness_root/relative` (`"."` binds the harness root
    // itself), like `harw_runtime::sandbox::root_sandbox` does for a project.
    fn sandbox_bound_to(
        harness_root: &Path,
        relative: &str,
        tenant: &str,
        permissions: &[Permission],
    ) -> TestResult<SandboxSpec> {
        std::fs::create_dir_all(harness_root.join(relative)).map_err(ctx("create workspace"))?;
        let tenant = TenantId::from_str(tenant);
        let workspace = WorkspaceId::from_str("workspace");
        let registry = WorkspaceRegistry::build(
            harness_root,
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from(relative),
            }],
        )
        .map_err(ctx("workspace registry"))?;
        let binding = registry
            .resolve(&tenant, &workspace)
            .map_err(ctx("resolve workspace"))?;
        Ok(SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy(permissions.iter().copied()),
        ))
    }

    #[test]
    fn test_ensure_same_workspace_root_rejects_parent_root() -> TestResult {
        let temp = temp_dir()?;
        // The derived (contract) sandbox is bound to the child directory; the
        // assembly bound its parent — a wider directory, even with fewer rights.
        let read_write = [Permission::ReadWorkspace, Permission::WriteWorkspace];
        let derived = sandbox_bound_to(temp.path(), "workspace", "tenant", &read_write)?;
        let read_only = [Permission::ReadWorkspace];
        let assembled = sandbox_bound_to(temp.path(), ".", "job-plan-node", &read_only)?;
        assert_ne!(
            assembled.workspace().canonical_root(),
            derived.workspace().canonical_root()
        );

        let result = ensure_same_workspace_root(&assembled, &derived);
        let Err(reason) = result else {
            return Err(TestError::Unexpected(
                "a parent root must never pass as the derived workspace".into(),
            ));
        };
        assert!(
            reason.starts_with("plan node workspace root mismatch: assembly bound "),
            "unclear message: {reason}"
        );
        assert!(
            reason.contains(&derived.workspace().canonical_root().display().to_string()),
            "the required root must be named: {reason}"
        );
        Ok(())
    }

    #[test]
    fn test_ensure_same_workspace_root_accepts_identical_root() -> TestResult {
        let temp = temp_dir()?;
        // Different tenant alias and permissions, same canonical root: the
        // check is about the bound directory only.
        let read_only = [Permission::ReadWorkspace];
        let derived = sandbox_bound_to(temp.path(), "workspace", "tenant", &read_only)?;
        let assembled = sandbox_bound_to(temp.path(), "workspace", "job-plan-node", &read_only)?;

        assert_eq!(ensure_same_workspace_root(&assembled, &derived), Ok(()));
        Ok(())
    }

    // ── Assembly failure reasons never leak paths (R3) ─────────────────────

    #[test]
    fn test_assemble_job_turn_prompt_assembly_failure_reason_is_fixed_and_path_free() -> TestResult
    {
        let temp = temp_dir()?;
        let runtime = runtime_root_under(temp.path())?;
        // A cwd that does not exist fails project discovery
        // (`harw_project_discovery::DiscoveryError::InvalidCwd`), whose
        // `Display` names the offending path verbatim — exactly the detail
        // that must never reach the job's `Failed{reason}`.
        let missing_cwd = temp.path().join("does-not-exist");

        let result = assemble_job_turn(
            JobAssemblyInputs {
                entry: JobEntry::Prompt,
                home: &runtime.home,
                cwd: &missing_cwd,
                principal: job_principal("operator"),
                session_id: SessionId::from_str("durable-job-missing-cwd"),
                state_store: job_state_store(temp.path()),
                job_store: Arc::new(JobStore::new(temp.path())),
                model: Arc::new(EchoModelProvider::new("x")),
                narrowing: None,
            },
            PauseDisposition::Blocked,
            None,
        );

        let Err(reason) = result else {
            return Err(TestError::Unexpected(
                "assembly against a missing cwd must fail".into(),
            ));
        };
        assert_eq!(reason, RUNTIME_ASSEMBLY_FAILED_REASON);
        assert!(
            !reason.contains(&missing_cwd.display().to_string()),
            "the reason must not name the cwd path: {reason}"
        );
        assert!(
            !reason.contains("does-not-exist"),
            "the reason must not name the cwd path: {reason}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_plan_node_under_a_marked_parent_directory_binds_the_workspace_root() -> TestResult
    {
        let temp = temp_dir()?;
        // A project marker *above* the inherited workspace (`<temp>/workspace`):
        // `discover_project` resolves `<temp>` as the project root. Since R0-F
        // the narrowing binds the sandbox to `<temp>/workspace` regardless.
        std::fs::write(temp.path().join("Cargo.toml"), "[workspace]\n")
            .map_err(ctx("write project marker"))?;
        let store = Arc::new(JobStore::new(temp.path()));
        let contract = contract_for("t-1", &[]);
        admit(
            &store,
            &ready_record_of_kind(
                "marked-parent-job",
                JobKind::Custom(PLAN_NODE_JOB_KIND.to_owned()),
                plan_node_input(Some("t-1"), &contract)?,
            )?,
        )?;
        let plan = InMemoryPlanStore::new();
        plan.apply(
            PlanAction::Create {
                plan_id: PlanId::new("p-test"),
                goal: "test goal".to_owned(),
            },
            "test",
        )
        .map_err(ctx("create plan"))?;
        // C-PLAN: `AddNode` now accepts only `Draft` nodes
        // (`harw-plan/src/validate.rs::validate_add_node`). Insert the node as
        // `Draft` (the fixture default) and move it to `Ready` via the
        // allowed `Draft -> Ready` transition, atomically in one batch against
        // the store's current revision.
        let mut node = harw_plan::testing::base_node("t-1");
        node.kind = PlanNodeKind::Research;
        node.assignment = Some(harw_plan::types::Assignment {
            worker: "test-runtime".to_owned(),
            attempt: 0,
            job: Some("marked-parent-job".to_owned()),
        });
        let node_id = node.id.clone();
        let expected_rev = plan.revision();
        plan.apply_batch(
            &PlanId::new("p-test"),
            vec![
                PlanAction::AddNode { node },
                PlanAction::SetStatus {
                    id: node_id.clone(),
                    status: PlanNodeStatus::Ready,
                    reason: None,
                },
                PlanAction::SetStatus {
                    id: node_id,
                    status: PlanNodeStatus::InProgress,
                    reason: None,
                },
            ],
            "test",
            expected_rev,
        )
        .map_err(ctx("add node"))?;
        let plan: Arc<dyn PlanStore> = Arc::new(plan);
        let inherited = sandbox_with(temp.path(), &[Permission::ReadWorkspace])?;
        let services = Arc::new(PlanNodeServices::new(
            plan,
            inherited.clone(),
            "test-runtime".to_owned(),
        ));
        let provider = Arc::new(RecordingModelProvider::new());

        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Some(services),
            job_context(temp.path())?,
        )
        .await;

        assert_eq!(completed, 1, "the plan job must reach a terminal state");
        // An assignment label on a hand-built record cannot impersonate a
        // bridge admission, even if the filesystem root itself is correct.
        assert!(provider.recorded().is_empty());
        assert!(matches!(completion_of(&store, "marked-parent-job")?, JobOutcome::Blocked { .. }));

        // The bound root itself: the same narrowing the worker uses binds the
        // assembly's sandbox (and spawn context) to exactly the derived root,
        // while project discovery still stops at the marked parent.
        let payload = PlanNodePayload::parse(&plan_node_input(Some("t-1"), &contract)?)
            .map_err(ctx("bridge payload must parse"))?;
        let derived =
            derive_plan_node_sandbox(&inherited, &contract, PlanNodeKind::Research, false)
                .map_err(ctx("derivation must succeed"))?;
        let (entry, narrowing) = plan_node_narrowing(&payload, PlanNodeKind::Research, &derived);
        assert_eq!(
            narrowing.workspace_root.as_deref(),
            Some(derived.workspace().canonical_root())
        );
        let runtime = runtime_root_under(temp.path())?;
        let assembly = job_assembly(JobAssemblyInputs {
            entry,
            home: &runtime.home,
            cwd: derived.workspace().canonical_root(),
            principal: job_principal("test-runtime"),
            session_id: SessionId::from_str("durable-job-marked-parent"),
            state_store: job_state_store(temp.path()),
            job_store: Arc::new(JobStore::new(temp.path())),
            model: Arc::new(EchoModelProvider::new("x")),
            narrowing: Some(narrowing),
        })
        .map_err(ctx("plan-node assembly below a marked parent must build"))?;
        let canonical_temp = temp
            .path()
            .canonicalize()
            .map_err(ctx("canonicalize temp"))?;
        assert_eq!(assembly.project().project_root, canonical_temp);
        assert_eq!(
            assembly.sandbox().workspace().canonical_root(),
            derived.workspace().canonical_root(),
            "the assembly binds the workspace root, not the marked parent"
        );
        assert_eq!(
            assembly
                .spawn_context()
                .sandbox
                .workspace()
                .canonical_root(),
            derived.workspace().canonical_root()
        );
        assert_eq!(
            ensure_same_workspace_root(assembly.sandbox(), &derived),
            Ok(())
        );
        Ok(())
    }
}

#[cfg(test)]
mod prompt_claim_guard_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_core::{EchoModelProvider, RecordingModelProvider};
    use harw_job_runtime::{Budget, BudgetUsage, Job, JobScope, Lease, RetryPolicy, StoredJob};
    use harw_mcp_server::supervisor::McpJobBudgetLimits;
    use harw_types::{ApprovalActor, ChannelId, PeerId, TenantId, TokenUsage, WorkId, WorkspaceId};

    // ── Fixtures ──────────────────────────────────────────────────────────

    pub(super) fn temp_dir() -> TestResult<tempfile::TempDir> {
        tempfile::tempdir().map_err(ctx("temp directory"))
    }

    pub(super) fn operator_scope() -> JobScope {
        JobScope::new(
            TenantId::from_str("tenant"),
            WorkspaceId::from_str("workspace"),
            ApprovalActor::Operator {
                id: "operator".to_owned(),
            },
        )
    }

    pub(super) fn record(
        id: &str,
        input: serde_json::Value,
        budget: Budget,
        scope: JobScope,
    ) -> TestResult<StoredJob> {
        let now = Timestamp::now();
        let mut job = Job::new(
            WorkId::from_str(id),
            JobKind::Worker,
            budget,
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            now,
        );
        job.mark_ready(now).map_err(ctx("mark_ready"))?;
        Ok(StoredJob {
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
        })
    }

    pub(super) fn admit(store: &JobStore, record: &StoredJob) -> TestResult {
        store.admit(record).map_err(ctx("admit"))?;
        Ok(())
    }

    pub(super) fn failure_reason(store: &JobStore, id: &str) -> TestResult<String> {
        let stored = store.get(&WorkId::from_str(id)).map_err(ctx("get job"))?;
        match stored.completion.map(|completion| completion.outcome) {
            Some(JobOutcome::Failed { reason }) => Ok(reason),
            other => Err(TestError::Unexpected(format!(
                "job '{id}' must have failed, got {other:?}"
            ))),
        }
    }

    pub(super) async fn run_once(
        store: &Arc<JobStore>,
        root: &Path,
        provider: Arc<dyn ModelProvider>,
    ) -> TestResult {
        run_job_worker_once(
            Arc::clone(store),
            Arc::new(JobExecutionRegistry::new()),
            provider,
            None,
            job_context_with_submitters(root, operator_submitters())?,
        )
        .await;
        Ok(())
    }

    // Die Einreicher-Menge passend zu `operator_scope` (Operator `operator`).
    fn operator_submitters() -> Arc<BTreeSet<String>> {
        Arc::new(BTreeSet::from(["operator".to_owned()]))
    }

    // Worker-Kontext mit Temp-Home (`harw_home::ensure_home`) und Temp-cwd
    // unter `root`; Transkripte liegen direkt unter `root`.
    fn job_context_with_submitters(
        root: &Path,
        configured_submitters: Arc<BTreeSet<String>>,
    ) -> TestResult<Arc<JobWorkerContext>> {
        let home = root.join("runtime-home");
        let cwd = root.join("runtime-cwd");
        harw_home::ensure_home(&home).map_err(ctx("scaffold home"))?;
        std::fs::create_dir_all(&cwd).map_err(ctx("create cwd"))?;
        Ok(Arc::new(JobWorkerContext {
            transcript_root: root.to_path_buf(),
            configured_submitters,
            runtime_root: Some(JobRuntimeRoot { home, cwd }),
            knowledge: None,
            verify_runner: None,
        }))
    }

    // Claimt einen zugelassenen Job als dieser Worker (`WORKER_ID`).
    pub(super) fn claim_as_worker(store: &JobStore, id: &str) -> TestResult<JobClaim> {
        store
            .claim(
                &WorkId::from_str(id),
                &ClaimRequest {
                    worker_id: WORKER_ID.to_owned(),
                    lease_ttl: SignedDuration::from_secs(LEASE_TTL_SECONDS),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("claim"))
    }

    pub(super) fn empty_request() -> harw_core::ModelRequest {
        harw_core::ModelRequest::new(
            harw_extension_api::LoadedInstructions {
                system_prompt: String::new(),
                fragments: Vec::new(),
            },
            Vec::new(),
            harw_core::ConversationHistory::new(),
            Vec::new(),
        )
    }

    /// Antwortet sofort mit fester Usage und zählt die Aufrufe.
    pub(super) struct FixedUsageProvider {
        pub(super) calls: AtomicUsize,
        pub(super) tokens_per_call: u64,
    }

    impl ModelProvider for FixedUsageProvider {
        fn respond<'a>(&'a self, _request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut response = harw_core::ModelResponse::text("fixed");
            response.usage = TokenUsage {
                cache_separate: false,
                input_tokens: self.tokens_per_call,
                output_tokens: 0,
                reasoning_tokens: None,
                cached_tokens: None,
                cache_write_tokens: None,
            };
            Box::pin(async move { Ok(response) })
        }
    }

    /// Antwortet nie und zählt die Aufrufe.
    struct NeverRespondingProvider {
        calls: Arc<AtomicUsize>,
    }

    impl ModelProvider for NeverRespondingProvider {
        fn respond<'a>(&'a self, _request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending::<
                Result<harw_core::ModelResponse, harw_core::ModelError>,
            >())
        }
    }

    // ── Scope ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_prompt_job_with_input_addressing_another_workspace_fails_without_model_call()
    -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "foreign-workspace",
                serde_json::json!({"task": "summarize", "workspace": "other-workspace"}),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        admit(
            &store,
            &record(
                "foreign-scope",
                serde_json::json!({"task": "summarize", "scope": {"tenant": "other-tenant"}}),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());

        run_once(
            &store,
            temp.path(),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
        )
        .await?;

        assert!(
            provider.recorded().is_empty(),
            "a scope mismatch must never reach the model"
        );
        for id in ["foreign-workspace", "foreign-scope"] {
            let reason = failure_reason(&store, id)?;
            assert!(reason.starts_with("scope:"), "{id}: {reason}");
            assert!(
                !reason.contains("other-"),
                "reason must not echo input: {reason}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_prompt_job_with_matching_declared_scope_still_runs() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "matching-scope",
                serde_json::json!({
                    "task": "summarize",
                    "workspace": "workspace",
                    "scope": {"tenant": "tenant", "workspace": "workspace"}
                }),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());

        run_once(
            &store,
            temp.path(),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
        )
        .await?;

        assert_eq!(provider.recorded().len(), 1);
        let stored = store
            .get(&WorkId::from_str("matching-scope"))
            .map_err(ctx("get"))?;
        assert!(matches!(
            stored.completion.map(|completion| completion.outcome),
            Some(JobOutcome::Succeeded { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_prompt_job_from_a_channel_peer_or_malformed_scope_fails_without_model_call()
    -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "channel-peer",
                serde_json::json!({"task": "summarize"}),
                Budget::unbounded(),
                JobScope::new(
                    TenantId::from_str("tenant"),
                    WorkspaceId::from_str("workspace"),
                    ApprovalActor::ChannelPeer {
                        channel: ChannelId::from_str("telegram"),
                        peer: PeerId::from_str("peer"),
                    },
                ),
            )?,
        )?;
        admit(
            &store,
            &record(
                "padded-workspace",
                serde_json::json!({"task": "summarize"}),
                Budget::unbounded(),
                JobScope::new(
                    TenantId::from_str("tenant"),
                    // Leere IDs weist schon die Deserialisierung ab; ein
                    // Rand-Leerzeichen erreicht den Worker und passt nicht.
                    WorkspaceId::from_str(" workspace"),
                    ApprovalActor::Operator {
                        id: "operator".to_owned(),
                    },
                ),
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());

        run_once(
            &store,
            temp.path(),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
        )
        .await?;

        assert!(provider.recorded().is_empty());
        for id in ["channel-peer", "padded-workspace"] {
            let reason = failure_reason(&store, id)?;
            assert!(reason.starts_with("scope:"), "{id}: {reason}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_prompt_claim_held_by_another_worker_fails_without_model_call() -> TestResult {
        let temp = temp_dir()?;
        let store = JobStore::new(temp.path());
        admit(
            &store,
            &record(
                "foreign-lease",
                serde_json::json!({"task": "summarize"}),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let claim = store
            .claim(
                &WorkId::from_str("foreign-lease"),
                &ClaimRequest {
                    worker_id: "some-other-worker".to_owned(),
                    lease_ttl: SignedDuration::from_secs(LEASE_TTL_SECONDS),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("claim"))?;
        let provider = Arc::new(RecordingModelProvider::new());

        let outcome = execute_prompt_claim(
            claim,
            serde_json::json!({"task": "summarize"}),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::new(JobStore::new(temp.path())),
            WorkerExecutionControl::new(),
            &*job_context_with_submitters(temp.path(), operator_submitters())?,
        )
        .await;

        assert!(provider.recorded().is_empty());
        match outcome {
            JobOutcome::Failed { reason } => assert!(reason.starts_with("scope:"), "{reason}"),
            other => {
                return Err(TestError::Unexpected(format!(
                    "a foreign claim must fail, got {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn test_check_prompt_claim_scope_rejects_unconfigured_submitter() -> TestResult {
        let temp = temp_dir()?;
        let store = JobStore::new(temp.path());
        let input = serde_json::json!({"task": "summarize"});
        admit(
            &store,
            &record(
                "unconfigured",
                input.clone(),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let claim = claim_as_worker(&store, "unconfigured")?;

        for submitters in [
            BTreeSet::new(),
            BTreeSet::from(["other-operator".to_owned()]),
            // Exakter Vergleich: keine Normalisierung von Groß/Klein oder Rand.
            BTreeSet::from(["Operator".to_owned(), " operator".to_owned()]),
        ] {
            assert_eq!(
                check_prompt_claim_scope(&claim, &input, &submitters),
                Err("scope: Einreicher ist kein konfigurierter MCP-Principal".to_owned()),
                "submitters: {submitters:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_check_prompt_claim_scope_accepts_configured_submitter() -> TestResult {
        let temp = temp_dir()?;
        let store = JobStore::new(temp.path());
        let input = serde_json::json!({"task": "summarize"});
        admit(
            &store,
            &record(
                "configured",
                input.clone(),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let claim = claim_as_worker(&store, "configured")?;
        let submitters = BTreeSet::from(["alpha".to_owned(), "operator".to_owned()]);

        assert_eq!(
            check_prompt_claim_scope(&claim, &input, &submitters),
            Ok(())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_run_job_worker_once_unconfigured_submitter_fails_without_model_call() -> TestResult
    {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "removed-principal",
                serde_json::json!({"prompt": "hello"}),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let provider = Arc::new(RecordingModelProvider::new());

        let completed = run_job_worker_once(
            Arc::clone(&store),
            Arc::new(JobExecutionRegistry::new()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            None,
            job_context_with_submitters(
                temp.path(),
                Arc::new(BTreeSet::from(["someone-else".to_owned()])),
            )?,
        )
        .await;

        assert_eq!(completed, 1, "the rejected job must reach a terminal state");
        assert_eq!(
            provider.recorded().len(),
            0,
            "an unconfigured submitter must never reach the model"
        );
        assert_eq!(
            failure_reason(&store, "removed-principal")?,
            "scope: Einreicher ist kein konfigurierter MCP-Principal"
        );
        Ok(())
    }

    // ── Budget ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_prompt_job_over_its_token_budget_fails_with_a_budget_reason() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "token-overrun",
                serde_json::json!({"prompt": "hello"}),
                Budget {
                    max_tokens: Some(1),
                    max_wall: None,
                    max_tool_calls: None,
                },
                operator_scope(),
            )?,
        )?;

        // `EchoModelProvider` meldet je Aufruf mindestens 1 Input- und 1
        // Output-Token (`approx(..).max(1)`), also mehr als das Limit 1.
        run_once(
            &store,
            temp.path(),
            Arc::new(EchoModelProvider::new("done")),
        )
        .await?;

        let reason = failure_reason(&store, "token-overrun")?;
        assert!(reason.starts_with("budget:"), "{reason}");
        assert!(reason.contains("tokens"), "{reason}");
        Ok(())
    }

    #[tokio::test]
    async fn test_token_ledger_refuses_every_model_round_after_an_overrun() -> TestResult {
        let inner = Arc::new(FixedUsageProvider {
            calls: AtomicUsize::new(0),
            tokens_per_call: 10,
        });
        let ledger = PromptTokenLedger::new(
            Budget {
                max_tokens: Some(15),
                max_wall: None,
                max_tool_calls: None,
            },
            BudgetUsage::default(),
        );
        let budgeted = BudgetedModelProvider {
            inner: Arc::clone(&inner) as Arc<dyn ModelProvider>,
            ledger: Arc::clone(&ledger),
        };

        assert!(budgeted.respond(empty_request()).await.is_ok());
        assert!(ledger.exceeded().is_none());
        assert!(
            budgeted.respond(empty_request()).await.is_err(),
            "20 tokens exceed the limit of 15"
        );
        let Some(reason) = ledger.exceeded() else {
            return Err(TestError::Unexpected(
                "the overrun must close the ledger".into(),
            ));
        };
        assert!(reason.starts_with("budget:"), "{reason}");
        assert!(budgeted.respond(empty_request()).await.is_err());
        assert_eq!(
            inner.calls.load(Ordering::SeqCst),
            2,
            "a closed ledger must never reach the inner provider"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_token_ledger_refuses_a_round_once_the_limit_is_reached_exactly() {
        let inner = Arc::new(FixedUsageProvider {
            calls: AtomicUsize::new(0),
            tokens_per_call: 10,
        });
        let ledger = PromptTokenLedger::new(
            Budget {
                max_tokens: Some(10),
                max_wall: None,
                max_tool_calls: None,
            },
            BudgetUsage::default(),
        );
        let budgeted = BudgetedModelProvider {
            inner: Arc::clone(&inner) as Arc<dyn ModelProvider>,
            ledger: Arc::clone(&ledger),
        };

        assert!(budgeted.respond(empty_request()).await.is_ok());
        assert!(budgeted.respond(empty_request()).await.is_err());
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        assert!(ledger.exceeded().is_some());
    }

    #[tokio::test]
    async fn test_prompt_job_over_its_wall_clock_budget_fails_and_stops_the_turn() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "wall-overrun",
                serde_json::json!({"prompt": "hang"}),
                Budget {
                    max_tokens: None,
                    max_wall: Some(SignedDuration::from_millis(50)),
                    max_tool_calls: None,
                },
                operator_scope(),
            )?,
        )?;
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(NeverRespondingProvider {
            calls: Arc::clone(&calls),
        });

        let finished = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_once(&store, temp.path(), provider),
        )
        .await;
        let Ok(run_result) = finished else {
            return Err(TestError::Unexpected(
                "the wall-clock budget must end the job".into(),
            ));
        };
        run_result?;

        let reason = failure_reason(&store, "wall-overrun")?;
        assert!(reason.starts_with("budget:"), "{reason}");
        assert!(reason.contains("wall-clock"), "{reason}");
        let calls_at_failure = calls.load(Ordering::SeqCst);
        assert!(calls_at_failure <= 1, "{calls_at_failure}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_at_failure,
            "the aborted turn must not call the model again"
        );
        Ok(())
    }

    #[test]
    fn test_effective_prompt_budget_never_exceeds_the_mcp_ceiling() {
        let ceiling = McpJobBudgetLimits::server_default();

        assert_eq!(
            effective_prompt_budget(&Budget::unbounded()),
            ceiling.as_budget()
        );
        assert_eq!(
            effective_prompt_budget(&Budget {
                max_tokens: Some(u64::MAX),
                max_wall: Some(SignedDuration::from_hours(24)),
                max_tool_calls: Some(u32::MAX),
            }),
            ceiling.as_budget()
        );
        let small = Budget {
            max_tokens: Some(7),
            max_wall: Some(SignedDuration::from_secs(3)),
            max_tool_calls: Some(1),
        };
        assert_eq!(effective_prompt_budget(&small), small);
    }

    #[test]
    fn test_prompt_wall_allowance_is_bounded_by_budget_and_lease() -> TestResult {
        let now = Timestamp::now();
        let lease = Lease::acquire(
            WorkId::from_str("wall"),
            WORKER_ID,
            now,
            SignedDuration::from_secs(120),
        )
        .map_err(ctx("lease"))?;
        let budget = |wall: SignedDuration| Budget {
            max_tokens: Some(1),
            max_wall: Some(wall),
            max_tool_calls: Some(1),
        };

        let short = prompt_wall_allowance(
            &budget(SignedDuration::from_secs(10)),
            &BudgetUsage::default(),
            &lease,
            now,
        )
        .map_err(TestError::Unexpected)?;
        assert_eq!(short.duration, std::time::Duration::from_secs(10));
        assert!(short.reason.starts_with("budget:"), "{}", short.reason);

        let long = prompt_wall_allowance(
            &budget(SignedDuration::from_secs(600)),
            &BudgetUsage::default(),
            &lease,
            now,
        )
        .map_err(TestError::Unexpected)?;
        assert_eq!(
            long.duration,
            std::time::Duration::from_secs((120 - PROMPT_LEASE_COMMIT_MARGIN_SECONDS) as u64)
        );
        assert!(long.reason.starts_with("lease:"), "{}", long.reason);

        let spent = BudgetUsage {
            tokens: 0,
            wall: SignedDuration::from_secs(10),
            tool_calls: 0,
        };
        let exhausted =
            prompt_wall_allowance(&budget(SignedDuration::from_secs(10)), &spent, &lease, now);
        assert!(matches!(exhausted, Err(ref reason) if reason.starts_with("budget:")));

        let expired = prompt_wall_allowance(
            &budget(SignedDuration::from_secs(10)),
            &BudgetUsage::default(),
            &lease,
            lease.expires_at,
        );
        assert!(matches!(expired, Err(ref reason) if reason.starts_with("lease:")));
        Ok(())
    }

    // ── Usage-Persistierung ───────────────────────────────────────────────

    pub(super) fn tokens_used(total: u64) -> TokenUsage {
        TokenUsage {
            cache_separate: false,
            input_tokens: total,
            output_tokens: 0,
            reasoning_tokens: None,
            cached_tokens: None,
            cache_write_tokens: None,
        }
    }

    #[tokio::test]
    async fn persisted_ledger_flush_writes_usage_to_the_job_store() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "usage-flush",
                serde_json::json!({"prompt": "hello"}),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let claim = claim_as_worker(&store, "usage-flush")?;
        let ledger = PromptTokenLedger::persisted(
            Budget::unbounded(),
            claim.job.usage.clone(),
            Arc::clone(&store),
            claim.token.clone(),
        );

        ledger
            .charge_round(&tokens_used(7))
            .map_err(TestError::Unexpected)?;
        ledger.flush().await.map_err(ctx("flush"))?;

        let stored = store
            .get(&WorkId::from_str("usage-flush"))
            .map_err(ctx("get job"))?;
        assert_eq!(stored.job.usage.tokens, 7);
        assert!(ledger.exceeded().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn ledger_closes_when_the_lease_is_lost_during_flush() -> TestResult {
        let temp = temp_dir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        admit(
            &store,
            &record(
                "usage-lease-lost",
                serde_json::json!({"prompt": "hello"}),
                Budget::unbounded(),
                operator_scope(),
            )?,
        )?;
        let claim = claim_as_worker(&store, "usage-lease-lost")?;
        let mut stale_token = claim.token.clone();
        stale_token.nonce.push_str("-stale");
        let ledger = PromptTokenLedger::persisted(
            Budget::unbounded(),
            claim.job.usage.clone(),
            Arc::clone(&store),
            stale_token,
        );

        ledger
            .charge_round(&tokens_used(3))
            .map_err(TestError::Unexpected)?;
        let flushed = ledger.flush().await;
        assert!(
            matches!(flushed, Err(UsageFlushError::LeaseLost)),
            "{flushed:?}"
        );

        let Some(reason) = ledger.exceeded() else {
            return Err(TestError::Unexpected(
                "a lost lease must close the ledger".into(),
            ));
        };
        assert!(reason.starts_with("lease:"), "{reason}");
        assert!(ledger.admit_round().is_err());
        let stored = store
            .get(&WorkId::from_str("usage-lease-lost"))
            .map_err(ctx("get job"))?;
        assert_eq!(stored.job.usage.tokens, 0, "a stale token must not write");
        Ok(())
    }

    #[test]
    fn snapshot_never_decreases_below_the_starting_usage() {
        let start = BudgetUsage {
            tokens: 5,
            wall: SignedDuration::from_secs(10),
            tool_calls: 2,
        };
        let ledger = PromptTokenLedger::new(Budget::unbounded(), start.clone());

        let first = ledger.snapshot();
        assert!(first.tokens >= start.tokens);
        assert!(first.wall >= start.wall);
        assert!(first.tool_calls >= start.tool_calls);

        let second = ledger.snapshot();
        assert!(second.wall >= first.wall);
    }
}
