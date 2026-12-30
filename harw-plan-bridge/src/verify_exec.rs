//! Ausführung von Verifikationsschritten — aus deklarierten Prüfungen wird
//! zitierfähige Evidenz.
//!
//! # Verantwortungsbereich
//! `harw_plan::VerificationStep` (an jedem [`harw_plan::Criterion`]) und
//! `harw_agent_dsl::ir_v2::Verification::commands` beschreiben, *wie* ein
//! Ziel nachgewiesen wird. Bis hierher hat sie niemand ausgeführt; Ziele
//! wurden allein an angehängter Evidenz gemessen. [`VerificationExecutor`]
//! schließt die Lücke: **ein** Verifikationslauf pro Aufruf über eine Liste
//! von Schritten (zentral, auf Wellen-Ebene), sequentiell, optional mit
//! frühem Abbruch ([`StopPolicy`]).
//!
//! | Schritt                       | Ergebnis                                                     |
//! |-------------------------------|--------------------------------------------------------------|
//! | `Command { cmd, expect_exit }`| im Sandbox-Runner ausgeführt, Exit-Code verglichen            |
//! | `Artifact { path }`           | Existenz + Inhalts-Digest unter der Workspace-Wurzel          |
//! | `TraceEvent` / `Manual`       | immer [`VerifyOutcome::Unverifiable`] (Trace/Mensch nötig)    |
//!
//! # Fail closed — nie „bestanden" ohne Beleg
//! - Befehle laufen **nie** unsandboxed auf dem Host. Die Ausführung liegt
//!   hinter dem Trait [`VerifyRunner`]; die Produktions-Implementierung
//!   [`CoordinatorVerifyRunner`] reicht jeden Befehl als `JobSpec` mit
//!   [`SandboxProfileName::WorkspaceBuild`] und
//!   [`SandboxRequirement::Required`] an den Job-Coordinator
//!   (`harw-job-runtime`) — der verweigert den Start, wenn der Sandbox-
//!   Backend nicht jede Dimension durchsetzt. Ohne Backend liefert
//!   [`NoSandboxRunner`] bzw. der Coordinator
//!   [`RunnerError::NoSandbox`] → [`VerifyOutcome::Unverifiable`].
//! - Zusätzlich prüft der Executor selbst den zurückgemeldeten
//!   [`SandboxReport`]: ist er nicht vollständig `enforced`, wird das
//!   Ergebnis verworfen (Unverifiable), auch wenn der Exit-Code passt.
//! - `cmd` wird **ohne Shell** in Wörter zerlegt (einfache/doppelte
//!   Anführungszeichen, Backslash). Shell-Syntax (Pipes, Umleitungen,
//!   `$`-Expansion, Globs, `;`, `&&`, Variablenzuweisungen …) wird nicht
//!   nachgebildet, sondern als Unverifiable abgelehnt — der Befehl erreicht
//!   den Runner dann gar nicht.
//! - Ein unbekannter Exit, ein Runner-Fehler, ein leerer Lauf: Unverifiable.
//! - Eine Prüfung darf nicht ändern, was sie prüft. Enthält der Lauf einen
//!   Befehl, vergleicht der Executor den Workspace vor dem ersten und nach dem
//!   letzten Schritt: Inhalts-Digest, Modus und Linkziel, nicht Länge oder
//!   Zeit. Jede Abweichung und jeder nicht vergleichbare Zustand (I/O-Fehler,
//!   Grenze überschritten) macht **alle** Schritte Unverifiable, auch
//!   gescheiterte. **Nicht** verglichen werden nur das oberste `target/` und
//!   [`VerifyConfig::service_dirs`]. Eine Prüfung, die woanders schreibt
//!   (verschachteltes `target/`, `__pycache__`, `Cargo.lock`, ein
//!   aufgefrischter `.git/index`), ist damit absichtlich Unverifiable.
//!
//! # Evidenz
//! Ein ausgeführter Befehl ergibt ein [`EvidenceRef`], dessen Art aus dem
//! Befehl abgeleitet wird ([`infer_evidence_kind`]: `cargo test`/`nextest`
//! → `CargoTest`, `cargo clippy` → `Clippy`, sonst `Other`) und dessen
//! `digest` über das Ende der Ausgabe gebildet wird (nur der Schwanz bis
//! [`VerifyConfig::output_tail_bytes`] je Strom bleibt, siehe
//! [`CommandTrace::material`] für die exakt gehashten Bytes). Artefakte
//! liefern `Other` mit dem Digest des Dateiinhalts.
//!
//! # Exportierte Typen
//! [`VerificationExecutor`], [`VerifyConfig`], [`StopPolicy`],
//! [`VerifyRunner`], [`CommandRequest`], [`CommandRun`], [`CommandExit`],
//! [`RunnerError`], [`NoSandboxRunner`], [`CoordinatorVerifyRunner`],
//! [`VerifyRun`], [`VerifyRunOutcome`], [`RunVerdict`], [`StepReport`],
//! [`VerifyOutcome`], [`StepFailure`], [`CommandTrace`],
//! [`infer_evidence_kind`], [`steps_from_ir`], [`steps_from_commands`].
//!
//! # Concurrency — eine Verifikation je Workspace, prozessübergreifend
//! [`VerificationExecutor`] ist zustandslos bis auf seinen Runner und die
//! Konfiguration; `Send + Sync`, sobald der Runner es ist. Innerhalb eines
//! Laufs sind alle Schritte strikt sequentiell. Über Läufe *und Prozesse*
//! hinweg gilt zusätzlich: höchstens eine Verifikation je Workspace zur
//! selben Zeit. Mehrere Work-Driver-Läufe oder Jobs auf demselben Workspace
//! dürfen nicht parallel `cargo` starten — das füllt `target/` mit
//! widersprüchlichen Build-Zuständen, kämpft um Cargos eigenen Lock und
//! verifiziert Zwischenzustände, die es nach dem letzten Schritt nie gab.
//!
//! Durchgesetzt wird das über eine exklusive `fs4`-Advisory-Lock-Datei unter
//! `<workspace_root>/.harw/verify.lock` (Verzeichnis und Datei werden bei
//! Bedarf angelegt). [`VerificationExecutor::run`] nimmt sie **vor** dem
//! ersten Schritt und hält sie über die gesamte Befehlsliste; eine
//! [`WorkspaceLockGuard`] gibt sie beim Drop frei (auch bei Panic/frühem
//! `return` — RAII, kein manuelles Aufräumen nötig). Das Warten ist
//! begrenzt ([`VerifyConfig::lock_timeout`], Standard 30 Minuten) und pollt
//! (`try_lock` + Sleep, siehe [`DEFAULT_LOCK_POLL_INTERVAL`]) statt
//! blockierend zu warten. Läuft der Deckel ab, bevor die Sperre frei wird,
//! liefert `run` [`VerifyRunOutcome::Busy`] — **kein** [`VerifyOutcome::Failed`]
//! und keinen Testfehlschlag: kein Schritt lief, keine Evidenz wurde
//! erzeugt oder verworfen. Ein Aufrufer (Work-Driver) soll das als „später
//! erneut versuchen" lesen, nicht als Scheitern des Ziels.
//!
//! Artefakt-Prüfungen lesen blockierend vom Dateisystem (begrenzt durch
//! [`VerifyConfig::max_artifact_bytes`]).
//!
//! Der Workspace-Vergleich liest den ganzen Workspace zweimal, begrenzt durch
//! [`VerifyConfig::max_snapshot_entries`] und
//! [`VerifyConfig::max_snapshot_bytes`]; unter Tokio läuft er im
//! Blocking-Pool. Die Sperre bleibt bis nach dem zweiten Lesen gehalten.
//!
//! # Fehler
//! Keine `Result`-Rückgabe: jeder Fehlschlag ist ein Ergebnis
//! ([`VerifyOutcome::Failed`] oder [`VerifyOutcome::Unverifiable`]) — ein
//! Verifikationslauf kann nicht „abstürzen" und dabei still als bestanden
//! gelten.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use fs4::FileExt;
use harw_agent_dsl::ir_v2::Verification;
use harw_job_runtime::{
    Coordinator, CoordinatorStore, Executor, ExitOutcome, JobResult, JobSpec, JobSpecEnvelope,
    LifecycleState, ResourceRequest, RuntimeError, SandboxProfileName, SandboxReport,
    SandboxRequirement, WorkspacePath,
};
use harw_plan::{EvidenceKind, EvidenceRef, VerificationStep};
use harw_types::ContentDigest;
use jiff::SignedDuration;
use time::OffsetDateTime;

/// Standard-Zeitdeckel je Befehl.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(600);
/// Standard: so viele Bytes vom Ende jedes Ausgabestroms bleiben erhalten.
pub const DEFAULT_OUTPUT_TAIL_BYTES: usize = 64 * 1024;
/// Standard: größtes Artefakt, das gehasht wird.
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// Standard: wie lange [`VerificationExecutor::run`] auf die
/// Workspace-Sperre wartet, bevor es [`VerifyRunOutcome::Busy`] liefert.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Abstand zwischen zwei `try_lock`-Versuchen beim Warten auf die Sperre.
pub const DEFAULT_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Standard: so viele Einträge darf der Workspace-Vergleich höchstens umfassen.
pub const DEFAULT_MAX_SNAPSHOT_ENTRIES: usize = 400_000;
/// Standard: so viele Bytes liest der Workspace-Vergleich je Erfassung höchstens.
pub const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Build-Ausgabe direkt unter der Workspace-Wurzel; wird nicht verglichen.
const BUILD_OUTPUT_DIR: &str = "target";
/// Stückgröße beim Hashen von Dateien für den Workspace-Vergleich.
const HASH_CHUNK_BYTES: usize = 1024 * 1024;
/// So viele geänderte Pfade nennt ein Grund höchstens.
const MAX_REPORTED_CHANGES: usize = 3;
/// So viele Zeichen eines Pfads nennt ein Grund höchstens.
const MAX_REPORTED_PATH_CHARS: usize = 80;
/// Verzeichnis unter der Workspace-Wurzel, das die Lock-Datei hält.
const LOCK_DIR_NAME: &str = ".harw";
/// Name der Advisory-Lock-Datei im [`LOCK_DIR_NAME`]-Verzeichnis.
const LOCK_FILE_NAME: &str = "verify.lock";

/// Kennung des Digest-Materials eines Befehls (Version des Formats).
const COMMAND_MATERIAL_TAG: &str = "harw-verify-command/v1";

// ---------------------------------------------------------------------------
// Runner-Vertrag
// ---------------------------------------------------------------------------

/// Ein Befehl, fertig zerlegt, für die sandboxed Ausführung.
///
/// # Description
/// `program` und `args` stammen aus der shell-freien Zerlegung von
/// `VerificationStep::Command::cmd`; `raw` ist der Originaltext (nur für
/// Diagnose und Lokator). Das Arbeitsverzeichnis ist immer die
/// Workspace-Wurzel des Runners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    /// Programm (vom Runner aufgelöst, nicht von einer Shell).
    pub program: String,
    /// Argumente, unverändert.
    pub args: Vec<String>,
    /// Originaltext des Schritts.
    pub raw: String,
    /// Wanduhr-Deckel; der Runner muss ihn durchsetzen.
    pub timeout: Duration,
    /// Bytes je Strom, die der Executor behält (Hinweis für den Runner).
    pub output_tail_bytes: usize,
}

/// Wie ein Befehl endete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandExit {
    /// Normales Ende mit diesem Status.
    Exited(i32),
    /// Durch ein Signal beendet.
    Signaled {
        /// Rohe Signalnummer.
        signal: i32,
    },
    /// Der Zeitdeckel ist abgelaufen.
    TimedOut,
    /// Der Status war nicht beobachtbar.
    Unknown,
}

impl fmt::Display for CommandExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(code) => write!(f, "exited {code}"),
            Self::Signaled { signal } => write!(f, "signaled {signal}"),
            Self::TimedOut => f.write_str("timed_out"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Normal exit observed live and checked against the coordinator's fenced
/// completion. This identifies the verifier process only, never its parent job.
/// No wire constructor: captured output is not recoverable from the sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTerminal {
    /// Submitted verifier job.
    pub job: harw_types::WorkId,
    /// Exact initial claim, excluding retries and recovered attempts.
    pub attempt: harw_job_runtime::AttemptId,
    /// Observed exit, independent of the step's expectation.
    pub code: i32,
    completion: ContentDigest,
    original: (harw_types::WorkId, harw_job_runtime::AttemptId, i32),
    workspace: PathBuf,
    step: Option<(usize, i32)>,
    material: ContentDigest,
    sandbox: SandboxReport,
    truncated: bool,
}

impl CommandTerminal {
    /// Domain-separated fingerprint of the checked process job and exact attempt.
    pub fn completion_digest(&self) -> ContentDigest { self.completion }

    /// Checks the public identity against the original coordinator observation.
    /// Use [`StepReport::verified_command_terminal`] to check the report as well.
    #[must_use]
    pub fn is_intact(&self) -> bool {
        self.job == self.original.0 && self.attempt == self.original.1 && self.code == self.original.2
    }

    fn matches(&self, trace: &CommandTrace, evidence: &EvidenceRef) -> bool {
        self.is_intact()
            && evidence.locator == format!("job:{}", self.job)
            && trace.exit == CommandExit::Exited(self.code)
            && trace.sandbox == self.sandbox
            && trace.truncated == self.truncated
            && evidence.digest == Some(self.material)
            && ContentDigest::of(&trace.material) == self.material
    }
}

/// Was ein Runner über einen ausgeführten Befehl meldet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRun {
    /// Fenced process observation, absent for synthetic runners and abnormal exits.
    pub terminal: Option<CommandTerminal>,
    /// Wie der Befehl endete.
    pub exit: CommandExit,
    /// Erfasste Standardausgabe (der Executor behält nur das Ende).
    pub stdout: Vec<u8>,
    /// Erfasste Standardfehlerausgabe (der Executor behält nur das Ende).
    pub stderr: Vec<u8>,
    /// Der Runner hat selbst schon Ausgabe verworfen (z. B. die Mitte
    /// zwischen Kopf und Ende beim Job-Coordinator).
    pub upstream_truncated: bool,
    /// Tatsächlich durchgesetzte Sandbox — pro Dimension, nie ein `bool`.
    pub sandbox: SandboxReport,
    /// Lokator des Laufs (z. B. `job:<WorkId>`), falls der Runner einen hat.
    pub locator: Option<String>,
}

/// Warum ein Runner einen Befehl nicht (vertrauenswürdig) ausführen konnte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    /// Kein Sandbox-Backend verfügbar oder die Anforderung ist nicht
    /// erfüllbar. Der Befehl lief **nicht**.
    NoSandbox {
        /// Begründung.
        reason: String,
    },
    /// Jeder andere Fehler der Ausführungsschicht (Store, Spawn, Spec).
    Backend {
        /// Begründung.
        reason: String,
    },
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSandbox { reason } => write!(f, "no sandbox: {reason}"),
            Self::Backend { reason } => write!(f, "runner: {reason}"),
        }
    }
}

impl std::error::Error for RunnerError {}

/// Führt einen [`CommandRequest`] sandboxed aus.
///
/// # Description
/// Die einzige Stelle, an der Verifikationsbefehle Prozesse werden.
/// Implementierungen **müssen** in einer Sandbox ausführen und
/// [`RunnerError::NoSandbox`] liefern, statt auf dem Host auszuweichen;
/// sie müssen den Zeitdeckel durchsetzen und den erreichten
/// [`SandboxReport`] ehrlich melden. Tests injizieren hier einen
/// Fake-Runner und brauchen so kein `bwrap`.
///
/// # Concurrency
/// Der Executor ruft `run` sequentiell auf; das Future muss `Send` sein,
/// damit ein Lauf auf einem Multi-Thread-Runtime gespawnt werden kann.
pub trait VerifyRunner {
    /// Führt `request` aus.
    ///
    /// # Errors
    /// [`RunnerError::NoSandbox`], wenn keine ausreichende Sandbox
    /// verfügbar ist (der Befehl lief nicht); [`RunnerError::Backend`]
    /// für alle übrigen Fehler.
    fn run(
        &self,
        request: &CommandRequest,
    ) -> impl Future<Output = Result<CommandRun, RunnerError>> + Send;
}

/// Runner für Hosts ohne Sandbox-Backend: verweigert jeden Befehl.
///
/// # Description
/// Die ehrliche Wahl für eine Composition-Root, die keinen Backend hat —
/// jeder `Command`-Schritt wird [`VerifyOutcome::Unverifiable`], nie
/// „bestanden" und nie unsandboxed ausgeführt.
#[derive(Debug, Clone, Default)]
pub struct NoSandboxRunner {
    reason: Option<String>,
}

impl NoSandboxRunner {
    /// Ein Runner, der mit `reason` ablehnt.
    #[must_use]
    pub fn with_reason(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
        }
    }
}

impl VerifyRunner for NoSandboxRunner {
    async fn run(&self, _request: &CommandRequest) -> Result<CommandRun, RunnerError> {
        Err(RunnerError::NoSandbox {
            reason: self
                .reason
                .clone()
                .unwrap_or_else(|| "no sandbox backend configured".to_owned()),
        })
    }
}

// ---------------------------------------------------------------------------
// Produktions-Runner über den Job-Coordinator
// ---------------------------------------------------------------------------

/// [`VerifyRunner`] über den Job-Coordinator von `harw-job-runtime`.
///
/// # Description
/// Jeder Befehl wird ein `JobSpec` (Arbeitsverzeichnis: Workspace-Wurzel
/// des Coordinators, Profil standardmäßig
/// [`SandboxProfileName::WorkspaceBuild`], **immer**
/// [`SandboxRequirement::Required`], Zeitdeckel aus dem Request, explizite
/// Umgebung aus [`Self::with_env`] — nichts wird geerbt). Damit gelten
/// cgroup-Grenzen, Deadline-Durchsetzung und der ehrliche
/// [`SandboxReport`] des Coordinators. Ein Executor ohne Sandbox-Backend
/// (`LinuxSandboxBackend::None`) lässt den Job-Körper gar nicht erst
/// laufen; das erscheint hier als [`RunnerError::NoSandbox`].
///
/// Das Profil darf in den Workspace schreiben; ob ein Befehl das außerhalb der
/// Build-Ausgabe tat, erkennt der [`VerificationExecutor`].
///
/// # Grenzen
/// Der Coordinator behält Anfang und Ende jedes Stroms
/// (`CoordinatorConfig::output_capture`); der Executor nimmt davon das Ende
/// als Evidence. Fehlt eine Mitte, meldet
/// [`CommandRun::upstream_truncated`] das. Die Workspace-Wurzel des Coordinators
/// sollte [`VerifyConfig::workspace_root`] entsprechen.
///
/// # Concurrency
/// Wie [`Coordinator`]: billig zu klonen, `Send + Sync`. `run` muss in
/// einem Tokio-Runtime laufen (Vorgabe von `Coordinator::submit`).
pub struct CoordinatorVerifyRunner<S, E> {
    coordinator: Coordinator<S, E>,
    #[cfg(unix)]
    retained_source_retired:std::sync::atomic::AtomicBool,
    profile: SandboxProfileName,
    resources: ResourceRequest,
    env: Vec<(String, String)>,
}

impl<S, E> fmt::Debug for CoordinatorVerifyRunner<S, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoordinatorVerifyRunner")
            .field("profile", &self.profile)
            .field("resources", &self.resources)
            .field(
                "env",
                &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl<S, E> CoordinatorVerifyRunner<S, E> {
    /// Runner über `coordinator`, Profil `WorkspaceBuild`, keine Limits
    /// außer dem Zeitdeckel, leere Umgebung.
    #[must_use]
    pub fn new(coordinator: Coordinator<S, E>) -> Self {
        Self {
            coordinator,
            #[cfg(unix)]
            retained_source_retired:std::sync::atomic::AtomicBool::new(false),
            profile: SandboxProfileName::WorkspaceBuild,
            resources: ResourceRequest::default(),
            env: Vec::new(),
        }
    }

    /// Setzt das Sandbox-Profil (z. B. `NoNetwork` für Offline-Prüfungen).
    #[must_use]
    pub fn with_profile(mut self, profile: SandboxProfileName) -> Self {
        self.profile = profile;
        self
    }

    /// Setzt Ressourcen-Limits (Speicher, PIDs, CPU). `wall_timeout` wird
    /// je Befehl vom Request überschrieben.
    #[must_use]
    pub fn with_resources(mut self, resources: ResourceRequest) -> Self {
        self.resources = resources;
        self
    }

    /// Fügt eine Umgebungsvariable hinzu (z. B. `PATH`, `CARGO_HOME`).
    #[must_use]
    pub fn with_env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    /// Baut die Job-Hülle für `request`.
    fn envelope(&self, request: &CommandRequest) -> Result<JobSpecEnvelope, RunnerError> {
        let timeout =
            SignedDuration::try_from(request.timeout).map_err(|error| RunnerError::Backend {
                reason: format!("timeout {:?} out of range: {error}", request.timeout),
            })?;
        let mut builder = JobSpec::command(request.program.clone())
            .args(request.args.iter().cloned())
            .workspace(WorkspacePath::root())
            .resources(self.resources.clone())
            .timeout(timeout)
            .sandbox(self.profile)
            .sandbox_requirement(SandboxRequirement::Required);
        for (name, value) in &self.env {
            builder = builder.env(name.clone(), value.clone());
        }
        let spec = builder.build().map_err(|error| RunnerError::Backend {
            reason: format!("invalid job spec: {error}"),
        })?;
        JobSpecEnvelope::new(spec).map_err(|error| RunnerError::Backend {
            reason: format!("invalid job spec: {error}"),
        })
    }
}

/// A read-only view borrowed from the actual verifier coordinator, not
/// a store locator, reusable grant, executable runner or model input.
/// It cannot be constructed from a persisted receipt or a raw filesystem
/// path. The current directory check is metadata only; payload I/O is
/// always through the already opened coordinator-owned descriptor.
#[cfg(unix)]
#[must_use]
pub struct RetainedVerifierSource<'a> {
    store:&'a harw_job_store::RecordStore<harw_job_runtime::StoredJob>,
    config:&'a harw_job_runtime::CoordinatorConfig,
    root:PathBuf,
    retired:&'a std::sync::atomic::AtomicBool,
}
#[cfg(unix)]
fn verifier_root_current(root:&Path,store:&harw_job_store::RecordStore<harw_job_runtime::StoredJob>)->bool {
    use std::os::unix::fs::MetadataExt;
    let opened=store.root_dir().try_clone().ok().and_then(|d|d.into_std_file().metadata().ok());
    std::fs::symlink_metadata(root).ok().zip(opened).is_some_and(|(path,fd)|
        path.is_dir() && fd.is_dir() && (path.dev(),path.ino())==(fd.dev(),fd.ino()))
}
#[cfg(unix)]
impl<E:Executor> CoordinatorVerifyRunner<harw_job_store::FsJobRecordStore,E> {
    /// The concrete composition owner may revoke its retained source when
    /// the already configured physical mount is detected as unavailable.
    /// This is irreversible for this coordinator and grants no authority.
    pub fn retire_retained_source(&self){
        self.retained_source_retired.store(true,std::sync::atomic::Ordering::Release);
    }

    /// Only the dedicated normal WorkDriver verifier with the exact current
    /// configured workspace and physical profile store can lend this view.
    /// No generic store or nonmatching configuration is silently mounted.
    pub fn retained_source(&self,home:&Path,workspace:&Path)->Option<RetainedVerifierSource<'_>> {
        use std::sync::atomic::Ordering;
        let config=self.coordinator.config();
        if self.retained_source_retired.load(Ordering::Acquire)
            || config.runner_id.as_str()!="work-driver-verify"
            || config.workspace_root.as_path()!=workspace || !workspace.is_absolute()
        {return None;}
        let expected=harw_job_runtime::CoordinatorConfig::new(config.runner_id.clone(),workspace);
        if config.scope!=expected.scope || config.retry!=expected.retry{return None;}
        let root=home.join("jobs").join("verify").join("records");
        let store=self.coordinator.store().records();
        if !root.is_absolute() || !verifier_root_current(&root,store){return None;}
        Some(RetainedVerifierSource{store,config,root,retired:&self.retained_source_retired})
    }
}
#[cfg(unix)]
impl RetainedVerifierSource<'_> {
    fn current(&self)->bool {
        use std::sync::atomic::Ordering;
        if self.retired.load(Ordering::Acquire) || !verifier_root_current(&self.root,self.store){
            self.retired.store(true,Ordering::Release);
            return false;
        }
        true
    }
    /// Both views must borrow the identical original coordinator allocation,
    /// not just equivalent scope, path, inode or serialized receipt. A
    /// separately opened coordinator at the same path cannot satisfy this.
    pub fn same_owner(&self,other:&RetainedVerifierSource<'_>)->bool{
        std::ptr::eq(self.store,other.store)
            && std::ptr::eq(self.config,other.config)
            && std::ptr::eq(self.retired,other.retired)
            && self.root==other.root && self.current() && other.current()
    }

    /// Independently match the caller's already admitted profile and
    /// workspace before reading any retained process receipt.
    pub fn matches_scope(&self,home:&Path,workspace:&Path)->bool {
        self.root==home.join("jobs").join("verify").join("records")
            && self.config.workspace_root.as_path()==workspace && self.current()
    }
    /// Retained normal disposition under this exact coordinator descriptor.
    /// Budget/lifetime/read failures remain errors rather than unavailable
    /// observations. No model or process is invoked here.
    pub fn disposition(&self,raw:&str,job:&harw_types::WorkId,attempt:&harw_job_runtime::AttemptId,
        code:i32,expected:ContentDigest,budget:&harw_job_store::bounded_source::SourceReadBudget,
        live:&mut dyn FnMut()->bool)
        ->Result<Option<RetainedProcessDisposition>,harw_job_store::bounded_source::SourceReadRefusal> {
        let mut gate=|| self.current() && live();
        retained_command_disposition_bounded_config(self.store,self.config,raw,job,attempt,code,expected,
            budget,&mut gate)
    }
}

impl<S: CoordinatorStore, E: Executor> VerifyRunner for CoordinatorVerifyRunner<S, E> {
    async fn run(&self, request: &CommandRequest) -> Result<CommandRun, RunnerError> {
        let words = split_command(&request.raw).map_err(|reason| RunnerError::Backend { reason })?;
        if words.first() != Some(&request.program) || words.get(1..) != Some(request.args.as_slice()) {
            return Err(inconsistent_result());
        }
        let envelope = self.envelope(request)?;
        let handle = self
            .coordinator
            .submit(envelope.clone())
            .await
            .map_err(runner_error)?;
        let job = handle.id().clone();
        let attempt = handle.attempt_id().clone();
        let result = handle.wait().await.map_err(runner_error)?;
        if result.job_id != job || result.attempt_id != attempt {
            return Err(inconsistent_result());
        }
        let coordinator = self.coordinator.clone();
        let request = request.clone();
        tokio::task::spawn_blocking(move || {
            // Read the same sidecar used by Coordinator::finalized_attempt.
            // Check the exact input and spawn history on these same snapshots.
            let store = coordinator.store();
            let stored = store.load_job(&job).map_err(|_| inconsistent_result())?;
            let bytes = store.read_attempt(attempt.as_str())
                .map_err(|_| inconsistent_result())?
                .ok_or_else(inconsistent_result)?;
            let record = harw_job_runtime::coordinator::AttemptRecord::<E::Identity>::from_bytes(
                attempt.as_str(), &bytes,
            ).map_err(runner_error)?;
            checked_command_run(coordinator.config(), &request, &envelope, &stored, &record, result)
        })
        .await
        .map_err(|_| inconsistent_result())?
    }
}

fn inconsistent_result() -> RunnerError {
    RunnerError::Backend {
        reason: "verifier result has no matching live, fenced process attempt".to_owned(),
    }
}

fn completion_binding<I>(
    config: &harw_job_runtime::CoordinatorConfig, raw: &str,
    stored: &harw_job_runtime::StoredJob,
    record: &harw_job_runtime::coordinator::AttemptRecord<I>, code: i32,
) -> Option<ContentDigest> {
    Some(ContentDigest::of(&serde_json::to_vec(&(
        "harw.verifier.completion/v2", &config.workspace_root, raw, stored,
        &record.attempt_id, &record.runner_id, record.updated_at, code,
    )).ok()?))
}

/// Operational disposition of an independently reread normal verifier exit.
/// This is distinct from whether the declared verification expectation was
/// met. A normal exit of 7 can be `Failed` here and pass an expected-7 step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainedProcessDisposition { Succeeded, Failed }

/// Recheck one retained verifier result without constructing a coordinator,
/// reading command output, starting a job or touching the workspace.
/// The caller has already checked the journal, owner, project and task.
#[must_use]
pub fn retained_command_matches(
    home: &Path, workspace: &Path, raw: &str, job: &harw_types::WorkId,
    attempt: &harw_job_runtime::AttemptId, code: i32, expected: ContentDigest,
) -> bool {
    retained_command_disposition(home, workspace, raw, job, attempt, code, expected).is_some()
}

/// Return the actual terminal attempt disposition only after the same exact
/// store, input, completion, normal-exit and sidecar checks. Missing or
/// unverifiable receipts have no disposition; they are not failed criteria.
#[must_use]
pub fn retained_command_disposition(
    home: &Path, workspace: &Path, raw: &str, job: &harw_types::WorkId,
    attempt: &harw_job_runtime::AttemptId, code: i32, expected: ContentDigest,
) -> Option<RetainedProcessDisposition> {
    use harw_job_runtime::coordinator::{ATTEMPTS_SIDECAR, AttemptRecord, attempt_id_for};
    use harw_job_runtime::{CoordinatorConfig, RunnerId, StoredJob};
    use harw_job_store::RecordStore;
    let read = || -> Option<RetainedProcessDisposition> {
        if attempt_id_for(job, 1).ok()?.ne(attempt) { return None; }
        let store = RecordStore::<StoredJob>::open_existing_ambient(
            &home.join("jobs").join("verify").join("records"),
        ).ok()??;
        let stored = store.load(job.as_str()).ok()?;
        let bytes = store.read_sidecar(ATTEMPTS_SIDECAR, attempt.as_str()).ok()??;
        let record = AttemptRecord::<serde_json::Value>::from_bytes(attempt.as_str(), &bytes).ok()?;
        let config = CoordinatorConfig::new(RunnerId::new("work-driver-verify").ok()?, workspace);
        if &stored.job.id != job || &record.attempt_id != attempt
            || !retained_exit(&config, raw, &stored, &record, code, expected)
            || store.load(job.as_str()).ok()? != stored
            || store.read_sidecar(ATTEMPTS_SIDECAR, attempt.as_str()).ok()?? != bytes
        { return None; }
        match record.state {
            LifecycleState::Succeeded => Some(RetainedProcessDisposition::Succeeded),
            LifecycleState::Failed => Some(RetainedProcessDisposition::Failed),
            _ => None,
        }
    };
    read()
}

/// A distinct bounded observation path for an already admitted verifier
/// store. The caller must own the physical store and exact workspace; this
/// function cannot acquire that authority by opening a caller-provided path.
/// Missing/unmatched receipts remain unavailable, never a failed criterion.
/// Read exhaustion, cancellation, malformed storage and changes are errors,
/// which must invalidate the entire enclosing observation, not become None.
/// The same cumulative budget must be shared with the other source reads.
#[cfg(unix)]
pub fn retained_command_disposition_bounded(
    store:&harw_job_store::RecordStore<harw_job_runtime::StoredJob>,
    workspace:&Path,raw:&str,job:&harw_types::WorkId,
    attempt:&harw_job_runtime::AttemptId,code:i32,expected:ContentDigest,
    budget:&harw_job_store::bounded_source::SourceReadBudget,
    live:&mut dyn FnMut()->bool,
)->Result<Option<RetainedProcessDisposition>,harw_job_store::bounded_source::SourceReadRefusal> {
    use harw_job_runtime::{CoordinatorConfig,RunnerId};
    use harw_job_store::bounded_source::SourceReadRefusal as E;
    let runner=RunnerId::new("work-driver-verify").map_err(|_|{budget.retire();E::Invalid})?;
    let config=CoordinatorConfig::new(runner,workspace);
    retained_command_disposition_bounded_config(store,&config,raw,job,attempt,code,expected,budget,live)
}

#[cfg(unix)]
fn retained_command_disposition_bounded_config(
    store:&harw_job_store::RecordStore<harw_job_runtime::StoredJob>,
    config:&harw_job_runtime::CoordinatorConfig,raw:&str,job:&harw_types::WorkId,
    attempt:&harw_job_runtime::AttemptId,code:i32,expected:ContentDigest,
    budget:&harw_job_store::bounded_source::SourceReadBudget,
    live:&mut dyn FnMut()->bool,
)->Result<Option<RetainedProcessDisposition>,harw_job_store::bounded_source::SourceReadRefusal> {
    use harw_job_runtime::coordinator::{ATTEMPTS_SIDECAR,AttemptRecord,attempt_id_for};
    use harw_job_store::bounded_source::SourceReadRefusal as E;
    const MAX_RECEIPT_BYTES:u64=1024*1024;
    let read=(||{
        budget.check(live)?;
        if attempt_id_for(job,1).ok().as_ref()!=Some(attempt){return Ok(None);}
        let Some(stored)=store.read_bounded_record(job.as_str(),MAX_RECEIPT_BYTES,budget,live)?
            else {return Ok(None);};
        let Some(bytes)=store.read_bounded_sidecar(ATTEMPTS_SIDECAR,attempt.as_str(),MAX_RECEIPT_BYTES,budget,live)?
            else {return Ok(None);};
        let record=AttemptRecord::<serde_json::Value>::from_bytes(attempt.as_str(),&bytes)
            .map_err(|_|E::Invalid)?;
        budget.check(live)?;
        if &stored.job.id!=job || &record.attempt_id!=attempt
            || !retained_exit(config,raw,&stored,&record,code,expected) {
            budget.check(live)?;
            return Ok(None);
        }
        if store.read_bounded_record(job.as_str(),MAX_RECEIPT_BYTES,budget,live)?.as_ref()!=Some(&stored)
            || store.read_bounded_sidecar(ATTEMPTS_SIDECAR,attempt.as_str(),MAX_RECEIPT_BYTES,budget,live)?.as_ref()!=Some(&bytes) {
            return Err(E::Changed);
        }
        budget.check(live)?;
        Ok(match record.state {
            LifecycleState::Succeeded=>Some(RetainedProcessDisposition::Succeeded),
            LifecycleState::Failed=>Some(RetainedProcessDisposition::Failed),
            _=>None,
        })
    })();
    if read.is_err(){budget.retire();}
    read
}

fn retained_exit<I>(
    config: &harw_job_runtime::CoordinatorConfig, raw: &str,
    stored: &harw_job_runtime::StoredJob,
    record: &harw_job_runtime::coordinator::AttemptRecord<I>, code: i32, expected: ContentDigest,
) -> bool {
    use harw_job_runtime::{JobKind, LifecycleEvent};
    let (Some(start), Some(deadline), Some(completed)) =
        (record.started_at, record.deadline, stored.completion.as_ref()) else { return false };
    let Ok(envelope) = serde_json::from_value::<JobSpecEnvelope>(stored.input.clone()) else { return false };
    let Ok(words) = split_command(raw) else { return false };
    let end = if code == 0 { LifecycleEvent::Succeed } else { LifecycleEvent::Fail };
    let state = if code == 0 { LifecycleState::Succeeded } else { LifecycleState::Failed };
    stored.job.kind == JobKind::Custom("process".into()) && stored.cancellation.is_none()
        && stored.lease_epoch == 1 && stored.job.attempts == 0
        && envelope.version == JobSpecEnvelope::CURRENT_VERSION
        && envelope.spec.sandbox == SandboxRequirement::Required
        && envelope.spec.working_dir == WorkspacePath::root()
        && words.first() == Some(&envelope.spec.program)
        && words.get(1..) == Some(envelope.spec.args.as_slice())
        && record.matches_completion(stored, &config.scope, &config.runner_id, &record.attempt_id)
        && record.state == state && record.exit == Some(ExitOutcome::Exited(code))
        && record.cancellation.is_none() && !record.recovered
        && record.sandbox.is_some_and(|s| s.satisfies(SandboxRequirement::Required))
        && start >= stored.submitted_at && start <= record.updated_at
        && record.updated_at <= completed.completed_at && stored.job.updated_at == completed.completed_at
        && !deadline.is_expired(completed.completed_at)
        && record.transitions.iter().map(|t| t.event()).eq([
            LifecycleEvent::Claim, LifecycleEvent::Start, LifecycleEvent::Spawned, end,
        ])
        && completion_binding(config, raw, stored, record, code) == Some(expected)
}

fn checked_command_run<I>(
    config: &harw_job_runtime::CoordinatorConfig,
    request: &CommandRequest,
    envelope: &JobSpecEnvelope,
    stored: &harw_job_runtime::StoredJob,
    record: &harw_job_runtime::coordinator::AttemptRecord<I>,
    result: JobResult,
) -> Result<CommandRun, RunnerError> {
    use harw_job_runtime::{JobKind, LifecycleEvent};
    let attempt = &result.attempt_id;
    if envelope.spec.program != request.program
        || envelope.spec.args != request.args
        || envelope.spec.sandbox != SandboxRequirement::Required
        || envelope.spec.working_dir != WorkspacePath::root()
        || envelope.spec.resources.wall_timeout != Some(
            SignedDuration::try_from(request.timeout).map_err(|_| inconsistent_result())?,
        )
        || stored.job.id != result.job_id
        || stored.job.kind != JobKind::Custom("process".into())
        || stored.cancellation.is_some()
        || stored.lease_epoch != 1
        || stored.job.attempts != 0
        || &harw_job_runtime::coordinator::attempt_id_for(&result.job_id, 1)
            .map_err(runner_error)? != attempt
        || stored.input != serde_json::to_value(envelope).map_err(|_| inconsistent_result())?
        || !record.matches_completion(stored, &config.scope, &config.runner_id, attempt)
        || record.state != result.state
        || record.exit != result.exit
        || record.sandbox != result.sandbox
        || record.cancellation != result.cancellation
        || record.reason != result.reason
        || record.recovered != result.recovered
    {
        return Err(inconsistent_result());
    }
    let mut run = command_run_from(result)?;
    let CommandExit::Exited(code) = run.exit else {
        return Ok(run);
    };
    let (Some(start), Some(deadline), Some(completed)) =
        (record.started_at, record.deadline, stored.completion.as_ref())
    else {
        return Err(inconsistent_result());
    };
    let end = if code == 0 { LifecycleEvent::Succeed } else { LifecycleEvent::Fail };
    if start < stored.submitted_at || start > record.updated_at
        || record.updated_at > completed.completed_at
        || stored.job.updated_at != completed.completed_at
        || deadline.is_expired(completed.completed_at)
        || !record.transitions.iter().map(|t| t.event()).eq([
            LifecycleEvent::Claim, LifecycleEvent::Start, LifecycleEvent::Spawned, end,
        ])
    {
        return Err(inconsistent_result());
    }
    let (stdout, cut_out) = keep_tail(&run.stdout, request.output_tail_bytes);
    let (stderr, cut_err) = keep_tail(&run.stderr, request.output_tail_bytes);
    run.terminal = Some(CommandTerminal {
        job: record.job_id.clone(),
        attempt: record.attempt_id.clone(),
        code,
        completion: completion_binding(config, &request.raw, stored, record, code)
            .ok_or_else(inconsistent_result)?,
        original: (record.job_id.clone(), record.attempt_id.clone(), code),
        workspace: config.workspace_root.clone(),
        step: None,
        material: ContentDigest::of(&command_material(&request.raw, run.exit, stdout, stderr)),
        sandbox: run.sandbox,
        truncated: run.upstream_truncated || cut_out || cut_err,
    });
    Ok(run)
}

/// Ordnet einen Coordinator-Fehler ein: alles, was die Sandbox betrifft,
/// ist `NoSandbox` (der Job-Körper lief nicht).
fn runner_error(error: RuntimeError) -> RunnerError {
    match error {
        RuntimeError::SandboxRequirementNotMet { .. }
        | RuntimeError::Sandbox { .. }
        | RuntimeError::Unsupported { .. } => RunnerError::NoSandbox {
            reason: error.to_string(),
        },
        other => RunnerError::Backend {
            reason: other.to_string(),
        },
    }
}

/// Übersetzt ein [`JobResult`] in einen [`CommandRun`].
fn command_run_from(result: JobResult) -> Result<CommandRun, RunnerError> {
    if result.recovered
        || result.output_truncated != (result.stdout_omitted > 0 || result.stderr_omitted > 0)
        || (result.cancellation.is_some()
            && !(result.state == LifecycleState::TimedOut
                && result.cancellation == Some(harw_job_runtime::CancellationCause::Deadline)))
    {
        return Err(inconsistent_result());
    }
    let exit = match (result.state, result.exit) {
        (LifecycleState::TimedOut, _) => CommandExit::TimedOut,
        (LifecycleState::Succeeded, Some(ExitOutcome::Exited(0))) if result.reason.is_none() => {
            CommandExit::Exited(0)
        }
        (LifecycleState::Failed, Some(exit @ ExitOutcome::Exited(code)))
            if code != 0 && result.reason.as_ref() == Some(&exit.to_string()) =>
        {
            CommandExit::Exited(code)
        }
        (LifecycleState::Failed, Some(ExitOutcome::Signaled { signal, .. })) => {
            CommandExit::Signaled { signal }
        }
        (LifecycleState::Lost, Some(ExitOutcome::Unknown)) => CommandExit::Unknown,
        (_, Some(_)) => return Err(inconsistent_result()),
        (state, None) => {
            // Der Job-Körper lief nicht (Start verweigert oder gescheitert).
            let reason = result
                .reason
                .clone()
                .unwrap_or_else(|| format!("job ended in state {state} without running"));
            return Err(match result.sandbox {
                Some(report) if !report.satisfies(SandboxRequirement::Required) => {
                    RunnerError::NoSandbox { reason }
                }
                _ => RunnerError::Backend { reason },
            });
        }
    };
    let Some(sandbox) = result.sandbox.filter(|s| s.satisfies(SandboxRequirement::Required)) else {
        return Err(RunnerError::NoSandbox {
            reason: format!(
                "job {} reported insufficient sandbox enforcement; result discarded",
                result.job_id
            ),
        });
    };
    // Der Coordinator behält Kopf + Ende jedes Stroms; als Beleg zählt das
    // Ende (Testfehler und Zusammenfassungen stehen hinten). Ohne Lücke ist
    // `*_tail` die vollständige Ausgabe.
    Ok(CommandRun {
        terminal: None,
        exit,
        stdout: result.stdout_tail().to_vec(),
        stderr: result.stderr_tail().to_vec(),
        upstream_truncated: result.output_truncated,
        sandbox,
        locator: Some(format!("job:{}", result.job_id)),
    })
}

// ---------------------------------------------------------------------------
// Konfiguration und Ergebnis
// ---------------------------------------------------------------------------

/// Wann ein Lauf vorzeitig endet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopPolicy {
    /// Alle Schritte ausführen (Standard).
    #[default]
    RunAll,
    /// Nach dem ersten [`VerifyOutcome::Failed`] aufhören.
    OnFailure,
    /// Nach dem ersten Schritt aufhören, der nicht bestanden hat.
    OnFirstNonPass,
}

/// Konfiguration eines [`VerificationExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyConfig {
    /// Workspace-Wurzel; Artefakt-Pfade sind relativ dazu.
    pub workspace_root: PathBuf,
    /// Akteur, der in [`EvidenceRef::actor`] steht.
    pub actor: String,
    /// Zeitdeckel je Befehl.
    pub command_timeout: Duration,
    /// Bytes vom Ende jedes Ausgabestroms, die behalten und gehasht werden.
    pub output_tail_bytes: usize,
    /// Größtes Artefakt, das gehasht wird; größere sind Unverifiable.
    pub max_artifact_bytes: u64,
    /// Vorzeitiger Abbruch.
    pub stop: StopPolicy,
    /// Wie lange auf die Workspace-Sperre gewartet wird, bevor
    /// [`VerificationExecutor::run`] [`VerifyRunOutcome::Busy`] liefert.
    pub lock_timeout: Duration,
    /// Höchstzahl der Einträge im Workspace-Vergleich; darüber ist der Lauf
    /// Unverifiable.
    pub max_snapshot_entries: usize,
    /// Höchstzahl der gelesenen Bytes je Erfassung des Workspace; darüber ist
    /// der Lauf Unverifiable.
    pub max_snapshot_bytes: u64,
    /// Verzeichnisse relativ zur Wurzel, in die der Dienst selbst während
    /// eines Laufs schreibt (z. B. seine Job-Datensätze). Sie werden wie
    /// `target/` **nicht** verglichen; leere Pfade bleiben wirkungslos.
    pub service_dirs: Vec<PathBuf>,
}

impl VerifyConfig {
    /// Konfiguration mit Standardwerten.
    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>, actor: impl Into<String>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            actor: actor.into(),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            output_tail_bytes: DEFAULT_OUTPUT_TAIL_BYTES,
            max_artifact_bytes: DEFAULT_MAX_ARTIFACT_BYTES,
            stop: StopPolicy::RunAll,
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
            max_snapshot_entries: DEFAULT_MAX_SNAPSHOT_ENTRIES,
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            service_dirs: Vec::new(),
        }
    }

    /// Setzt den Zeitdeckel je Befehl.
    #[must_use]
    pub fn with_command_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }

    /// Setzt die behaltene Ausgabelänge je Strom.
    #[must_use]
    pub fn with_output_tail_bytes(mut self, bytes: usize) -> Self {
        self.output_tail_bytes = bytes;
        self
    }

    /// Setzt die größte hashbare Artefaktgröße.
    #[must_use]
    pub fn with_max_artifact_bytes(mut self, bytes: u64) -> Self {
        self.max_artifact_bytes = bytes;
        self
    }

    /// Setzt die Abbruchpolitik.
    #[must_use]
    pub fn with_stop(mut self, stop: StopPolicy) -> Self {
        self.stop = stop;
        self
    }

    /// Setzt den Zeitdeckel fürs Warten auf die Workspace-Sperre.
    #[must_use]
    pub fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    /// Setzt die Grenzen des Workspace-Vergleichs (Einträge, gelesene Bytes).
    #[must_use]
    pub fn with_snapshot_limits(mut self, entries: usize, bytes: u64) -> Self {
        self.max_snapshot_entries = entries;
        self.max_snapshot_bytes = bytes;
        self
    }

    /// Setzt die nicht verglichenen Verzeichnisse des Dienstes.
    #[must_use]
    pub fn with_service_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.service_dirs = dirs;
        self
    }
}

/// Warum ein Schritt nicht bestanden hat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepFailure {
    /// Der Befehl endete mit einem anderen Exit-Code.
    ExitMismatch {
        /// Erwartet.
        expected: i32,
        /// Tatsächlich.
        actual: i32,
    },
    /// Der Befehl wurde durch ein Signal beendet.
    Signaled {
        /// Signalnummer.
        signal: i32,
    },
    /// Der Zeitdeckel ist abgelaufen.
    TimedOut {
        /// Der gesetzte Deckel.
        after: Duration,
    },
    /// Das Artefakt existiert nicht.
    ArtifactMissing {
        /// Der angefragte Pfad.
        path: String,
    },
    /// Das Artefakt ist keine reguläre Datei.
    ArtifactNotAFile {
        /// Der angefragte Pfad.
        path: String,
    },
    /// Der Pfad verlässt die Workspace-Wurzel (absolut, `..` oder Symlink).
    PathEscape {
        /// Der angefragte Pfad.
        path: String,
    },
}

impl fmt::Display for StepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExitMismatch { expected, actual } => {
                write!(f, "exit code {actual}, expected {expected}")
            }
            Self::Signaled { signal } => write!(f, "terminated by signal {signal}"),
            Self::TimedOut { after } => write!(f, "timed out after {after:?}"),
            Self::ArtifactMissing { path } => write!(f, "artifact '{path}' does not exist"),
            Self::ArtifactNotAFile { path } => {
                write!(f, "artifact '{path}' is not a regular file")
            }
            Self::PathEscape { path } => {
                write!(f, "path '{path}' escapes the workspace root")
            }
        }
    }
}

/// Ergebnis eines einzelnen Schritts.
#[derive(Debug, Clone)]
pub enum VerifyOutcome {
    /// Nachgewiesen; die Evidenz kann an den Knoten.
    Passed {
        /// Der Nachweis.
        evidence: EvidenceRef,
    },
    /// Widerlegt. `evidence` belegt den *Fehlschlag* (z. B. die rote
    /// Testausgabe) — sie darf nicht als Erfüllungsnachweis angehängt
    /// werden.
    Failed {
        /// Warum.
        failure: StepFailure,
        /// Beleg des Fehlschlags, falls es einen gibt.
        evidence: Option<EvidenceRef>,
    },
    /// Weder nachgewiesen noch widerlegt (keine Sandbox, Shell-Syntax,
    /// Trace/Mensch nötig, Runner-Fehler …). Zählt nie als bestanden.
    Unverifiable {
        /// Warum.
        reason: String,
    },
}

impl VerifyOutcome {
    /// Ob der Schritt bestanden hat.
    #[must_use]
    pub fn is_passed(&self) -> bool {
        matches!(self, Self::Passed { .. })
    }

    fn unverifiable(reason: impl Into<String>) -> Self {
        Self::Unverifiable {
            reason: reason.into(),
        }
    }
}

/// Spur eines ausgeführten Befehls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTrace {
    /// Fenced process observation, absent for synthetic runners and abnormal exits.
    pub terminal: Option<CommandTerminal>,
    /// Wie der Befehl endete.
    pub exit: CommandExit,
    /// Ende der Standardausgabe (höchstens `output_tail_bytes`).
    pub stdout_tail: Vec<u8>,
    /// Ende der Standardfehlerausgabe (höchstens `output_tail_bytes`).
    pub stderr_tail: Vec<u8>,
    /// Ob irgendwo Ausgabe verworfen wurde (hier oder im Runner).
    pub truncated: bool,
    /// Erreichte Sandbox.
    pub sandbox: SandboxReport,
    /// Exakt die Bytes, über die [`EvidenceRef::digest`] gebildet wurde.
    pub material: Vec<u8>,
}

/// Bericht zu einem Schritt eines Laufs.
#[derive(Debug, Clone)]
pub struct StepReport {
    /// Position in der übergebenen Liste.
    pub index: usize,
    /// Der Schritt selbst.
    pub step: VerificationStep,
    /// Ergebnis.
    pub outcome: VerifyOutcome,
    /// Spur, falls ein Befehl tatsächlich lief.
    pub trace: Option<CommandTrace>,
}

/// Exact outcome of one executed verification command, for native learning.
/// A failed expectation does not by itself establish the cause of the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeExpectation {
    Met,
    Violated,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCommandObservation {
    pub step_index: usize,
    pub evidence: ContentDigest,
    /// Identity of the approved command and expected exit, separate from the observed result.
    pub step: ContentDigest,
    pub expectation: NativeExpectation,
    pub expected_exit: i32,
    pub actual_exit: i32,
    pub output_truncated: bool,
}
/// Stable identity for a host-approved command expectation before a run.
/// No execution or permission; the exact scope and receipt are independent.
#[must_use]
pub fn native_command_step_digest(step: &VerificationStep) -> Option<ContentDigest> {
    let VerificationStep::Command { cmd, expect_exit } = step else {
        return None;
    };
    if cmd.is_empty() || cmd.len() > 16 * 1024 {
        return None;
    }
    let mut bytes = b"harw.native-command-step/v1\0".to_vec();
    bytes.extend_from_slice(&(cmd.len() as u32).to_be_bytes());
    bytes.extend_from_slice(cmd.as_bytes());
    bytes.extend_from_slice(&expect_exit.to_be_bytes());
    Some(ContentDigest::of(&bytes))
}

impl StepReport {
    /// Returns only an intact, coordinator-backed normal exit for this report.
    /// The caller still owns expectation, plan, parent lease and freshness checks.
    #[must_use]
    pub fn verified_command_terminal(&self) -> Option<&CommandTerminal> {
        self.native_command_observation()?;
        self.trace.as_ref()?.terminal.as_ref()
    }

    /// Projects an actual trusted verifier report into an observation the
    /// native experience engine may consume. No command, output bytes or
    /// locator are copied to the model. Timeout/signal/no sandbox/unknown
    /// and malformed reports are not causally verified failed expectations.
    /// A caller must still check the report's independently admitted scope
    /// and freshness; this is consistency, not a new verification authority.
    pub fn native_command_observation(&self) -> Option<NativeCommandObservation> {
        let VerificationStep::Command { cmd, expect_exit } = &self.step else {
            return None;
        };
        let trace = self.trace.as_ref()?;
        if !trace.sandbox.satisfies(SandboxRequirement::Required) {
            return None;
        }
        let CommandExit::Exited(actual) = trace.exit else {
            return None;
        };
        // Bound the advisory projection even when a caller configured a much
        // larger verifier trace. Never load logs or rerun a command here.
        if cmd.len() > 16 * 1024
            || trace.stdout_tail.len() > 256 * 1024
            || trace.stderr_tail.len() > 256 * 1024
        {
            return None;
        }
        let (evidence, expectation) = match &self.outcome {
            VerifyOutcome::Passed { evidence } if actual == *expect_exit => {
                (evidence, NativeExpectation::Met)
            }
            VerifyOutcome::Failed {
                failure:
                    StepFailure::ExitMismatch {
                        expected,
                        actual: failed,
                    },
                evidence: Some(evidence),
            } if *expected == *expect_exit && *failed == actual && actual != *expect_exit => {
                (evidence, NativeExpectation::Violated)
            }
            _ => return None,
        };
        let material = command_material(cmd, trace.exit, &trace.stdout_tail, &trace.stderr_tail);
        let digest = ContentDigest::of(&material);
        if material != trace.material
            || evidence.digest != Some(digest)
            || evidence.kind != infer_evidence_kind(cmd)
            || trace.terminal.as_ref().is_some_and(|t| {
                t.step != Some((self.index, *expect_exit)) || !t.matches(trace, evidence)
            })
        {
            return None;
        }
        Some(NativeCommandObservation {
            step_index: self.index,
            evidence: digest,
            step: native_command_step_digest(&self.step)?,
            expectation,
            expected_exit: *expect_exit,
            actual_exit: actual,
            output_truncated: trace.truncated,
        })
    }
}

/// Gesamturteil eines Laufs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunVerdict {
    /// Jeder Schritt bestand, und es gab mindestens einen.
    Passed,
    /// Mindestens ein Schritt ist gescheitert.
    Failed,
    /// Nichts gescheitert, aber nicht alles nachgewiesen (oder leer).
    Unverifiable,
}

/// Ergebnis eines Verifikationslaufs.
#[derive(Debug, Clone)]
pub struct VerifyRun {
    /// Berichte der ausgeführten Schritte, in Reihenfolge.
    pub steps: Vec<StepReport>,
    /// Zahl der übersprungenen Schritte nach einem frühen Abbruch.
    pub skipped: usize,
}

impl VerifyRun {
    /// Ob der Lauf vorzeitig endete.
    #[must_use]
    pub fn stopped_early(&self) -> bool {
        self.skipped > 0
    }

    /// Gesamturteil: ein Fehlschlag gewinnt; sonst bestanden nur, wenn
    /// jeder Schritt lief und bestand und es mindestens einen gab.
    #[must_use]
    pub fn verdict(&self) -> RunVerdict {
        if self
            .steps
            .iter()
            .any(|report| matches!(report.outcome, VerifyOutcome::Failed { .. }))
        {
            RunVerdict::Failed
        } else if !self.steps.is_empty()
            && self.skipped == 0
            && self.steps.iter().all(|report| report.outcome.is_passed())
        {
            RunVerdict::Passed
        } else {
            RunVerdict::Unverifiable
        }
    }

    /// Die Erfüllungsnachweise (nur bestandene Schritte).
    #[must_use]
    pub fn passing_evidence(&self) -> Vec<EvidenceRef> {
        self.steps
            .iter()
            .filter_map(|report| match &report.outcome {
                VerifyOutcome::Passed { evidence } => Some(evidence.clone()),
                _ => None,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Workspace-Sperre — höchstens eine Verifikation je Workspace, prozessübergreifend
// ---------------------------------------------------------------------------

/// Ergebnis von [`VerificationExecutor::run`]: entweder ist die
/// Befehlsliste gelaufen, oder die Workspace-Sperre war innerhalb von
/// [`VerifyConfig::lock_timeout`] nicht frei.
#[derive(Debug, Clone)]
pub enum VerifyRunOutcome {
    /// Die Sperre wurde genommen, alle Schritte liefen (oder wurden per
    /// [`StopPolicy`] übersprungen).
    Completed(VerifyRun),
    /// Eine andere Verifikation hielt die Sperre über den ganzen
    /// Zeitdeckel; **kein** Schritt lief. Kein [`VerifyOutcome::Failed`] und
    /// kein Testfehlschlag — der Aufrufer soll später erneut versuchen,
    /// statt das Ziel als gescheitert zu werten.
    Busy {
        /// Pfad der umkämpften Lock-Datei.
        lock_path: PathBuf,
        /// Wie lange gewartet wurde, bevor aufgegeben wurde.
        waited: Duration,
    },
}

impl VerifyRunOutcome {
    /// Der Lauf, falls die Sperre genommen wurde.
    #[must_use]
    pub fn completed(&self) -> Option<&VerifyRun> {
        match self {
            Self::Completed(run) => Some(run),
            Self::Busy { .. } => None,
        }
    }

    /// Ob dieser Aufruf mangels freier Sperre gar nicht lief.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
    }
}

/// Hält die exklusive `fs4`-Sperre auf `<workspace_root>/.harw/verify.lock`.
///
/// # Description
/// RAII: das Feld hält die einzige `File`-Handle, an der der OS-Lock hängt.
/// [`Drop`] gibt ihn explizit frei (`FileExt::unlock`); ein Fehler dabei
/// wird verschluckt — spätestens das Schließen der Handle löst die
/// Advisory-Lock ohnehin, es gibt keine sinnvolle Fehlerbehandlung im Drop.
#[derive(Debug)]
struct WorkspaceLockGuard {
    /// Hält den fd, an dem der OS-Lock hängt; nur für [`Drop`] gebraucht.
    file: File,
}

impl Drop for WorkspaceLockGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Öffnet (und legt bei Bedarf an) die Lock-Datei unter
/// `<workspace_root>/.harw/verify.lock`.
fn open_lock_file(workspace_root: &Path) -> io::Result<File> {
    let dir = workspace_root.join(LOCK_DIR_NAME);
    fs::create_dir_all(&dir)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE_NAME))
}

/// Ein einzelner, nicht blockierender Versuch, die Workspace-Sperre zu
/// nehmen.
///
/// # Description
/// Von der Wartelogik in [`acquire_workspace_lock`] getrennt, damit Tests
/// die Sperr-Mechanik direkt prüfen können — ohne async-Laufzeit und ohne
/// einen echten Verifikationsbefehl laufen zu lassen.
///
/// # Returns
/// `Ok(Some(guard))`, wenn die Sperre frei war und genommen wurde;
/// `Ok(None)`, wenn sie gerade eine andere Verifikation hält.
///
/// # Errors
/// [`io::Error`] bei Problemen mit Verzeichnis/Datei (z. B. keine
/// Schreibrechte); das ist kein Lock-Konflikt und wird nicht zu `Busy`.
fn try_lock_workspace(workspace_root: &Path) -> io::Result<Option<WorkspaceLockGuard>> {
    let file = open_lock_file(workspace_root)?;
    match FileExt::try_lock(&file) {
        Ok(()) => Ok(Some(WorkspaceLockGuard { file })),
        Err(fs4::TryLockError::WouldBlock) => Ok(None),
        Err(fs4::TryLockError::Error(error)) => Err(error),
    }
}

/// Wartet begrenzt auf die Workspace-Sperre: pollt `try_lock_workspace` im
/// Abstand von `poll_interval`, bis sie frei wird oder `timeout` verstrichen
/// ist.
///
/// # Description
/// Das Polling schläft mit [`std::thread::sleep`] statt mit einem
/// Runtime-Timer: das Nehmen der Sperre ist selbst ein blockierender
/// Syscall (wie die Artefakt-Prüfungen im selben Executor), und dieses
/// Crate bindet sich bewusst an keine bestimmte Async-Laufzeit — der
/// Produktions-Runner ([`CoordinatorVerifyRunner`]) läuft ohnehin auf
/// `tokio`, aber [`VerifyRunner`] selbst verspricht das nicht.
///
/// # Returns
/// `Ok(guard)`, sobald die Sperre genommen ist; `Err(waited)` mit der
/// tatsächlich verstrichenen Wartezeit, wenn `timeout` ablief.
///
/// # Errors
/// [`io::Error`] wird wie in [`try_lock_workspace`] sofort durchgereicht
/// (kein Retry auf echte I/O-Fehler).
async fn acquire_workspace_lock(
    workspace_root: &Path,
    timeout: Duration,
    poll_interval: Duration,
) -> io::Result<Result<WorkspaceLockGuard, Duration>> {
    let start = Instant::now();
    loop {
        if let Some(guard) = try_lock_workspace(workspace_root)? {
            return Ok(Ok(guard));
        }
        let waited = start.elapsed();
        if waited >= timeout {
            return Ok(Err(waited));
        }
        std::thread::sleep(poll_interval.min(timeout - waited));
    }
}

// ---------------------------------------------------------------------------
// Workspace-Vergleich — eine Prüfung darf nicht ändern, was sie prüft
// ---------------------------------------------------------------------------

/// Inhalt eines Eintrags im [`WorkspaceState`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryContent {
    /// Verzeichnis; seine Einträge stehen selbst im Zustand.
    Directory,
    /// Reguläre Datei.
    File {
        /// Digest über die Digests der Stücke (siehe [`hash_file`]).
        digest: ContentDigest,
    },
    /// Symlink; nie verfolgt.
    Symlink {
        /// Das Ziel, wie es im Link steht.
        target: PathBuf,
    },
    /// FIFO, Socket, Gerät; die Art steckt in [`EntryState::mode`].
    Special,
}

/// Vergleichbarer Zustand eines Eintrags. Bewusst ohne Zeiten, Inode und
/// Größe: eine Zeit lässt sich zurücksetzen, der Rest folgt aus dem Inhalt.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryState {
    mode: u32,
    content: EntryContent,
}

/// Zustand des Workspace, Pfade relativ zur Wurzel (die Wurzel selbst steht
/// unter dem leeren Pfad).
type WorkspaceState = BTreeMap<PathBuf, EntryState>;

/// Erfasst den Workspace ohne Build-Ausgabe und Dienstverzeichnisse.
///
/// # Description
/// Folgt keinem Symlink. Ausgenommen sind nur das oberste
/// [`BUILD_OUTPUT_DIR`] und [`VerifyConfig::service_dirs`], und auch die nur
/// als echte Verzeichnisse: ein Symlink oder eine Datei an ihrer Stelle wird
/// verglichen.
///
/// # Errors
/// Jeder I/O-Fehler und jede überschrittene Grenze; nichts wird still
/// übersprungen, sonst gälte ein ungeprüfter Eintrag als unverändert.
fn capture_workspace(config: &VerifyConfig) -> Result<WorkspaceState, String> {
    let root = config
        .workspace_root
        .canonicalize()
        .map_err(|error| capture_error(Path::new(""), &error))?;
    let metadata =
        fs::symlink_metadata(&root).map_err(|error| capture_error(Path::new(""), &error))?;
    let mut state = WorkspaceState::new();
    let mut bytes_read = 0_u64;
    record_entry(
        &mut state,
        config,
        PathBuf::new(),
        EntryState {
            mode: entry_mode(&metadata),
            content: EntryContent::Directory,
        },
    )?;
    let mut pending = vec![PathBuf::new()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(root.join(&directory))
            .map_err(|error| capture_error(&directory, &error))?;
        for entry in entries {
            let entry = entry.map_err(|error| capture_error(&directory, &error))?;
            let relative = directory.join(entry.file_name());
            let absolute = root.join(&relative);
            let metadata = fs::symlink_metadata(&absolute)
                .map_err(|error| capture_error(&relative, &error))?;
            let file_type = metadata.file_type();
            let content = if file_type.is_dir() {
                if is_uncompared_dir(config, &relative) {
                    continue;
                }
                pending.push(relative.clone());
                EntryContent::Directory
            } else if file_type.is_symlink() {
                EntryContent::Symlink {
                    target: fs::read_link(&absolute)
                        .map_err(|error| capture_error(&relative, &error))?,
                }
            } else if file_type.is_file() {
                EntryContent::File {
                    digest: hash_file(config, &absolute, &relative, &mut bytes_read)?,
                }
            } else {
                EntryContent::Special
            };
            let entry_state = EntryState {
                mode: entry_mode(&metadata),
                content,
            };
            record_entry(&mut state, config, relative, entry_state)?;
        }
    }
    Ok(state)
}

/// Trägt einen Eintrag ein, solange [`VerifyConfig::max_snapshot_entries`]
/// nicht erreicht ist.
fn record_entry(
    state: &mut WorkspaceState,
    config: &VerifyConfig,
    relative: PathBuf,
    entry: EntryState,
) -> Result<(), String> {
    if state.len() >= config.max_snapshot_entries {
        return Err(format!(
            "more than {} entries (snapshot entry limit)",
            config.max_snapshot_entries
        ));
    }
    state.insert(relative, entry);
    Ok(())
}

/// Ob das echte Verzeichnis `relative` vom Vergleich ausgenommen ist. Die
/// Wurzel (leerer Pfad) ist es nie.
fn is_uncompared_dir(config: &VerifyConfig, relative: &Path) -> bool {
    !relative.as_os_str().is_empty()
        && (relative == Path::new(BUILD_OUTPUT_DIR)
            || config.service_dirs.iter().any(|dir| dir == relative))
}

/// Dateityp und Rechte eines Eintrags.
#[cfg(unix)]
fn entry_mode(metadata: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(metadata)
}

/// Rechte eines Eintrags, soweit die Plattform sie portabel zeigt.
#[cfg(not(unix))]
fn entry_mode(metadata: &fs::Metadata) -> u32 {
    u32::from(metadata.permissions().readonly())
}

/// Digest einer Datei in Stücken von [`HASH_CHUNK_BYTES`]: der Digest über
/// die aneinandergereihten Stück-Digests, damit der Speicher begrenzt bleibt.
/// `bytes_read` zählt über alle Dateien einer Erfassung.
fn hash_file(
    config: &VerifyConfig,
    absolute: &Path,
    relative: &Path,
    bytes_read: &mut u64,
) -> Result<ContentDigest, String> {
    let mut file = File::open(absolute).map_err(|error| capture_error(relative, &error))?;
    let mut chunk = Vec::new();
    let mut digests = Vec::new();
    loop {
        chunk.clear();
        let read = Read::by_ref(&mut file)
            .take(HASH_CHUNK_BYTES as u64)
            .read_to_end(&mut chunk)
            .map_err(|error| capture_error(relative, &error))?;
        if read == 0 {
            return Ok(ContentDigest::of(&digests));
        }
        *bytes_read = bytes_read.saturating_add(read as u64);
        if *bytes_read > config.max_snapshot_bytes {
            return Err(format!(
                "more than {} bytes (snapshot byte limit)",
                config.max_snapshot_bytes
            ));
        }
        digests.extend_from_slice(ContentDigest::of(&chunk).as_bytes());
    }
}

/// Hinzugekommene, entfernte und veränderte Einträge, nach Pfad sortiert.
fn changed_paths(before: &WorkspaceState, after: &WorkspaceState) -> Vec<PathBuf> {
    let paths: BTreeSet<&PathBuf> = before.keys().chain(after.keys()).collect();
    paths
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

/// Ein Pfad für einen Grund: gekürzt und maskiert, denn den Namen wählt der
/// ausgeführte Befehl, und der Grund erreicht Menschen und dauerhaften Zustand.
fn reported_path(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return ".".to_owned();
    }
    let short: String = path
        .to_string_lossy()
        .chars()
        .take(MAX_REPORTED_PATH_CHARS)
        .collect();
    short.escape_debug().to_string()
}

/// Fehlertext der Erfassung mit relativem Pfad.
fn capture_error(relative: &Path, error: &io::Error) -> String {
    format!("'{}': {error}", reported_path(relative))
}

/// Verwirft jedes Ergebnis eines Laufs mit `reason`; Spuren und Zählung
/// bleiben.
///
/// # Description
/// Auch [`VerifyOutcome::Failed`] wird Unverifiable: ein Fehlschlag löste
/// sonst eine weitere Runde aus, deren Verifikation die veränderte Datei als
/// Ausgangszustand nähme und bestehen könnte. Der frühere Grund steht hinten,
/// weil Aufrufer Gründe am Ende kürzen.
fn discard_outcomes(mut run: VerifyRun, reason: &str) -> VerifyRun {
    for report in &mut run.steps {
        if let Some(trace) = &mut report.trace {
            trace.terminal = None;
        }
        let earlier = match &report.outcome {
            VerifyOutcome::Passed { .. } => None,
            VerifyOutcome::Failed { failure, .. } => Some(failure.to_string()),
            VerifyOutcome::Unverifiable { reason } => Some(reason.clone()),
        };
        report.outcome = VerifyOutcome::unverifiable(match earlier {
            Some(earlier) => format!("{reason}; before: {earlier}"),
            None => reason.to_owned(),
        });
    }
    run
}

/// Ein Lauf, in dem kein Schritt startete: jeder ist Unverifiable mit `reason`.
fn unstarted_run(steps: &[VerificationStep], reason: &str) -> VerifyRun {
    VerifyRun {
        steps: steps
            .iter()
            .enumerate()
            .map(|(index, step)| StepReport {
                index,
                step: step.clone(),
                outcome: VerifyOutcome::unverifiable(reason),
                trace: None,
            })
            .collect(),
        skipped: 0,
    }
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

/// Führt Verifikationsschritte aus und macht aus ihnen Evidenz.
///
/// # Description
/// Siehe Moduldoku. `R` ist der [`VerifyRunner`]; in Produktion
/// [`CoordinatorVerifyRunner`], ohne Backend [`NoSandboxRunner`].
///
/// # Examples
/// ```rust,no_run
/// use harw_plan::VerificationStep;
/// use harw_plan_bridge::verify_exec::{
///     NoSandboxRunner, RunVerdict, VerificationExecutor, VerifyConfig, VerifyRunOutcome,
/// };
///
/// # async fn demo() {
/// let executor = VerificationExecutor::new(
///     NoSandboxRunner::default(),
///     VerifyConfig::new("/srv/workspace", "verifier"),
/// );
/// let steps = [VerificationStep::Command {
///     cmd: "cargo test -p app".to_owned(),
///     expect_exit: 0,
/// }];
/// let outcome = executor.run(&steps, time::OffsetDateTime::now_utc()).await;
/// let VerifyRunOutcome::Completed(run) = outcome else {
///     panic!("workspace lock was contended");
/// };
/// // Ohne Sandbox wird nichts ausgeführt und nichts „bestanden".
/// assert_eq!(run.verdict(), RunVerdict::Unverifiable);
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct VerificationExecutor<R> {
    runner: R,
    config: VerifyConfig,
}

/// Receives one historical normal exit under the workspace lock before
/// the next step. False stops verification. Never sufficient for acceptance.
pub type CommandObserver = dyn Fn(StepReport) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>>
    + Send + Sync;

impl<R: VerifyRunner> VerificationExecutor<R> {
    /// Executor über `runner` mit `config`.
    #[must_use]
    pub fn new(runner: R, config: VerifyConfig) -> Self {
        Self { runner, config }
    }

    /// Die Konfiguration.
    #[must_use]
    pub fn config(&self) -> &VerifyConfig {
        &self.config
    }

    /// Der Runner.
    #[must_use]
    pub fn runner(&self) -> &R {
        &self.runner
    }

    /// Ein Verifikationslauf über `steps`, sequentiell; `now` wird als
    /// `attached_at` jeder Evidenz eingetragen (injiziert, keine
    /// Systemzeit hier).
    ///
    /// # Description
    /// Nimmt zuerst die exklusive Workspace-Sperre (siehe Moduldoku,
    /// „Concurrency"); erst danach läuft der erste Schritt. Wartet die
    /// Sperre länger als [`VerifyConfig::lock_timeout`], liefert dieser
    /// Aufruf [`VerifyRunOutcome::Busy`] — kein Schritt lief, keine Evidenz
    /// entstand. Die Sperre wird über die gesamte Befehlsliste gehalten und
    /// vor der Rückgabe wieder freigegeben.
    ///
    /// Enthält `steps` einen Befehl, wird der Workspace unter der Sperre davor
    /// und danach verglichen (siehe Moduldoku, „Fail closed"). Ist er vorher
    /// nicht erfassbar, läuft kein Befehl; hat er sich außerhalb von `target/`
    /// und [`VerifyConfig::service_dirs`] geändert, ist jeder Schritt
    /// Unverifiable.
    pub async fn run(&self, steps: &[VerificationStep], now: OffsetDateTime) -> VerifyRunOutcome {
        self.run_observed(steps, now, None).await
    }

    /// Like run, with a durable prefix checkpoint for the WorkDriver.
    /// A later workspace change still invalidates the aggregate. It cannot
    /// turn an earlier observed exit into evidence about the new workspace.
    pub async fn run_observed(&self, steps: &[VerificationStep], now: OffsetDateTime,
        observer: Option<&CommandObserver>) -> VerifyRunOutcome
    {
        let lock_path = self
            .config
            .workspace_root
            .join(LOCK_DIR_NAME)
            .join(LOCK_FILE_NAME);
        let guard = match acquire_workspace_lock(
            &self.config.workspace_root,
            self.config.lock_timeout,
            DEFAULT_LOCK_POLL_INTERVAL,
        )
        .await
        {
            Ok(Ok(guard)) => guard,
            Ok(Err(waited)) => return VerifyRunOutcome::Busy { lock_path, waited },
            Err(error) => {
                // Sperre nicht einmal versuchbar (z. B. keine Schreibrechte
                // unter der Workspace-Wurzel): fail closed wie jeder andere
                // Runner-Fehler, nie stillschweigend unsandboxed weiterlaufen.
                return VerifyRunOutcome::Completed(unstarted_run(
                    steps,
                    &format!("workspace lock '{}' unusable: {error}", lock_path.display()),
                ));
            }
        };
        let run = self.run_compared(steps, now, observer).await;
        drop(guard);
        VerifyRunOutcome::Completed(run)
    }

    /// [`Self::run_locked`] zwischen zwei Erfassungen des Workspace.
    ///
    /// # Description
    /// Ein Vergleich deckt die ganze Liste ab: ein späterer Befehl kann einen
    /// früheren Nachweis entwerten oder das Artefakt erst anlegen, das ein
    /// `Artifact`-Schritt dann findet. Nachher wird immer erfasst, auch nach
    /// einem Runner-Fehler, denn der Prozess kann trotzdem gelaufen sein.
    async fn run_compared(&self, steps: &[VerificationStep], now: OffsetDateTime,
        observer: Option<&CommandObserver>) -> VerifyRun {
        if !steps
            .iter()
            .any(|step| matches!(step, VerificationStep::Command { .. }))
        {
            return self.run_locked(steps, now, None).await;
        }
        let before = match self.capture().await {
            Ok(before) => before,
            Err(error) => {
                return unstarted_run(
                    steps,
                    &format!("workspace state before verification not comparable: {error}"),
                );
            }
        };
        let run = self.run_locked(steps, now, observer.map(|o| (&before, o))).await;
        let after = match self.capture().await {
            Ok(after) => after,
            Err(error) => {
                return discard_outcomes(
                    run,
                    &format!(
                        "workspace state after verification not comparable: {error}; \
                         result discarded"
                    ),
                );
            }
        };
        let changed = changed_paths(&before, &after);
        if changed.is_empty() {
            return run;
        }
        let paths = changed
            .iter()
            .take(MAX_REPORTED_CHANGES)
            .map(|path| reported_path(path))
            .collect::<Vec<_>>()
            .join(", ");
        discard_outcomes(
            run,
            &format!(
                "verification changed the workspace outside the build output \
                 ({} entries: {paths}); result discarded",
                changed.len()
            ),
        )
    }

    /// Erfasst den Workspace, unter Tokio im Blocking-Pool, sonst direkt
    /// (dieses Modul verspricht keine bestimmte Async-Laufzeit).
    async fn capture(&self) -> Result<WorkspaceState, String> {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let config = self.config.clone();
                handle
                    .spawn_blocking(move || capture_workspace(&config))
                    .await
                    .unwrap_or_else(|_| Err("snapshot task did not finish".to_owned()))
            }
            Err(_) => capture_workspace(&self.config),
        }
    }

    /// Der eigentliche sequentielle Lauf über `steps`, unter der bereits
    /// genommenen Workspace-Sperre.
    async fn run_locked(&self, steps: &[VerificationStep], now: OffsetDateTime,
        checkpoint: Option<(&WorkspaceState, &CommandObserver)>) -> VerifyRun {
        let mut reports = Vec::with_capacity(steps.len());
        let mut skipped = 0;
        for (index, step) in steps.iter().enumerate() {
            let (outcome, mut trace) = self.run_step(step, now).await;
            if let VerificationStep::Command { expect_exit, .. } = step
                && let Some(terminal) = trace.as_mut().and_then(|t| t.terminal.as_mut())
            {
                terminal.step = Some((index, *expect_exit));
            }
            let stop = match self.config.stop {
                StopPolicy::RunAll => false,
                StopPolicy::OnFailure => matches!(outcome, VerifyOutcome::Failed { .. }),
                StopPolicy::OnFirstNonPass => !outcome.is_passed(),
            };
            let report = StepReport { index, step: step.clone(), outcome, trace };
            if let Some((before, observe)) = checkpoint
                && report.verified_command_terminal().is_some()
                && (!self.capture().await.is_ok_and(|after| changed_paths(before, &after).is_empty())
                    || !observe(report.clone()).await)
            {
                reports.push(report);
                return discard_outcomes(
                    VerifyRun { steps: reports, skipped: steps.len() - index - 1 },
                    "unconfirmed verifier workspace or command checkpoint",
                );
            }
            reports.push(report);
            if stop {
                skipped = steps.len() - index - 1;
                break;
            }
        }
        VerifyRun {
            steps: reports,
            skipped,
        }
    }

    async fn run_step(
        &self,
        step: &VerificationStep,
        now: OffsetDateTime,
    ) -> (VerifyOutcome, Option<CommandTrace>) {
        match step {
            VerificationStep::CollectSources { .. } => (
                VerifyOutcome::unverifiable(
                    "source collection requires a trusted parent progress receipt",
                ),
                None,
            ),
            VerificationStep::Command { cmd, expect_exit } => {
                self.run_command(cmd, *expect_exit, now).await
            }
            VerificationStep::Artifact { path } => (self.check_artifact(path, now), None),
            VerificationStep::TraceEvent { name } => (
                VerifyOutcome::unverifiable(format!(
                    "trace event '{name}' needs a trace source; not verifiable by execution"
                )),
                None,
            ),
            VerificationStep::Manual { note } => (
                VerifyOutcome::unverifiable(format!("manual check needs a human: {note}")),
                None,
            ),
        }
    }

    async fn run_command(
        &self,
        cmd: &str,
        expect_exit: i32,
        now: OffsetDateTime,
    ) -> (VerifyOutcome, Option<CommandTrace>) {
        let words = match split_command(cmd) {
            Ok(words) => words,
            Err(reason) => {
                return (
                    VerifyOutcome::unverifiable(format!("command '{cmd}' not runnable: {reason}")),
                    None,
                );
            }
        };
        let kind = infer_from_words(&words);
        let mut words = words.into_iter();
        let Some(program) = words.next() else {
            return (VerifyOutcome::unverifiable("empty command"), None);
        };
        let request = CommandRequest {
            program,
            args: words.collect(),
            raw: cmd.to_owned(),
            timeout: self.config.command_timeout,
            output_tail_bytes: self.config.output_tail_bytes,
        };
        let run = match self.runner.run(&request).await {
            Ok(run) => run,
            Err(error) => return (VerifyOutcome::unverifiable(error.to_string()), None),
        };

        let cap = self.config.output_tail_bytes;
        let (stdout_tail, stdout_cut) = keep_tail(&run.stdout, cap);
        let (stderr_tail, stderr_cut) = keep_tail(&run.stderr, cap);
        let material = command_material(cmd, run.exit, stdout_tail, stderr_tail);
        let trace = CommandTrace {
            terminal: run.terminal,
            exit: run.exit,
            stdout_tail: stdout_tail.to_vec(),
            stderr_tail: stderr_tail.to_vec(),
            truncated: run.upstream_truncated || stdout_cut || stderr_cut,
            sandbox: run.sandbox,
            material,
        };

        // Zweite Verteidigungslinie: ein Ergebnis aus einer nicht voll
        // durchgesetzten Sandbox wird nicht geglaubt.
        if !run.sandbox.satisfies(SandboxRequirement::Required) {
            let reason = format!(
                "sandbox not fully enforced (shortfalls: {}); result discarded",
                run.sandbox.shortfalls().join(", ")
            );
            return (VerifyOutcome::unverifiable(reason), Some(trace));
        }

        let evidence = EvidenceRef {
            kind,
            locator: run
                .locator
                .clone()
                .unwrap_or_else(|| format!("verify-command:{cmd}")),
            attached_at: now,
            actor: self.config.actor.clone(),
            digest: Some(ContentDigest::of(&trace.material)),
        };
        if trace.terminal.as_ref().is_some_and(|t| {
            t.step.is_some() || t.workspace != self.config.workspace_root || !t.matches(&trace, &evidence)
        }) {
            return (VerifyOutcome::unverifiable(inconsistent_result().to_string()), None);
        }
        let outcome = match run.exit {
            CommandExit::Exited(code) if code == expect_exit => VerifyOutcome::Passed { evidence },
            CommandExit::Exited(code) => VerifyOutcome::Failed {
                failure: StepFailure::ExitMismatch {
                    expected: expect_exit,
                    actual: code,
                },
                evidence: Some(evidence),
            },
            CommandExit::Signaled { signal } => VerifyOutcome::Failed {
                failure: StepFailure::Signaled { signal },
                evidence: Some(evidence),
            },
            CommandExit::TimedOut => VerifyOutcome::Failed {
                failure: StepFailure::TimedOut {
                    after: self.config.command_timeout,
                },
                evidence: Some(evidence),
            },
            CommandExit::Unknown => {
                VerifyOutcome::unverifiable(format!("exit status of '{cmd}' was not observable"))
            }
        };
        (outcome, Some(trace))
    }

    fn check_artifact(&self, raw: &str, now: OffsetDateTime) -> VerifyOutcome {
        let relative = match workspace_relative(raw) {
            Some(relative) => relative,
            None => {
                return VerifyOutcome::Failed {
                    failure: StepFailure::PathEscape {
                        path: raw.to_owned(),
                    },
                    evidence: None,
                };
            }
        };
        let root = match self.config.workspace_root.canonicalize() {
            Ok(root) => root,
            Err(error) => {
                return VerifyOutcome::unverifiable(format!(
                    "workspace root '{}' unusable: {error}",
                    self.config.workspace_root.display()
                ));
            }
        };
        let resolved = match root.join(&relative).canonicalize() {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return VerifyOutcome::Failed {
                    failure: StepFailure::ArtifactMissing {
                        path: raw.to_owned(),
                    },
                    evidence: None,
                };
            }
            Err(error) => {
                return VerifyOutcome::unverifiable(format!(
                    "artifact '{raw}' not inspectable: {error}"
                ));
            }
        };
        // Symlinks werden aufgelöst; das Ziel muss unter der Wurzel liegen.
        if !resolved.starts_with(&root) {
            return VerifyOutcome::Failed {
                failure: StepFailure::PathEscape {
                    path: raw.to_owned(),
                },
                evidence: None,
            };
        }
        if !resolved.is_file() {
            return VerifyOutcome::Failed {
                failure: StepFailure::ArtifactNotAFile {
                    path: raw.to_owned(),
                },
                evidence: None,
            };
        }
        let bytes = match read_capped(&resolved, self.config.max_artifact_bytes) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return VerifyOutcome::unverifiable(format!(
                    "artifact '{raw}' exceeds {} bytes; not hashed",
                    self.config.max_artifact_bytes
                ));
            }
            Err(error) => {
                return VerifyOutcome::unverifiable(format!(
                    "artifact '{raw}' not readable: {error}"
                ));
            }
        };
        VerifyOutcome::Passed {
            evidence: EvidenceRef {
                kind: EvidenceKind::Other,
                locator: format!("workspace:{}", relative.display()),
                attached_at: now,
                actor: self.config.actor.clone(),
                digest: Some(ContentDigest::of(&bytes)),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Hilfsfunktionen
// ---------------------------------------------------------------------------

/// Übersetzt `[verification].commands` der Agent-IR in Schritte (jeweils
/// Exit-Code `0` erwartet), in Deklarationsreihenfolge.
#[must_use]
pub fn steps_from_ir(verification: &Verification) -> Vec<VerificationStep> {
    steps_from_commands(&verification.commands)
}

/// Übersetzt eine Befehlsliste (z. B. `[work_driver].verify`) in Schritte
/// mit erwartetem Exit-Code `0`, in Reihenfolge.
#[must_use]
pub fn steps_from_commands(commands: &[String]) -> Vec<VerificationStep> {
    commands
        .iter()
        .map(|cmd| VerificationStep::Command {
            cmd: cmd.clone(),
            expect_exit: 0,
        })
        .collect()
}

/// Leitet die Evidenzart aus einem Befehlstext ab: `cargo test`,
/// `cargo nextest …`, `cargo-nextest` → [`EvidenceKind::CargoTest`];
/// `cargo clippy`, `cargo-clippy` → [`EvidenceKind::Clippy`]; alles
/// andere (auch nicht zerlegbare Befehle) → [`EvidenceKind::Other`].
#[must_use]
pub fn infer_evidence_kind(cmd: &str) -> EvidenceKind {
    match split_command(cmd) {
        Ok(words) => infer_from_words(&words),
        Err(_) => EvidenceKind::Other,
    }
}

/// Globale Cargo-Optionen, die ein Wert-Argument verbrauchen.
const CARGO_VALUE_FLAGS: &[&str] = &["--manifest-path", "--config", "--color", "-Z", "-C"];

fn infer_from_words(words: &[String]) -> EvidenceKind {
    let Some((program, rest)) = words.split_first() else {
        return EvidenceKind::Other;
    };
    let name = program.rsplit('/').next().unwrap_or(program.as_str());
    match name {
        "cargo-clippy" | "clippy-driver" => return EvidenceKind::Clippy,
        "cargo-nextest" => return EvidenceKind::CargoTest,
        "cargo" => {}
        _ => return EvidenceKind::Other,
    }
    let mut skip_value = false;
    let mut subcommand = None;
    for word in rest {
        if skip_value {
            skip_value = false;
            continue;
        }
        if CARGO_VALUE_FLAGS.contains(&word.as_str()) {
            skip_value = true;
            continue;
        }
        if word.starts_with('-') || word.starts_with('+') {
            continue;
        }
        subcommand = Some(word.as_str());
        break;
    }
    match subcommand {
        Some("test" | "t" | "nextest") => EvidenceKind::CargoTest,
        Some("clippy") => EvidenceKind::Clippy,
        _ => EvidenceKind::Other,
    }
}

/// Zeichen, die außerhalb von Anführungszeichen Shell-Semantik hätten.
fn is_shell_meta(c: char) -> bool {
    matches!(
        c,
        '|' | '&' | ';' | '<' | '>' | '(' | ')' | '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}'
    )
}

/// Zerlegt `cmd` shell-frei in Wörter.
///
/// Unterstützt Leerraum-Trennung, `'…'` (wörtlich), `"…"` (mit `\"`, `\\`,
/// `\$`, `` \` ``) und `\x` außerhalb von Anführungszeichen. Alles, was
/// eine Shell anders deuten würde, ist ein Fehler.
fn split_command(cmd: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\n' | '\r' => return Err("multi-line commands are not supported".to_owned()),
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => current.push(inner),
                        None => return Err("unterminated single quote".to_owned()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => current.push(escaped),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => return Err("unterminated double quote".to_owned()),
                        },
                        Some(inner @ ('$' | '`')) => {
                            return Err(format!(
                                "shell expansion '{inner}' inside double quotes is not supported"
                            ));
                        }
                        Some(inner) => current.push(inner),
                        None => return Err("unterminated double quote".to_owned()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(escaped) => {
                    in_word = true;
                    current.push(escaped);
                }
                None => return Err("trailing backslash".to_owned()),
            },
            '#' | '~' if !in_word => {
                return Err(format!("shell syntax '{c}' is not supported"));
            }
            c if is_shell_meta(c) => {
                return Err(format!("shell syntax '{c}' is not supported"));
            }
            c => {
                in_word = true;
                current.push(c);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    match words.first() {
        None => Err("empty command".to_owned()),
        Some(program) if program.contains('=') => {
            Err("environment assignments are not supported".to_owned())
        }
        Some(_) => Ok(words),
    }
}

/// Die letzten `cap` Bytes von `bytes` und ob abgeschnitten wurde.
fn keep_tail(bytes: &[u8], cap: usize) -> (&[u8], bool) {
    if bytes.len() <= cap {
        (bytes, false)
    } else {
        let (_, tail) = bytes.split_at(bytes.len() - cap);
        (tail, true)
    }
}

/// Eindeutig gerahmtes Digest-Material eines Befehls.
fn command_material(cmd: &str, exit: CommandExit, stdout: &[u8], stderr: &[u8]) -> Vec<u8> {
    let mut material = Vec::with_capacity(cmd.len() + stdout.len() + stderr.len() + 96);
    material.extend_from_slice(COMMAND_MATERIAL_TAG.as_bytes());
    material.extend_from_slice(format!("\ncmd {}\n", cmd.len()).as_bytes());
    material.extend_from_slice(cmd.as_bytes());
    material.extend_from_slice(format!("\nexit {exit}\nstdout {}\n", stdout.len()).as_bytes());
    material.extend_from_slice(stdout);
    material.extend_from_slice(format!("\nstderr {}\n", stderr.len()).as_bytes());
    material.extend_from_slice(stderr);
    material
}

/// Normalisiert `raw` zu einem Pfad unter der Wurzel; `None` für leere,
/// absolute oder `..`-haltige Pfade.
fn workspace_relative(raw: &str) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if relative.as_os_str().is_empty() {
        None
    } else {
        Some(relative)
    }
}

/// Liest höchstens `max` Bytes; `Ok(None)`, wenn die Datei größer ist.
fn read_capped(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    match u64::try_from(bytes.len()) {
        Ok(len) if len <= max => Ok(Some(bytes)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_job_runtime::EnforcementState;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    /// Treibt ein Future ohne Async-Laufzeit; der Fake-Runner wartet nie.
    fn block_on<F: Future>(future: F) -> TestResult<F::Output> {
        use std::task::{Context, Poll, Waker};

        let mut future = std::pin::pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..1_000 {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return Ok(value);
            }
        }
        Err(TestError::Unexpected(
            "Future wurde nach 1000 Durchläufen nicht fertig".to_owned(),
        ))
    }

    /// Skriptbarer Runner: liefert vorab hinterlegte Antworten und merkt
    /// sich jede Anfrage. Ohne Antwort meldet er `NoSandbox`.
    #[derive(Default)]
    struct FakeRunner {
        responses: Mutex<VecDeque<Result<CommandRun, RunnerError>>>,
        seen: Mutex<Vec<CommandRequest>>,
    }

    impl FakeRunner {
        fn with(responses: Vec<Result<CommandRun, RunnerError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn seen(&self) -> TestResult<Vec<CommandRequest>> {
            self.seen
                .lock()
                .map(|seen| seen.clone())
                .map_err(ctx("Anfragen lesen"))
        }
    }

    impl VerifyRunner for FakeRunner {
        async fn run(&self, request: &CommandRequest) -> Result<CommandRun, RunnerError> {
            fn poisoned<T>(_: T) -> RunnerError {
                RunnerError::Backend {
                    reason: "fake runner lock poisoned".to_owned(),
                }
            }
            self.seen.lock().map_err(poisoned)?.push(request.clone());
            self.responses
                .lock()
                .map_err(poisoned)?
                .pop_front()
                .unwrap_or_else(|| {
                    Err(RunnerError::NoSandbox {
                        reason: "fake: no backend".to_owned(),
                    })
                })
        }
    }

    /// Ein voll sandboxed Lauf mit Exit `code`.
    fn ran(code: i32, stdout: &[u8]) -> CommandRun {
        CommandRun {
            terminal: None,
            exit: CommandExit::Exited(code),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
            upstream_truncated: false,
            sandbox: SandboxReport::uniform(EnforcementState::Enforced),
            locator: None,
        }
    }

    fn exited(code: i32, stdout: &[u8]) -> Result<CommandRun, RunnerError> {
        Ok(ran(code, stdout))
    }

    fn command(cmd: &str, expect_exit: i32) -> VerificationStep {
        VerificationStep::Command {
            cmd: cmd.to_owned(),
            expect_exit,
        }
    }

    fn executor<R: VerifyRunner>(runner: R, root: &Path) -> VerificationExecutor<R> {
        VerificationExecutor::new(runner, VerifyConfig::new(root, "verifier"))
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }

    /// Führt `exec.run(steps, now())` aus und entpackt `Completed`; in
    /// diesen Tests ist die Sperre frei, ein `Busy` wäre ein Testfehler.
    fn run_completed<R: VerifyRunner>(
        exec: &VerificationExecutor<R>,
        steps: &[VerificationStep],
    ) -> TestResult<VerifyRun> {
        match block_on(exec.run(steps, now()))? {
            VerifyRunOutcome::Completed(run) => Ok(run),
            VerifyRunOutcome::Busy { waited, lock_path } => Err(TestError::Unexpected(format!(
                "workspace lock '{}' unexpectedly busy after {waited:?}",
                lock_path.display()
            ))),
        }
    }

    fn only_outcome(run: &VerifyRun) -> TestResult<&VerifyOutcome> {
        match run.steps.as_slice() {
            [report] => Ok(&report.outcome),
            other => Err(TestError::Unexpected(format!(
                "genau ein Schritt erwartet, {} erhalten",
                other.len()
            ))),
        }
    }

    #[test]
    fn exit_match_passes_with_cargo_test_evidence() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let runner = FakeRunner::with(vec![exited(0, b"test result: ok")]);
        let exec = executor(runner, dir.path());
        let run = run_completed(&exec, &[command("cargo test -p app", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Passed);
        let VerifyOutcome::Passed { evidence } = only_outcome(&run)? else {
            return Err(TestError::Unexpected(format!("{run:?}")));
        };
        assert_eq!(evidence.kind, EvidenceKind::CargoTest);
        assert_eq!(evidence.actor, "verifier");
        assert_eq!(evidence.locator, "verify-command:cargo test -p app");
        let trace = run.steps[0]
            .trace
            .as_ref()
            .ok_or(TestError::Missing("trace"))?;
        assert_eq!(evidence.digest, Some(ContentDigest::of(&trace.material)));
        assert_eq!(run.passing_evidence().len(), 1);

        let seen = exec.runner().seen()?;
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].program, "cargo");
        assert_eq!(seen[0].args, vec!["test", "-p", "app"]);
        assert_eq!(seen[0].timeout, DEFAULT_COMMAND_TIMEOUT);
        Ok(())
    }

    #[test]
    fn exit_mismatch_fails_and_nonzero_expectation_passes() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let runner = FakeRunner::with(vec![exited(1, b"FAILED"), exited(3, b"")]);
        let exec = executor(runner, dir.path());
        let steps = [
            command("cargo clippy -- -D warnings", 0),
            command("tool --check", 3),
        ];
        let run = run_completed(&exec, &steps)?;
        assert_eq!(run.verdict(), RunVerdict::Failed);
        match &run.steps[0].outcome {
            VerifyOutcome::Failed {
                failure:
                    StepFailure::ExitMismatch {
                        expected: 0,
                        actual: 1,
                    },
                evidence: Some(evidence),
            } => assert_eq!(evidence.kind, EvidenceKind::Clippy),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        assert!(run.steps[1].outcome.is_passed());
        // Nur der bestandene Schritt liefert Erfüllungsnachweise.
        assert_eq!(run.passing_evidence().len(), 1);
        Ok(())
    }

    #[test]
    fn timeout_fails_closed() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let runner = FakeRunner::with(vec![Ok(CommandRun {
            exit: CommandExit::TimedOut,
            ..ran(0, b"")
        })]);
        let config =
            VerifyConfig::new(dir.path(), "verifier").with_command_timeout(Duration::from_secs(5));
        let exec = VerificationExecutor::new(runner, config);
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Failed);
        assert!(matches!(
            only_outcome(&run)?,
            VerifyOutcome::Failed {
                failure: StepFailure::TimedOut { after },
                ..
            } if *after == Duration::from_secs(5)
        ));
        assert_eq!(exec.runner().seen()?[0].timeout, Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn native_command_observation_requires_consistent_execution_and_digest() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("dir"))?;
        let runner = FakeRunner::with(vec![Ok(ran(0, b"verified")), Ok(ran(2, b"failed"))]);
        let exec = executor(runner, dir.path());
        let good = run_completed(&exec, &[command("cargo test", 0)])?;
        let failed = run_completed(&exec, &[command("cargo test", 0)])?;
        let g = good.steps[0]
            .native_command_observation()
            .ok_or(TestError::Missing("good evidence"))?;
        let f = failed.steps[0]
            .native_command_observation()
            .ok_or(TestError::Missing("failed evidence"))?;
        assert_eq!(g.expectation, NativeExpectation::Met);
        assert_eq!(f.expectation, NativeExpectation::Violated);
        assert_eq!((f.expected_exit, f.actual_exit), (0, 2));
        assert_ne!(g.evidence, f.evidence);
        assert_eq!(g.step, f.step);
        assert_eq!(
            Some(g.step),
            native_command_step_digest(&command("cargo test", 0))
        );
        assert_ne!(
            Some(g.step),
            native_command_step_digest(&command("cargo test", 2))
        );
        assert_eq!(
            g.evidence,
            ContentDigest::of(
                &good.steps[0]
                    .trace
                    .as_ref()
                    .ok_or(TestError::Missing("trace"))?
                    .material
            )
        );
        let mut corrupt = good.steps[0].clone();
        corrupt.step = command("cargo test", 2);
        assert!(corrupt.native_command_observation().is_none());
        let mut corrupt = good.steps[0].clone();
        corrupt.trace.as_mut().ok_or(TestError::Missing("trace"))?
            .sandbox.filesystem = EnforcementState::NotEnforced;
        assert!(corrupt.native_command_observation().is_none());
        let mut corrupt = good.steps[0].clone();
        corrupt
            .trace
            .as_mut()
            .ok_or(TestError::Missing("trace"))?
            .material
            .push(0);
        assert!(corrupt.native_command_observation().is_none());
        let mut corrupt = good.steps[0].clone();
        corrupt
            .trace
            .as_mut()
            .ok_or(TestError::Missing("trace"))?
            .stdout_tail
            .push(0);
        assert!(corrupt.native_command_observation().is_none());
        let mut corrupt = failed.steps[0].clone();
        corrupt.outcome = VerifyOutcome::Unverifiable {
            reason: "fixture".into(),
        };
        assert!(corrupt.native_command_observation().is_none());
        let mut corrupt = failed.steps[0].clone();
        corrupt
            .trace
            .as_mut()
            .ok_or(TestError::Missing("trace"))?
            .exit = CommandExit::TimedOut;
        assert!(corrupt.native_command_observation().is_none());
        let mut corrupt = failed.steps[0].clone();
        corrupt.step = command("cargo test", 2);
        assert!(corrupt.native_command_observation().is_none());
        let debug = format!("{g:?} {f:?}");
        assert!(!debug.contains("verified") && !debug.contains("cargo test"));
        Ok(())
    }

    #[test]
    fn output_cap_keeps_only_the_tail() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let runner = FakeRunner::with(vec![Ok(CommandRun {
            stderr: b"0123456789".to_vec(),
            ..ran(0, b"head-part-TAIL")
        })]);
        let config = VerifyConfig::new(dir.path(), "verifier").with_output_tail_bytes(4);
        let exec = VerificationExecutor::new(runner, config);
        let run = run_completed(&exec, &[command("make check", 0)])?;
        let trace = run.steps[0]
            .trace
            .as_ref()
            .ok_or(TestError::Missing("trace"))?;
        assert_eq!(trace.stdout_tail, b"TAIL");
        assert_eq!(trace.stderr_tail, b"6789");
        assert!(trace.truncated);
        assert_eq!(
            trace.material,
            command_material("make check", CommandExit::Exited(0), b"TAIL", b"6789")
        );
        let VerifyOutcome::Passed { evidence } = only_outcome(&run)? else {
            return Err(TestError::Unexpected(format!("{run:?}")));
        };
        assert_eq!(evidence.kind, EvidenceKind::Other);
        assert_eq!(evidence.digest, Some(ContentDigest::of(&trace.material)));
        Ok(())
    }

    #[test]
    fn no_sandbox_is_unverifiable() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        // Fake ohne hinterlegte Antwort meldet NoSandbox.
        let exec = executor(FakeRunner::default(), dir.path());
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Unverifiable);
        assert!(matches!(
            only_outcome(&run)?,
            VerifyOutcome::Unverifiable { reason } if reason.contains("no sandbox")
        ));
        assert!(run.passing_evidence().is_empty());

        let exec = executor(NoSandboxRunner::default(), dir.path());
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Unverifiable);
        Ok(())
    }

    #[test]
    fn weak_sandbox_report_discards_a_matching_exit() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let mut report = SandboxReport::uniform(EnforcementState::Enforced);
        report.filesystem = EnforcementState::NotEnforced;
        let runner = FakeRunner::with(vec![Ok(CommandRun {
            sandbox: report,
            ..ran(0, b"ok")
        })]);
        let exec = executor(runner, dir.path());
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert!(matches!(
            only_outcome(&run)?,
            VerifyOutcome::Unverifiable { reason } if reason.contains("filesystem")
        ));
        Ok(())
    }

    #[test]
    fn shell_syntax_never_reaches_the_runner() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let exec = executor(FakeRunner::with(vec![exited(0, b"")]), dir.path());
        let steps = [
            command("cargo test && rm -rf /", 0),
            command("echo $HOME", 0),
            command("cat *.rs", 0),
            command("FOO=1 cargo test", 0),
            command("echo \"$(id)\"", 0),
            command("echo 'unterminated", 0),
            command("   ", 0),
        ];
        let run = run_completed(&exec, &steps)?;
        for report in &run.steps {
            assert!(
                matches!(report.outcome, VerifyOutcome::Unverifiable { .. }),
                "{report:?}"
            );
        }
        assert!(exec.runner().seen()?.is_empty());
        Ok(())
    }

    #[test]
    fn split_command_handles_quotes_without_a_shell() -> TestResult {
        let words = split_command(r#"cargo test -p 'my crate' -- "a \"b\" \$c" x\ y"#)
            .map_err(TestError::Unexpected)?;
        assert_eq!(
            words,
            vec!["cargo", "test", "-p", "my crate", "--", "a \"b\" $c", "x y"]
        );
        Ok(())
    }

    #[test]
    fn artifact_present_passes_with_file_digest() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::create_dir(dir.path().join("out")).map_err(ctx("mkdir"))?;
        std::fs::write(dir.path().join("out/report.json"), b"{}").map_err(ctx("write"))?;
        let exec = executor(FakeRunner::default(), dir.path());
        let steps = [VerificationStep::Artifact {
            path: "./out/report.json".to_owned(),
        }];
        let run = run_completed(&exec, &steps)?;
        let VerifyOutcome::Passed { evidence } = only_outcome(&run)? else {
            return Err(TestError::Unexpected(format!("{run:?}")));
        };
        assert_eq!(evidence.locator, "workspace:out/report.json");
        assert_eq!(evidence.digest, Some(ContentDigest::of(b"{}")));
        Ok(())
    }

    #[test]
    fn artifact_missing_directory_and_oversize() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::create_dir(dir.path().join("sub")).map_err(ctx("mkdir"))?;
        std::fs::write(dir.path().join("big.bin"), [0_u8; 16]).map_err(ctx("write"))?;
        let config = VerifyConfig::new(dir.path(), "verifier").with_max_artifact_bytes(8);
        let exec = VerificationExecutor::new(FakeRunner::default(), config);
        let steps = [
            VerificationStep::Artifact {
                path: "nope.txt".to_owned(),
            },
            VerificationStep::Artifact {
                path: "sub".to_owned(),
            },
            VerificationStep::Artifact {
                path: "big.bin".to_owned(),
            },
        ];
        let run = run_completed(&exec, &steps)?;
        assert!(matches!(
            run.steps[0].outcome,
            VerifyOutcome::Failed {
                failure: StepFailure::ArtifactMissing { .. },
                ..
            }
        ));
        assert!(matches!(
            run.steps[1].outcome,
            VerifyOutcome::Failed {
                failure: StepFailure::ArtifactNotAFile { .. },
                ..
            }
        ));
        assert!(matches!(
            run.steps[2].outcome,
            VerifyOutcome::Unverifiable { .. }
        ));
        Ok(())
    }

    #[test]
    fn artifact_escape_attempts_are_rejected() -> TestResult {
        let outer = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let root = outer.path().join("ws");
        std::fs::create_dir(&root).map_err(ctx("mkdir"))?;
        std::fs::write(outer.path().join("secret"), b"x").map_err(ctx("write"))?;
        let exec = executor(FakeRunner::default(), &root);
        let mut steps = vec![
            VerificationStep::Artifact {
                path: "../secret".to_owned(),
            },
            VerificationStep::Artifact {
                path: "a/../../secret".to_owned(),
            },
            VerificationStep::Artifact {
                path: outer.path().join("secret").display().to_string(),
            },
            VerificationStep::Artifact {
                path: String::new(),
            },
        ];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outer.path().join("secret"), root.join("link"))
                .map_err(ctx("symlink"))?;
            steps.push(VerificationStep::Artifact {
                path: "link".to_owned(),
            });
        }
        let run = run_completed(&exec, &steps)?;
        assert_eq!(run.steps.len(), steps.len());
        for report in &run.steps {
            assert!(
                matches!(
                    report.outcome,
                    VerifyOutcome::Failed {
                        failure: StepFailure::PathEscape { .. },
                        evidence: None,
                    }
                ),
                "{report:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn trace_and_manual_are_unverifiable() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let exec = executor(FakeRunner::default(), dir.path());
        let steps = [
            VerificationStep::TraceEvent {
                name: "plan.applied".to_owned(),
            },
            VerificationStep::Manual {
                note: "UI ansehen".to_owned(),
            },
        ];
        let run = run_completed(&exec, &steps)?;
        assert_eq!(run.verdict(), RunVerdict::Unverifiable);
        assert!(
            run.steps
                .iter()
                .all(|report| matches!(report.outcome, VerifyOutcome::Unverifiable { .. }))
        );
        assert!(exec.runner().seen()?.is_empty());
        Ok(())
    }

    #[test]
    fn stop_policies_skip_the_rest() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let steps = [
            command("cargo test", 0),
            command("cargo clippy", 0),
            command("cargo doc", 0),
        ];

        let runner = FakeRunner::with(vec![exited(0, b""), exited(1, b""), exited(0, b"")]);
        let config = VerifyConfig::new(dir.path(), "v").with_stop(StopPolicy::OnFailure);
        let exec = VerificationExecutor::new(runner, config);
        let run = run_completed(&exec, &steps)?;
        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.skipped, 1);
        assert!(run.stopped_early());
        assert_eq!(run.verdict(), RunVerdict::Failed);

        // Unverifiable stoppt nur bei OnFirstNonPass; das Urteil bleibt
        // Unverifiable, auch wenn übersprungene Schritte bestanden hätten.
        let config = VerifyConfig::new(dir.path(), "v").with_stop(StopPolicy::OnFirstNonPass);
        let exec = VerificationExecutor::new(FakeRunner::default(), config);
        let run = run_completed(&exec, &steps)?;
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.skipped, 2);
        assert_eq!(run.verdict(), RunVerdict::Unverifiable);

        let exec = executor(FakeRunner::default(), dir.path());
        let run = run_completed(&exec, &steps)?;
        assert_eq!(run.steps.len(), 3);
        assert!(!run.stopped_early());
        Ok(())
    }

    #[test]
    fn empty_run_is_not_a_pass() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let exec = executor(FakeRunner::default(), dir.path());
        let run = run_completed(&exec, &[])?;
        assert_eq!(run.verdict(), RunVerdict::Unverifiable);
        Ok(())
    }

    #[test]
    fn unknown_exit_is_unverifiable() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let runner = FakeRunner::with(vec![Ok(CommandRun {
            exit: CommandExit::Unknown,
            ..ran(0, b"")
        })]);
        let exec = executor(runner, dir.path());
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert!(matches!(
            only_outcome(&run)?,
            VerifyOutcome::Unverifiable { .. }
        ));
        Ok(())
    }

    #[test]
    fn evidence_kind_inference() {
        let cases = [
            ("cargo test", EvidenceKind::CargoTest),
            ("cargo t -p x", EvidenceKind::CargoTest),
            ("cargo +nightly test --workspace", EvidenceKind::CargoTest),
            (
                "cargo -q --manifest-path a/Cargo.toml test",
                EvidenceKind::CargoTest,
            ),
            ("cargo nextest run", EvidenceKind::CargoTest),
            ("/usr/bin/cargo-nextest run", EvidenceKind::CargoTest),
            (
                "cargo clippy --workspace -- -D warnings",
                EvidenceKind::Clippy,
            ),
            ("cargo-clippy", EvidenceKind::Clippy),
            ("cargo build", EvidenceKind::Other),
            ("cargo", EvidenceKind::Other),
            ("make test", EvidenceKind::Other),
            ("cargo test | tee log", EvidenceKind::Other),
        ];
        for (cmd, expected) in cases {
            assert_eq!(infer_evidence_kind(cmd), expected, "{cmd}");
        }
    }

    #[test]
    fn ir_commands_become_zero_exit_steps() {
        let verification = Verification {
            profile: None,
            commands: vec!["cargo test".to_owned(), "cargo clippy".to_owned()],
        };
        let steps = steps_from_ir(&verification);
        assert_eq!(steps.len(), 2);
        assert!(matches!(
            &steps[1],
            VerificationStep::Command { cmd, expect_exit: 0 } if cmd == "cargo clippy"
        ));
    }

    fn sample_result() -> TestResult<JobResult> {
        use harw_job_runtime::coordinator::OutputCapture;
        use harw_job_runtime::{AttemptId, WorkId};

        let job_id = WorkId::try_from_str("verify-1").map_err(ctx("work id"))?;
        let attempt_id = AttemptId::new("verify-1-a1").map_err(ctx("attempt id"))?;
        Ok(JobResult {
            job_id,
            attempt_id,
            state: LifecycleState::Succeeded,
            exit: Some(ExitOutcome::Exited(0)),
            cancellation: None,
            reason: None,
            sandbox: Some(SandboxReport::uniform(EnforcementState::Enforced)),
            recovered: false,
            stdout: b"ok".to_vec(),
            stdout_omitted: 0,
            stderr: Vec::new(),
            stderr_omitted: 0,
            output_truncated: false,
            output_capture: OutputCapture::default(),
        })
    }

    #[test]
    fn cancelled_recovered_or_ambiguous_exit_cannot_be_a_normal_observation() -> TestResult {
        let base = sample_result()?;
        for state in [
            LifecycleState::Cancelled, LifecycleState::Lost, LifecycleState::Running,
            LifecycleState::Failed, LifecycleState::Starting, LifecycleState::Claimed,
        ] {
            assert!(command_run_from(JobResult { state, ..base.clone() }).is_err());
        }
        for bad in [
            JobResult { recovered: true, ..base.clone() },
            JobResult { stdout_omitted: 5, ..base.clone() },
            JobResult { cancellation: Some(harw_job_runtime::CancellationCause::User), ..base.clone() },
            JobResult { exit: Some(ExitOutcome::Exited(7)), ..base.clone() },
            JobResult { reason: Some("supervision error".into()), ..base.clone() },
            JobResult { sandbox: Some(SandboxReport::uniform(EnforcementState::NotEnforced)), ..base.clone() },
        ] {
            assert!(command_run_from(bad).is_err());
        }
        assert!(command_run_from(base).map_err(ctx("raw exit"))?.terminal.is_none());
        Ok(())
    }

    // A real Coordinator owns the receipt descriptor. Its fixture executor
    // refuses every execution/probe/reattach; no command is run by this test.
    struct ReceiptOnlyExecutor;
    impl Executor for ReceiptOnlyExecutor {
        type Identity=();
        fn start(&self,_:&JobSpec,_:&harw_job_runtime::coordinator::AttemptContext)
            ->Result<harw_job_runtime::coordinator::StartedAttempt<Self::Identity>,RuntimeError>{
            Err(RuntimeError::Unsupported{operation:"fixture start",detail:"receipt-only".into()})
        }
        fn probe(&self,_:&Self::Identity)->Result<harw_job_runtime::coordinator::Probe,RuntimeError>{
            Err(RuntimeError::Unsupported{operation:"fixture probe",detail:"receipt-only".into()})
        }
        fn reattach(&self,_:&Self::Identity,_:&harw_job_runtime::coordinator::AttemptContext)
            ->Result<harw_job_runtime::coordinator::AttemptRun,RuntimeError>{
            Err(RuntimeError::Unsupported{operation:"fixture reattach",detail:"receipt-only".into()})
        }
    }

    #[cfg(unix)]
    #[test]
    fn retained_verifier_owner_identity_is_not_the_path()->TestResult{
        use harw_job_runtime::{CoordinatorConfig,RunnerId};
        let home=tempfile::tempdir().map_err(ctx("home"))?;
        let workspace=tempfile::tempdir().map_err(ctx("workspace"))?;
        let root=home.path().join("jobs/verify/records");
        let config=CoordinatorConfig::new(RunnerId::new("work-driver-verify").map_err(ctx("runner"))?,workspace.path());
        let build=||->TestResult<_>{
            let store=harw_job_store::FsJobRecordStore::create_ambient(&root).map_err(ctx("store"))?;
            Ok(CoordinatorVerifyRunner::new(Coordinator::new(store,ReceiptOnlyExecutor,config.clone())
                .map_err(ctx("coordinator"))?))
        };
        let original=build()?;
        let reopened=build()?;
        let first=original.retained_source(home.path(),workspace.path()).ok_or(TestError::Missing("first"))?;
        let again=original.retained_source(home.path(),workspace.path()).ok_or(TestError::Missing("again"))?;
        let foreign=reopened.retained_source(home.path(),workspace.path()).ok_or(TestError::Missing("foreign"))?;
        assert!(first.matches_scope(home.path(),workspace.path()));
        assert!(foreign.matches_scope(home.path(),workspace.path()));
        assert!(first.same_owner(&again));
        assert!(!first.same_owner(&foreign));
        assert!(!foreign.same_owner(&first));
        original.retire_retained_source();
        assert!(!first.same_owner(&again));
        assert!(original.retained_source(home.path(),workspace.path()).is_none());
        assert!(foreign.matches_scope(home.path(),workspace.path()));
        Ok(())
    }

    #[test]
    fn fenced_process_exit_binds_input_attempt_and_step_for_both_verdicts() -> TestResult {
        use harw_job_runtime::{
            Budget, CoordinatorConfig, Deadline, Job, JobCompletion, JobKind, JobOutcome, JobState,
            LifecycleEvent, RunnerId, StoredJob,
            coordinator::{AttemptRecord, attempt_id_for},
        };
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let owner = RunnerId::new("work-driver-verify").map_err(ctx("owner"))?;
        let config = CoordinatorConfig::new(owner.clone(), dir.path());
        let at = jiff::Timestamp::UNIX_EPOCH;
        let timeout = SignedDuration::from_secs(60);
        let request = CommandRequest {
            program: "check".into(), raw: "check".into(), args: vec![],
            timeout: Duration::from_secs(60), output_tail_bytes: DEFAULT_OUTPUT_TAIL_BYTES,
        };
        let spec = JobSpec::command("check")
            .workspace(WorkspacePath::root())
            .timeout(timeout)
            .sandbox(SandboxProfileName::WorkspaceBuild)
            .sandbox_requirement(SandboxRequirement::Required)
            .build().map_err(ctx("spec"))?;
        let envelope = JobSpecEnvelope::new(spec).map_err(ctx("envelope"))?;
        for (expected, code) in [(0, 0), (0, 7), (7, 7)] {
            let mut live = sample_result()?;
            // Every declaration has its own process identity/fixture receipt.
            live.job_id = harw_types::WorkId::new();
            live.attempt_id = attempt_id_for(&live.job_id, 1).map_err(ctx("attempt"))?;
            let mut rec = AttemptRecord::<()>::claimed(
                live.job_id.clone(), live.attempt_id.clone(), owner.clone(), 1, at,
            ).map_err(ctx("claim"))?;
            let mut job = Job::new(
                live.job_id.clone(), JobKind::Custom("process".into()),
                Budget::unbounded(), config.retry.clone(), at,
            );
            let exit = ExitOutcome::Exited(code);
            let (last, outcome) = if code == 0 {
                job.state = JobState::Completed;
                (LifecycleEvent::Succeed, JobOutcome::Succeeded {
                    result: serde_json::json!({"attempt_id": live.attempt_id.to_string(), "exit": exit.to_string()}),
                })
            } else {
                job.state = JobState::Failed;
                rec.reason = Some(exit.to_string());
                (LifecycleEvent::Fail, JobOutcome::Failed { reason: format!("failed: {exit}") })
            };
            for event in [LifecycleEvent::Start, LifecycleEvent::Spawned, last] {
                rec.apply(event, at).map_err(ctx("event"))?;
            }
            rec.started_at = Some(at);
            rec.deadline = Some(Deadline::after(at, timeout).map_err(ctx("deadline"))?);
            rec.exit = Some(exit);
            rec.sandbox = live.sandbox;
            live.state = rec.state;
            live.exit = rec.exit;
            live.reason.clone_from(&rec.reason);
            let row = StoredJob {
                job, scope: config.scope.clone(),
                input: serde_json::to_value(&envelope).map_err(ctx("input"))?,
                submitted_at: at, not_before: at, lease: None, lease_epoch: 1,
                completion: Some(JobCompletion { completed_at: at, outcome }),
                cancellation: None, revision: 2, trace: None,
            };
            let check = |row: &StoredJob, rec: &AttemptRecord<()>, live: &JobResult| {
                checked_command_run(&config, &request, &envelope, row, rec, live.clone())
            };
            let runner = FakeRunner::with(vec![check(&row, &rec, &live)]);
            let run = run_completed(&executor(runner, dir.path()), &[command("check", expected)])?;
            let mut report = run.steps[0].clone();
            assert_eq!(report.outcome.is_passed(), code == expected);
            let expected_disposition = if code == 0 { RetainedProcessDisposition::Succeeded }
                else { RetainedProcessDisposition::Failed };
            let terminal = report.verified_command_terminal().ok_or(TestError::Missing("terminal"))?;
            assert_eq!(terminal.job, live.job_id);
            assert_eq!(terminal.attempt, live.attempt_id);
            assert_eq!(terminal.code, code);
            let digest = terminal.completion_digest();
            let home = tempfile::tempdir().map_err(ctx("verifier store"))?;
            let verifier_root=home.path().join("jobs").join("verify").join("records");
            let store=harw_job_store::FsJobRecordStore::create_ambient(&verifier_root).map_err(ctx("records"))?;
            let runner=CoordinatorVerifyRunner::new(
                Coordinator::new(store,ReceiptOnlyExecutor,config.clone()).map_err(ctx("coordinator"))?);
            let records=runner.coordinator.store().records();
            records.create(&row).map_err(ctx("completed job"))?;
            let retained = || retained_command_matches(home.path(), dir.path(), "check",
                &terminal.job, &terminal.attempt, code, digest);
            let disposition = || retained_command_disposition(home.path(), dir.path(), "check",
                &terminal.job, &terminal.attempt, code, digest);
            assert!(!retained());
            assert_eq!(disposition(), None);
            records.write_sidecar(harw_job_runtime::coordinator::ATTEMPTS_SIDECAR,
                terminal.attempt.as_str(), &rec.to_bytes().map_err(ctx("encode attempt"))?)
                .map_err(ctx("write attempt"))?;
            assert!(retained());
            assert_eq!(disposition(), Some(expected_disposition));
            #[cfg(unix)]
            {
                use harw_job_store::bounded_source::{SourceReadBudget,SourceReadRefusal as E};
                let row_len=std::fs::metadata(home.path().join("jobs/verify/records/records")
                    .join(format!("{}.json",terminal.job))).map_err(ctx("row bytes"))?.len();
                let attempt_len=rec.to_bytes().map_err(ctx("attempt bytes"))?.len() as u64;
                let bytes=2*(row_len+attempt_len);
                let mut live=||true;
                let new=|n| SourceReadBudget::new(n).ok_or(TestError::Missing("source budget"));
                let budget=new(2*bytes+1)?;
                for _ in 0..2 {
                    assert_eq!(retained_command_disposition_bounded(records,dir.path(),"check",
                        &terminal.job,&terminal.attempt,code,digest,&budget,&mut live),
                        Ok(Some(expected_disposition)));
                }
                assert_eq!(budget.used_bytes(),2*bytes);
                assert_eq!(retained_command_disposition_bounded(records,dir.path(),"check",
                    &terminal.job,&terminal.attempt,code,digest,&budget,&mut live),Err(E::Budget));
                assert!(!budget.available());
                let short=new(bytes)?;
                assert_eq!(retained_command_disposition_bounded(records,dir.path(),"check",
                    &terminal.job,&terminal.attempt,code,digest,&short,&mut live),Err(E::Budget));
                assert!(short.used_bytes()<bytes);
                let wrong=new(bytes+1)?;
                assert_eq!(retained_command_disposition_bounded(records,dir.path(),"other",
                    &terminal.job,&terminal.attempt,code,digest,&wrong,&mut live),Ok(None));
                assert_eq!(wrong.used_bytes(),row_len+attempt_len);
                let revoked=new(bytes+1)?;
                assert_eq!(retained_command_disposition_bounded(records,dir.path(),"check",
                    &terminal.job,&terminal.attempt,code,digest,&revoked,&mut ||false),Err(E::Denied));
                assert_eq!(revoked.used_bytes(),0);
                let source=runner.retained_source(home.path(),dir.path())
                    .ok_or(TestError::Missing("actual coordinator source"))?;
                assert!(source.matches_scope(home.path(),dir.path()));
                assert!(!source.matches_scope(home.path().join("other").as_path(),dir.path()));
                assert!(runner.retained_source(home.path(),&dir.path().join("other")).is_none());
                let bounded=new(bytes+1)?;
                assert_eq!(source.disposition("check",&terminal.job,&terminal.attempt,code,digest,
                    &bounded,&mut ||true),Ok(Some(expected_disposition)));
                assert_eq!(bounded.used_bytes(),bytes);
                // Replace the pathname with byte-equivalent retained data.
                // The old capability is never redirected to that copy.
                let moved=home.path().join("old-verifier");
                std::fs::rename(&verifier_root,&moved).map_err(ctx("move actual verifier"))?;
                let replacement=harw_job_store::RecordStore::<StoredJob>::create_ambient(&verifier_root)
                    .map_err(ctx("replacement"))?;
                replacement.create(&row).map_err(ctx("copy row"))?;
                replacement.write_sidecar(harw_job_runtime::coordinator::ATTEMPTS_SIDECAR,
                    terminal.attempt.as_str(),&rec.to_bytes().map_err(ctx("copy attempt"))?)
                    .map_err(ctx("write copy"))?;
                let replaced=new(bytes+1)?;
                assert_eq!(source.disposition("check",&terminal.job,&terminal.attempt,code,digest,
                    &replaced,&mut ||true),Err(E::Denied));
                assert_eq!(replaced.used_bytes(),0);
                assert!(!replaced.available());
                std::fs::rename(&verifier_root,home.path().join("copy-verifier")).map_err(ctx("move copy"))?;
                std::fs::rename(&moved,&verifier_root).map_err(ctx("restore actual verifier"))?;
                assert!(runner.retained_source(home.path(),dir.path()).is_none());
                assert!(!source.matches_scope(home.path(),dir.path()));

            }

            records.write_sidecar(harw_job_runtime::coordinator::ATTEMPTS_SIDECAR,
                terminal.attempt.as_str(), b"{}").map_err(ctx("corrupt attempt"))?;
            assert!(!retained());
            assert_eq!(disposition(), None);
            #[cfg(unix)]
            {
                use harw_job_store::bounded_source::{SourceReadBudget,SourceReadRefusal as E};
                let budget=SourceReadBudget::new(1024*1024).ok_or(TestError::Missing("source budget"))?;
                assert_eq!(retained_command_disposition_bounded(records,dir.path(),"check",
                    &terminal.job,&terminal.attempt,code,digest,&budget,&mut ||true),Err(E::Invalid));
                assert!(!budget.available());
            }
            assert!(retained_exit(&config, "check", &row, &rec, code, digest));
            assert!(!retained_exit(&config, "other", &row, &rec, code, digest));
            assert!(!retained_exit(&config, "check", &row, &rec, code, ContentDigest::of(b"synthetic")));
            let elsewhere = CoordinatorConfig::new(owner.clone(), dir.path().join("elsewhere"));
            assert!(!retained_exit(&elsewhere, "check", &row, &rec, code, digest));
            if let VerifyOutcome::Failed { evidence: Some(evidence), .. } = &report.outcome {
                // Relabelling the same observed exit as expected would otherwise
                // preserve the output digest, locator and coordinator identity.
                let mut relabelled = report.clone();
                relabelled.step = command("check", code);
                relabelled.outcome = VerifyOutcome::Passed { evidence: evidence.clone() };
                assert!(relabelled.verified_command_terminal().is_none());
            }
            report.index += 1;
            assert!(report.verified_command_terminal().is_none());
            report.index -= 1;
            let terminal = report.trace.as_mut().and_then(|t| t.terminal.as_mut())
                .ok_or(TestError::Missing("mutable terminal"))?;
            terminal.code += 1;
            assert!(!terminal.is_intact());
            assert!(report.verified_command_terminal().is_none());
            let discarded = discard_outcomes(run, "workspace changed");
            assert!(discarded.steps[0].trace.as_ref().and_then(|t| t.terminal.as_ref()).is_none());

            // Refusal at the durable boundary must prevent the next command,
            // including when the first exit would normally count as a pass.
            let prefix = executor(FakeRunner::with(vec![check(&row, &rec, &live)]), dir.path());
            let refuse: Box<CommandObserver> = Box::new(move |step| Box::pin(async move {
                assert_eq!(step.verified_command_terminal().map(|t| t.code), Some(code));
                false
            }));
            let VerifyRunOutcome::Completed(stopped) = block_on(prefix.run_observed(
                &[command("check", expected), command("remaining", 0)], now(), Some(refuse.as_ref()),
            ))? else { return Err(TestError::Missing("prefix")) };
            assert_eq!(prefix.runner().seen()?.len(), 1);
            assert_eq!(stopped.skipped, 1);
            assert!(matches!(only_outcome(&stopped)?, VerifyOutcome::Unverifiable { .. }));

            let wrong_input = StoredJob { input: serde_json::Value::Null, ..row.clone() };
            assert!(check(&wrong_input, &rec, &live).is_err());
            assert!(check(&StoredJob { lease_epoch: 2, ..row.clone() }, &rec, &live).is_err());
            assert!(check(&StoredJob { completion: None, ..row.clone() }, &rec, &live).is_err());
            let mut wrong = rec.clone();
            wrong.transitions.remove(2);
            assert!(check(&row, &wrong, &live).is_err());
            let mut late = rec.clone();
            late.deadline = Some(Deadline::at(at));
            assert!(check(&row, &late, &live).is_err());
            let mut foreign = live.clone();
            foreign.attempt_id = attempt_id_for(&live.job_id, 2).map_err(ctx("other attempt"))?;
            assert!(check(&row, &rec, &foreign).is_err());
        }
        Ok(())
    }

    #[test]
    fn coordinator_results_map_honestly() -> TestResult {
        let base = sample_result()?;
        let run = command_run_from(base.clone()).map_err(ctx("success"))?;
        assert_eq!(run.exit, CommandExit::Exited(0));
        assert!(!run.upstream_truncated);
        assert_eq!(run.stdout, b"ok");
        assert_eq!(run.locator.as_deref(), Some("job:verify-1"));

        // Gekürzte Ausgabe: nur das Ende (hinter der Lücke) wird Beleg.
        let cut = JobResult {
            stdout: b"headTAIL".to_vec(),
            stdout_omitted: 100,
            stderr: b"errsLAST".to_vec(),
            stderr_omitted: 7,
            output_truncated: true,
            output_capture: OutputCapture::new(4, 4),
            ..base.clone()
        };
        let run = command_run_from(cut).map_err(ctx("truncated"))?;
        assert!(run.upstream_truncated);
        assert_eq!(run.stdout, b"TAIL");
        assert_eq!(run.stderr, b"LAST");

        let timed_out = JobResult {
            state: LifecycleState::TimedOut,
            exit: Some(ExitOutcome::Signaled {
                signal: 9,
                core_dumped: false,
            }),
            ..base.clone()
        };
        assert_eq!(
            command_run_from(timed_out).map_err(ctx("timeout"))?.exit,
            CommandExit::TimedOut
        );

        // Start verweigert, Sandbox unzureichend → NoSandbox.
        let refused = JobResult {
            state: LifecycleState::Failed,
            exit: None,
            reason: Some("policy: requirement not met".to_owned()),
            sandbox: Some(SandboxReport::uniform(EnforcementState::NotEnforced)),
            ..base.clone()
        };
        assert!(matches!(
            command_run_from(refused),
            Err(RunnerError::NoSandbox { .. })
        ));

        // Lief, aber ohne Sandbox-Bericht → nicht geglaubt.
        let unreported = JobResult {
            sandbox: None,
            ..base
        };
        assert!(matches!(
            command_run_from(unreported),
            Err(RunnerError::NoSandbox { .. })
        ));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Workspace-Sperre
    // -----------------------------------------------------------------------

    #[test]
    fn second_executor_is_busy_while_the_workspace_lock_is_held() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        // Hält die Sperre, wie es eine parallele Verifikation täte.
        let holder = try_lock_workspace(dir.path())
            .map_err(ctx("lock"))?
            .ok_or_else(|| TestError::Unexpected("lock already held".to_owned()))?;

        let config =
            VerifyConfig::new(dir.path(), "verifier").with_lock_timeout(Duration::from_millis(50));
        let exec = VerificationExecutor::new(FakeRunner::default(), config);
        let outcome = block_on(exec.run(&[command("cargo test", 0)], now()))?;
        match outcome {
            VerifyRunOutcome::Busy { waited, lock_path } => {
                assert!(waited >= Duration::from_millis(50));
                assert!(lock_path.ends_with("verify.lock"));
            }
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        // Kein Befehl lief, während die Sperre umkämpft war.
        assert!(exec.runner().seen()?.is_empty());

        drop(holder);
        Ok(())
    }

    #[test]
    fn a_different_workspace_is_not_blocked() -> TestResult {
        let held = tempfile::tempdir().map_err(ctx("tempdir held"))?;
        let free = tempfile::tempdir().map_err(ctx("tempdir free"))?;
        let holder = try_lock_workspace(held.path())
            .map_err(ctx("lock"))?
            .ok_or_else(|| TestError::Unexpected("lock already held".to_owned()))?;

        let exec = executor(FakeRunner::with(vec![exited(0, b"")]), free.path());
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Passed);

        drop(holder);
        Ok(())
    }

    #[test]
    fn the_lock_is_released_after_the_run_completes() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let exec = executor(FakeRunner::with(vec![exited(0, b"")]), dir.path());
        let _run = run_completed(&exec, &[command("cargo test", 0)])?;

        // Der Guard wurde am Ende von `run` gedroppt; ein frischer
        // Versuch muss die Sperre sofort bekommen.
        let guard = try_lock_workspace(dir.path()).map_err(ctx("lock"))?;
        assert!(
            guard.is_some(),
            "lock should be free after the run completed"
        );
        Ok(())
    }

    #[test]
    fn a_second_run_on_the_same_executor_reacquires_the_lock() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let exec = executor(
            FakeRunner::with(vec![exited(0, b""), exited(0, b"")]),
            dir.path(),
        );
        let first = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(first.verdict(), RunVerdict::Passed);
        let second = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(second.verdict(), RunVerdict::Passed);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Workspace-Vergleich
    // -----------------------------------------------------------------------

    /// Runner, der wie ein Prüfbefehl in den Workspace schreibt und dann mit
    /// `code` endet. `edit` bekommt die Nummer des Aufrufs (ab 0).
    struct EditingRunner<F> {
        edit: F,
        code: i32,
        calls: AtomicUsize,
    }

    fn editing<F>(code: i32, edit: F) -> EditingRunner<F>
    where
        F: Fn(usize) -> io::Result<()> + Sync,
    {
        EditingRunner {
            edit,
            code,
            calls: AtomicUsize::new(0),
        }
    }

    impl<F> VerifyRunner for EditingRunner<F>
    where
        F: Fn(usize) -> io::Result<()> + Sync,
    {
        async fn run(&self, _request: &CommandRequest) -> Result<CommandRun, RunnerError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            (self.edit)(call).map_err(|error| RunnerError::Backend {
                reason: format!("fake edit: {error}"),
            })?;
            Ok(ran(self.code, b""))
        }
    }

    /// Workspace mit `src/lib.rs`.
    fn source_workspace() -> TestResult<tempfile::TempDir> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        fs::create_dir(dir.path().join("src")).map_err(ctx("mkdir src"))?;
        fs::write(dir.path().join("src/lib.rs"), b"fn a() {}").map_err(ctx("write lib"))?;
        Ok(dir)
    }

    /// Prüft, dass kein Schritt etwas belegt, und liefert die Gründe.
    fn discarded_reasons(run: &VerifyRun) -> TestResult<Vec<String>> {
        assert_eq!(run.verdict(), RunVerdict::Unverifiable, "{run:?}");
        assert!(run.passing_evidence().is_empty());
        run.steps
            .iter()
            .map(|report| match &report.outcome {
                VerifyOutcome::Unverifiable { reason } => Ok(reason.clone()),
                other => Err(TestError::Unexpected(format!("{other:?}"))),
            })
            .collect()
    }

    /// Ein Befehl mit Exit 0, der `edit` ausführt, muss verworfen werden und
    /// `path` nennen.
    fn assert_edit_is_rejected<F>(root: &Path, path: &str, edit: F) -> TestResult
    where
        F: Fn(usize) -> io::Result<()> + Sync,
    {
        let exec = executor(editing(0, edit), root);
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        let reasons = discarded_reasons(&run)?;
        assert!(
            reasons.iter().all(|reason| {
                reason.starts_with("verification changed the workspace") && reason.contains(path)
            }),
            "{path}: {reasons:?}"
        );
        assert!(run.steps.iter().all(|report| report.trace.is_some()));
        Ok(())
    }

    #[test]
    fn same_length_edit_with_restored_time_is_rejected() -> TestResult {
        let dir = source_workspace()?;
        let file = dir.path().join("src/lib.rs");
        let before = fs::metadata(&file).map_err(ctx("metadata before"))?;
        let time = before.modified().map_err(ctx("mtime before"))?;
        let target = file.clone();
        let exec = executor(
            editing(0, move |_| {
                fs::write(&target, b"fn b() {}")?;
                OpenOptions::new()
                    .write(true)
                    .open(&target)?
                    .set_modified(time)
            }),
            dir.path(),
        );
        let run = run_completed(&exec, &[command("cargo test", 0)])?;

        // Länge und Zeit verraten die Änderung nicht.
        let after = fs::metadata(&file).map_err(ctx("metadata after"))?;
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().map_err(ctx("mtime after"))?, time);
        assert_eq!(fs::read(&file).map_err(ctx("read"))?, b"fn b() {}");

        let reasons = discarded_reasons(&run)?;
        assert!(reasons[0].contains("src/lib.rs"), "{reasons:?}");
        assert!(run.steps[0].trace.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn mode_and_link_type_changes_are_rejected() -> TestResult {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = source_workspace()?;
        let file = dir.path().join("src/lib.rs");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).map_err(ctx("chmod"))?;
        let target = file.clone();
        assert_edit_is_rejected(dir.path(), "src/lib.rs", move |_| {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
        })?;

        // Gleicher Inhalt, aber nun hinter einem Symlink.
        let outside = tempfile::tempdir().map_err(ctx("tempdir outside"))?;
        let copy = outside.path().join("lib.rs");
        fs::copy(&file, &copy).map_err(ctx("copy"))?;
        assert_edit_is_rejected(dir.path(), "src/lib.rs", move |_| {
            fs::remove_file(&file)?;
            symlink(&copy, &file)
        })
    }

    #[test]
    fn added_and_removed_entries_are_rejected() -> TestResult {
        let dir = source_workspace()?;
        let root = dir.path().to_path_buf();
        assert_edit_is_rejected(dir.path(), "src/new.rs", {
            let root = root.clone();
            move |_| fs::write(root.join("src/new.rs"), b"")
        })?;
        assert_edit_is_rejected(dir.path(), "src/lib.rs", {
            let root = root.clone();
            move |_| fs::remove_file(root.join("src/lib.rs"))
        })?;
        assert_edit_is_rejected(dir.path(), "empty", move |_| {
            fs::create_dir(root.join("empty"))
        })?;
        Ok(())
    }

    #[test]
    fn only_the_top_level_build_output_may_change() -> TestResult {
        let dir = source_workspace()?;
        let root = dir.path().to_path_buf();
        let exec = executor(
            editing(0, {
                let root = root.clone();
                move |_| {
                    fs::create_dir_all(root.join("target/debug"))?;
                    fs::write(root.join("target/debug/x"), b"bin")
                }
            }),
            dir.path(),
        );
        let run = run_completed(&exec, &[command("cargo build", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Passed, "{run:?}");

        assert_edit_is_rejected(dir.path(), "src/target", move |_| {
            fs::create_dir(root.join("src/target"))
        })
    }

    #[cfg(unix)]
    #[test]
    fn build_output_behind_a_symlink_is_rejected() -> TestResult {
        let dir = source_workspace()?;
        let outside = tempfile::tempdir().map_err(ctx("tempdir outside"))?;
        let (link, elsewhere) = (dir.path().join("target"), outside.path().to_path_buf());
        assert_edit_is_rejected(dir.path(), "target", move |_| {
            std::os::unix::fs::symlink(&elsewhere, &link)
        })
    }

    #[test]
    fn a_later_edit_discards_earlier_passes_and_artifacts() -> TestResult {
        let dir = source_workspace()?;
        let file = dir.path().join("src/lib.rs");
        let exec = executor(
            editing(0, move |call| {
                if call == 1 {
                    fs::write(&file, b"fn c() {}")?;
                }
                Ok(())
            }),
            dir.path(),
        );
        let steps = [command("cargo test", 0), command("cargo clippy", 0)];
        let run = run_completed(&exec, &steps)?;
        assert_eq!(discarded_reasons(&run)?.len(), 2);

        // Ein Artefakt, das erst die Prüfung selbst anlegt, belegt nichts.
        let report = dir.path().join("report.txt");
        let exec = executor(editing(0, move |_| fs::write(&report, b"ok")), dir.path());
        let steps = [
            command("make report", 0),
            VerificationStep::Artifact {
                path: "report.txt".to_owned(),
            },
        ];
        let run = run_completed(&exec, &steps)?;
        assert_eq!(discarded_reasons(&run)?.len(), 2);
        Ok(())
    }

    #[test]
    fn a_failure_that_edits_is_unverifiable_and_a_clean_one_stays_failed() -> TestResult {
        let dir = source_workspace()?;
        let exec = executor(editing(1, |_| Ok(())), dir.path());
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Failed);

        let file = dir.path().join("src/lib.rs");
        let exec = executor(
            editing(1, move |_| fs::write(&file, b"fn d() {}")),
            dir.path(),
        );
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        let reasons = discarded_reasons(&run)?;
        assert!(
            reasons[0].ends_with("; before: exit code 1, expected 0"),
            "{reasons:?}"
        );
        Ok(())
    }

    #[test]
    fn exceeded_snapshot_limits_never_pass() -> TestResult {
        // Schon vorher zu groß: kein Befehl startet.
        for (entries, bytes, limit) in [
            (2, u64::MAX, "snapshot entry limit"),
            (usize::MAX, 4, "snapshot byte limit"),
        ] {
            let dir = source_workspace()?;
            let config =
                VerifyConfig::new(dir.path(), "verifier").with_snapshot_limits(entries, bytes);
            let exec = VerificationExecutor::new(editing(0, |_| Ok(())), config);
            let run = run_completed(&exec, &[command("cargo test", 0)])?;
            let reasons = discarded_reasons(&run)?;
            assert!(
                reasons[0].starts_with("workspace state before verification not comparable")
                    && reasons[0].contains(limit),
                "{reasons:?}"
            );
            assert!(run.steps[0].trace.is_none());
            assert_eq!(exec.runner().calls.load(Ordering::SeqCst), 0);
        }

        // Erst danach zu groß: Wurzel, src, src/lib.rs, .harw und
        // .harw/verify.lock füllen die Grenze genau aus.
        let dir = source_workspace()?;
        let added = dir.path().join("src/new.rs");
        let config = VerifyConfig::new(dir.path(), "verifier").with_snapshot_limits(5, u64::MAX);
        let exec = VerificationExecutor::new(editing(0, move |_| fs::write(&added, b"")), config);
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(exec.runner().calls.load(Ordering::SeqCst), 1);
        let reasons = discarded_reasons(&run)?;
        assert!(
            reasons[0].starts_with("workspace state after verification not comparable"),
            "{reasons:?}"
        );
        assert!(run.steps[0].trace.is_some());
        Ok(())
    }

    #[test]
    fn only_configured_service_dirs_may_change() -> TestResult {
        let dir = source_workspace()?;
        let records = dir.path().join("state/jobs");
        fs::create_dir_all(&records).map_err(ctx("mkdir records"))?;
        let write = move |call: usize| fs::write(records.join("record.json"), format!("{call}"));

        let config = VerifyConfig::new(dir.path(), "verifier")
            .with_service_dirs(vec![PathBuf::from("state/jobs")]);
        let exec = VerificationExecutor::new(editing(0, write.clone()), config);
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        assert_eq!(run.verdict(), RunVerdict::Passed, "{run:?}");

        fs::remove_file(dir.path().join("state/jobs/record.json")).map_err(ctx("rm record"))?;
        // Ein leerer Pfad nimmt nie die Wurzel aus.
        let config =
            VerifyConfig::new(dir.path(), "verifier").with_service_dirs(vec![PathBuf::new()]);
        let exec = VerificationExecutor::new(editing(0, write.clone()), config);
        let run = run_completed(&exec, &[command("cargo test", 0)])?;
        discarded_reasons(&run)?;

        fs::remove_file(dir.path().join("state/jobs/record.json")).map_err(ctx("rm record"))?;
        assert_edit_is_rejected(dir.path(), "state/jobs/record.json", write)
    }

    #[test]
    fn a_change_in_the_second_chunk_is_detected() -> TestResult {
        let dir = source_workspace()?;
        let file = dir.path().join("big.bin");
        let mut bytes = vec![7_u8; HASH_CHUNK_BYTES + 16];
        fs::write(&file, &bytes).map_err(ctx("write big"))?;
        if let Some(last) = bytes.last_mut() {
            *last = 8;
        }
        assert_edit_is_rejected(dir.path(), "big.bin", move |_| fs::write(&file, &bytes))
    }

    #[test]
    fn reported_paths_are_short_and_escaped() {
        assert_eq!(reported_path(Path::new("a\nb")), "a\\nb");
        let long = "x".repeat(MAX_REPORTED_PATH_CHARS + 20);
        assert_eq!(
            reported_path(Path::new(&long)).chars().count(),
            MAX_REPORTED_PATH_CHARS
        );
    }
}
