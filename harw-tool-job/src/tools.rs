//! Die Modell-Werkzeuge `job.start`, `job.status`, `job.logs`, `job.stop`,
//! `job.list`, `job.suspend` und `job.resume` ([`JobToolProvider`]).
//! There is deliberately no blocking wait tool:
//! job-managed work is background-only (the `transfer_to_*` handoff; inline agent tools are tracked as TODO(PL-90)) and its progress and end arrive as
//! notifications.
//!
//! # Sicherheitskontrakt
//! - `job.start`: [`Permission::ExecuteProcess`] (hier **und** im
//!   [`crate::JobLauncher`]), danach exakt der Freigabeweg von `shell.exec`
//!   ([`crate::ShellJobLauncher`]). Plan-Modus/lesende Profile haben kein
//!   `ExecuteProcess` und werden abgewiesen, bevor irgendetwas startet.
//! - `job.stop`: kein eigenes Recht — es startet nichts und wirkt nur auf
//!   Jobs, die der Aufrufer oder einer seiner Nachfahren gestartet hat
//!   (Orchestratoren ohne Shell dürfen die Jobs ihrer Worker stoppen). Die
//!   Freigabe regelt die Politik der Montage (nie auto-freigegeben).
//! - `job.suspend` / `job.resume` (PL-100 WP 3.5): wie `job.stop` kein
//!   eigenes Recht und dieselbe Besitzprüfung; die Montage fragt nach
//!   (`ALWAYS_ASK_TOOLS`), außer die Sitzung läuft mit vollem Zugriff
//!   (`ApprovalMode::FullAccess`). Eingefroren bzw. aufgetaut wird
//!   ausschließlich die von der Runtime bewiesene eigene cgroup des Jobs
//!   ([`crate::JobManager::suspend`]); ohne sie, und bei einem Freeze, den
//!   harw nicht vermerkt hat, wird typisiert abgelehnt. `job.resume` taut
//!   nur auf, wenn `meta.json` dauerhaft belegt, dass der Freeze harws
//!   eigener ist (`suspend_phase` = `applied`); ein ungeklärtes Anhalten
//!   (`intent`, auch ältere Einträge ohne Phase) lehnt es ab
//!   ([`crate::JobError::SuspensionUnresolved`]), ohne die cgroup
//!   anzufassen. `job.status` zeigt die Phase. `job.stop` taut einen
//!   angehaltenen Job nie auf (SIGKILL eingefroren).
//!   Eine optionale `finding_id` (UUIDv4, streng geprüft, nur kleine
//!   Hex-Ziffern zurückgegeben) landet nur im Log und im Ergebnis und wählt
//!   nie das Ziel. Wiederholtes Anhalten bzw. Fortsetzen ist idempotent
//!   (`"changed": false`).
//! - Alle Werkzeuge außer `job.list` nehmen eine `job_id`; unbekannte und
//!   fremde Jobs bekommen **dieselbe** Meldung. Steuern dürfen nur der
//!   Erzeuger und seine Vorfahren ([`crate::JobOwner::may_control`]); die
//!   aufrufende Sitzung kommt aus dem Ausführungskontext, nie aus Argumenten.
//! - `cwd` muss im Workspace liegen (kanonisiert); Umgebungsvariablen werden
//!   nur mit gültigem Namen und gequotetem Wert übernommen, ihre Werte nie
//!   in `meta.json` gespeichert.
//! - Auf dem Host läuft ein Job mit gefilterter Umgebung (`env_clear` plus
//!   Allowlist: PATH, HOME, Locale, Build-Variablen wie `CARGO_*`/
//!   `RUSTFLAGS`/`CC`, `SSH_AUTH_SOCK`, `XDG_*`; Namen mit TOKEN, SECRET,
//!   PASSWORD, PASSWD, CREDENTIAL oder API_KEY fallen weg). Alles andere
//!   muss der Aufrufer über `env` ausdrücklich übergeben; diese Variablen
//!   stehen als `export …` im Befehlstext und überstehen den Filter.
//! - `job.list` zeigt ohne `kind` nur eine Zusammenfassung je Kategorie;
//!   Arbeitseinträge (`work`) sieht das Werkzeug nicht, nur `harw jobs list
//!   --kind work` des Operators.
//!
//! # Nebenläufigkeit
//! `job.status`, `job.logs` und `job.list` sind `parallel_safe`
//! (lesend), `job.start`, `job.stop`, `job.suspend` und `job.resume` nicht.

use crate::launcher::JobLauncher;
use crate::logs::{LogQuery, LogSlice, read_log};
use crate::manager::{Caller, JobError, JobManager, JobOrigin, StartRequest, SuspendOutcome};
use crate::model::{JobEndReason, JobId, JobOwner, JobState, JobStatus, STDERR_LOG, STDOUT_LOG};
use crate::procfs::JobSignal;
use harw_authority::Permission;
use harw_tools::{
    ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture, ToolOutput, ToolsError,
    schema::{AdditionalProperties, JsonSchema, JsonSchemaType},
    spec::{FunctionToolSpec, ToolName, ToolSpec},
};
use harw_types::SessionId;
use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// Name des Startwerkzeugs.
pub const JOB_START_TOOL: &str = "job.start";
/// Name des Statuswerkzeugs.
pub const JOB_STATUS_TOOL: &str = "job.status";
/// Name des Logwerkzeugs.
pub const JOB_LOGS_TOOL: &str = "job.logs";
/// Name des Stopwerkzeugs.
pub const JOB_STOP_TOOL: &str = "job.stop";
/// Name des Listenwerkzeugs.
pub const JOB_LIST_TOOL: &str = "job.list";
/// Name des Werkzeugs, das einen eigenen Job anhält (einfriert; PL-100
/// WP 3.5). Gehört in `ALWAYS_ASK_TOOLS` der Montage.
pub const JOB_SUSPEND_TOOL: &str = "job.suspend";
/// Name des Werkzeugs, das einen angehaltenen Job fortsetzt (auftaut;
/// PL-100 WP 3.5). Gehört in `ALWAYS_ASK_TOOLS` der Montage.
pub const JOB_RESUME_TOOL: &str = "job.resume";

/// Hinweis im Ergebnis von `job.stop`, wenn ein angehaltener Job statt mit
/// dem verlangten Signal eingefroren mit SIGKILL beendet wurde.
const SUSPENDED_STOP_NOTE: &str = "the job was suspended: it was killed while frozen \
     (SIGKILL) instead of being resumed for the requested signal; job.resume it first for a \
     graceful stop (refused while its suspension is unresolved)";

/// Alle Job-Werkzeuge in Registrierungsreihenfolge (`job.suspend` und
/// `job.resume` hinten, damit die Positionen der älteren gleich bleiben).
pub const JOB_TOOL_NAMES: [&str; 7] = [
    JOB_START_TOOL,
    JOB_STATUS_TOOL,
    JOB_LOGS_TOOL,
    JOB_STOP_TOOL,
    JOB_LIST_TOOL,
    JOB_SUSPEND_TOOL,
    JOB_RESUME_TOOL,
];

/// Die rein lesenden Job-Werkzeuge (Kandidaten für `AUTO_APPROVED_TOOLS`).
pub const JOB_READ_TOOLS: [&str; 3] = [JOB_STATUS_TOOL, JOB_LOGS_TOOL, JOB_LIST_TOOL];

/// Die Werkzeuge, die Orchestratoren ohne Shell tragen: lesen und stoppen —
/// kein `job.start`, kein blockierendes Warten. `job.suspend`/`job.resume`
/// gehören (noch) nicht dazu: ob Orchestratoren Jobs ihrer Worker anhalten
/// dürfen, entscheidet die Montage (PL-100 WP 3.5, offen).
pub const JOB_CONTROL_TOOLS: [&str; 4] =
    [JOB_STATUS_TOOL, JOB_LOGS_TOOL, JOB_STOP_TOOL, JOB_LIST_TOOL];

/// Der Befehlstext eines `job.start`-Aufrufs für Freigabe und Auto-Modus:
/// `command` bzw. `argv`, mit [`shell_quote`] zu einem Befehl verbunden.
///
/// # Beschreibung
/// Dieselbe Textform, die `job.start` anzeigt und ausführt (ohne das
/// `export …`-Präfix der Umgebungsvariablen und ohne `cd`). `None`, wenn
/// weder ein nicht-leeres `command` noch ein nicht-leeres `argv` vorliegt
/// oder beide gesetzt sind (der Aufruf scheitert dann ohnehin).
///
/// # Beispiele
/// ```rust
/// use harw_tool_job::job_start_command_text;
/// use serde_json::json;
///
/// assert_eq!(
///     job_start_command_text(&json!({"argv": ["cargo", "build", "a b"]})).as_deref(),
///     Some("cargo build 'a b'")
/// );
/// assert_eq!(
///     job_start_command_text(&json!({"command": "make -j8"})).as_deref(),
///     Some("make -j8")
/// );
/// assert_eq!(job_start_command_text(&json!({})), None);
/// ```
#[must_use]
pub fn job_start_command_text(arguments: &Value) -> Option<String> {
    let command = arguments
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.trim().is_empty());
    let argv: Option<Vec<&str>> = arguments
        .get("argv")
        .and_then(Value::as_array)
        .map(|words| words.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .filter(|words| !words.is_empty());
    match (command, argv) {
        (Some(command), None) => Some(command.to_owned()),
        (None, Some(words)) => Some(
            words
                .into_iter()
                .map(shell_quote)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

/// Vorgabe für `job.logs` ohne `tail`/`since_line`.
const DEFAULT_LOG_TAIL: usize = 100;
/// Höchstzahl Zeilen je Stream in `job.logs`.
const MAX_LOG_LINES: usize = 500;
/// Byte-Budget von `job.logs` (beide Streams zusammen).
const MAX_LOG_BYTES: usize = 48 * 1024;
/// Höchstlänge des Anzeigenamens.
const MAX_NAME_CHARS: usize = 80;
/// Höchstzahl Umgebungsvariablen.
const MAX_ENV_VARS: usize = 64;
/// Höchstzahl Jobs in `job.list`.
const MAX_LIST_ENTRIES: usize = 100;
/// Hinweis von `job.list` zur Kategorie `work`, die das Werkzeug nicht sieht.
const WORK_NOT_VISIBLE: &str = "work items are not visible to job.list; the operator lists them with `harw jobs list --kind work`";

/// Liefert die Elternkette einer Agenten-Sitzung (nächstliegend zuerst).
///
/// # Description
/// Die Montage implementiert das über den Agentenbaum (Spawner-Register);
/// ohne Montage ([`NoLineage`]) darf nur der Erzeuger selbst steuern.
pub trait JobLineage: Send + Sync {
    /// Vorfahren von `session`: Elternteil, Großelternteil, …, Wurzel.
    fn ancestors(&self, session: &SessionId) -> Vec<String>;
}

/// Keine bekannte Elternkette.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoLineage;

impl JobLineage for NoLineage {
    fn ancestors(&self, _session: &SessionId) -> Vec<String> {
        Vec::new()
    }
}

/// Elternkette aus einer Funktion (z. B. einem Abschluss über das
/// Spawner-Register der Montage).
pub struct FnLineage<F>(pub F);

impl<F> JobLineage for FnLineage<F>
where
    F: Fn(&SessionId) -> Vec<String> + Send + Sync,
{
    fn ancestors(&self, session: &SessionId) -> Vec<String> {
        (self.0)(session)
    }
}

struct Shared {
    manager: Arc<JobManager>,
    launcher: Arc<dyn JobLauncher>,
    lineage: Arc<dyn JobLineage>,
}

/// Registriert die sieben Job-Werkzeuge.
///
/// # Examples
/// ```rust,no_run
/// use std::sync::Arc;
/// use harw_extension_api::contributors::ToolProvider;
/// use harw_tool_job::{JobManager, JobManagerConfig, JobToolProvider, NoopNotifier, ShellJobLauncher};
/// use harw_tool_shell::ShellToolProvider;
///
/// # fn main() -> std::io::Result<()> {
/// let manager = JobManager::new(JobManagerConfig::new("/tmp/harw-state"), Arc::new(NoopNotifier))?;
/// let provider = JobToolProvider::new(manager, Arc::new(ShellJobLauncher::new(ShellToolProvider::new())));
/// assert_eq!(provider.tools().len(), 7);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct JobToolProvider {
    shared: Arc<Shared>,
}

impl JobToolProvider {
    /// Baut den Provider ohne Elternkette ([`NoLineage`]).
    #[must_use]
    pub fn new(manager: Arc<JobManager>, launcher: Arc<dyn JobLauncher>) -> Self {
        Self {
            shared: Arc::new(Shared {
                manager,
                launcher,
                lineage: Arc::new(NoLineage),
            }),
        }
    }

    /// Setzt die Quelle der Elternkette (Besitz: Erzeuger + Vorfahren).
    #[must_use]
    pub fn with_lineage(self, lineage: Arc<dyn JobLineage>) -> Self {
        Self {
            shared: Arc::new(Shared {
                manager: Arc::clone(&self.shared.manager),
                launcher: Arc::clone(&self.shared.launcher),
                lineage,
            }),
        }
    }

    /// Die zugrunde liegende Job-Verwaltung.
    #[must_use]
    pub fn manager(&self) -> &Arc<JobManager> {
        &self.shared.manager
    }
}

/// Kurzform für die Montage: Provider mit Elternkette.
#[must_use]
pub fn job_tools(
    manager: Arc<JobManager>,
    launcher: Arc<dyn JobLauncher>,
    lineage: Arc<dyn JobLineage>,
) -> JobToolProvider {
    JobToolProvider::new(manager, launcher).with_lineage(lineage)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Start,
    Status,
    Logs,
    Stop,
    List,
    Suspend,
    Resume,
}

// ── Schema ────────────────────────────────────────────────────────────────────

fn prop(schema_type: JsonSchemaType, description: &str) -> JsonSchema {
    JsonSchema {
        schema_type: Some(schema_type),
        description: Some(description.to_owned()),
        ..Default::default()
    }
}

fn string_array(description: &str) -> JsonSchema {
    JsonSchema {
        schema_type: Some(JsonSchemaType::Array),
        description: Some(description.to_owned()),
        items: Some(Box::new(JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn object(properties: Vec<(&str, JsonSchema)>, required: &[&str]) -> JsonSchema {
    JsonSchema {
        schema_type: Some(JsonSchemaType::Object),
        properties: Some(
            properties
                .into_iter()
                .map(|(name, schema)| (name.to_owned(), schema))
                .collect::<BTreeMap<_, _>>(),
        ),
        required: Some(required.iter().map(|name| (*name).to_owned()).collect()),
        additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
        ..Default::default()
    }
}

fn job_id_prop() -> JsonSchema {
    prop(
        JsonSchemaType::String,
        "Job id returned by job.start (e.g. job-20260924-101112-001).",
    )
}

fn spec(name: &str, description: &str, parameters: JsonSchema) -> ToolSpec {
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(name),
        description: description.to_owned(),
        parameters,
        strict: true,
    })
}

/// Spezifikation von `job.start`.
fn job_start_spec() -> ToolSpec {
    spec(
        JOB_START_TOOL,
        "Start a long-running command as a background job and return its job_id at once. \
         Use this instead of shell.exec (and never tmux) for anything that may take longer \
         than about 2 minutes or that you want to follow: builds (cargo, cmake/ninja, make), \
         package restores (vcpkg, npm, pip), test suites, servers. Same permissions and \
         approval as shell.exec (sandbox or approved host mode; sudo only via \
         host.sudo_exec). Give either `command` (shell text for /bin/sh -c) or `argv` \
         (exact argument vector). stdout/stderr go to log files. You automatically get \
         system notes: job start, progress every notify_every_secs (default 60, only when \
         something changed; 0 = off), error lines as they appear, and the end with exit \
         code, duration and the last 20 lines. Do not poll in a loop: continue other work \
         or end your turn; the end note arrives on its own. For a non-blocking snapshot \
         use job.status. On the host the job gets a filtered environment (PATH, HOME, \
         locale, build-tool variables such as CARGO_*/RUSTFLAGS/CC, SSH_AUTH_SOCK, XDG_*; \
         names containing TOKEN/SECRET/PASSWORD/PASSWD/CREDENTIAL/API_KEY are removed); \
         pass anything else explicitly via env.",
        object(
            vec![
                (
                    "command",
                    prop(
                        JsonSchemaType::String,
                        "Shell command for /bin/sh -c. Mutually exclusive with argv.",
                    ),
                ),
                (
                    "argv",
                    string_array(
                        "Exact argument vector, e.g. [\"cargo\", \"build\", \"--release\"]. \
                         Mutually exclusive with command.",
                    ),
                ),
                (
                    "cwd",
                    prop(
                        JsonSchemaType::String,
                        "Working directory inside the workspace (relative to the workspace \
                         root or absolute). Default: workspace root.",
                    ),
                ),
                (
                    "name",
                    prop(
                        JsonSchemaType::String,
                        "Short human-readable job name, e.g. \"ladybird build\".",
                    ),
                ),
                (
                    "env",
                    string_array("Extra environment variables as \"NAME=value\" strings."),
                ),
                (
                    "notify_every_secs",
                    prop(
                        JsonSchemaType::Integer,
                        "Seconds between progress notes (default 60, min 10, max 3600; 0 \
                         disables periodic notes, errors and the end are still reported).",
                    ),
                ),
            ],
            &["name"],
        ),
    )
}

/// Spezifikation von `job.status`.
fn job_status_spec() -> ToolSpec {
    spec(
        JOB_STATUS_TOOL,
        "Status of one of your jobs: state (queued/running/suspended/succeeded/failed/\
         stopped/detached/unknown), pid, runtime, exit code, recognised progress, warning/error \
         counts, the last output lines, sandbox profile (host/bwrap), end reason \
         (exited/signal/stopped/timeout/launch-error/unknown), whether leftover processes \
         were reaped, whether a log hit its size budget, launch warnings.",
        object(vec![("job_id", job_id_prop())], &["job_id"]),
    )
}

/// Spezifikation von `job.logs`.
fn job_logs_spec() -> ToolSpec {
    spec(
        JOB_LOGS_TOOL,
        "Read a job's stdout/stderr log files. Default: the last 100 lines of both \
         streams. `tail` returns the last N (matching) lines, `since_line` starts at a line \
         number (1-based; use the numbers from a previous call to read only new output), \
         `grep` keeps lines containing a plain substring. Output is capped (~48 KiB).",
        object(
            vec![
                ("job_id", job_id_prop()),
                (
                    "stream",
                    JsonSchema {
                        enum_values: Some(vec![json!("both"), json!("stdout"), json!("stderr")]),
                        ..prop(
                            JsonSchemaType::String,
                            "Which log to read: both (default), stdout or stderr.",
                        )
                    },
                ),
                (
                    "tail",
                    prop(
                        JsonSchemaType::Integer,
                        "Return only the last N matching lines (max 500).",
                    ),
                ),
                (
                    "since_line",
                    prop(
                        JsonSchemaType::Integer,
                        "Start at this line number (1-based).",
                    ),
                ),
                (
                    "grep",
                    prop(
                        JsonSchemaType::String,
                        "Plain substring filter (not a regex).",
                    ),
                ),
            ],
            &["job_id"],
        ),
    )
}

/// Spezifikation von `job.stop`.
fn job_stop_spec() -> ToolSpec {
    spec(
        JOB_STOP_TOOL,
        "Stop one of your jobs: sends `signal` (TERM default; INT, HUP or KILL) to the \
         whole process group, then SIGKILL after a grace period. Also kills processes the \
         job left behind in its process group. A suspended job is never resumed by a stop: \
         it gets KILL at once and ends while frozen (`signal_sent` says SIGKILL); for a \
         graceful stop, job.resume it first (refused while its suspension is unresolved, \
         `suspend_phase: \"intent\"`).",
        object(
            vec![
                ("job_id", job_id_prop()),
                (
                    "signal",
                    JsonSchema {
                        enum_values: Some(vec![
                            json!("TERM"),
                            json!("INT"),
                            json!("HUP"),
                            json!("KILL"),
                        ]),
                        ..prop(
                            JsonSchemaType::String,
                            "Signal to send first (default TERM).",
                        )
                    },
                ),
            ],
            &["job_id"],
        ),
    )
}

/// Optionales `finding_id`-Argument von `job.suspend`/`job.resume`.
fn finding_id_prop() -> JsonSchema {
    prop(
        JsonSchemaType::String,
        "Optional id of the DoD finding (UUIDv4) this action responds to. Only recorded \
         in the log and echoed back; it never selects the job.",
    )
}

/// Spezifikation von `job.suspend` (PL-100 WP 3.5).
fn job_suspend_spec() -> ToolSpec {
    spec(
        JOB_SUSPEND_TOOL,
        "Suspend (freeze) one of your running jobs: its own cgroup is frozen, so all of its \
         processes stop at once without being killed and keep their state; job.resume \
         continues them. Only for jobs that run in their own cgroup (delegated cgroup \
         root); refused otherwise, and refused when someone else (an operator, the Warden) \
         already froze it. Needs approval unless the session runs with full access. \
         Freezing is asynchronous: `frozen: false` right after a suspend means the \
         processes are still stopping. Suspended time does not count as active runtime \
         and uses no CPU budget; the job keeps its running slot. Suspending an already \
         suspended job only re-applies the freeze. If harw could not record that its \
         freeze took effect (`suspend_phase: \"intent\"`, an unresolved suspension), a \
         new suspend freezes the job again only while its cgroup is not frozen. \
         job.stop kills a suspended job without resuming it.",
        object(
            vec![("job_id", job_id_prop()), ("finding_id", finding_id_prop())],
            &["job_id"],
        ),
    )
}

/// Spezifikation von `job.resume` (PL-100 WP 3.5).
fn job_resume_spec() -> ToolSpec {
    spec(
        JOB_RESUME_TOOL,
        "Resume (thaw) one of your jobs suspended by job.suspend: its processes continue \
         where they stopped and the remaining runtime budget continues. Needs approval \
         unless the session runs with full access. Never lifts a freeze someone else set \
         (refused); `frozen: true` after a resume means such a freeze (e.g. of a parent \
         cgroup) still holds the job. Only a suspension recorded as harw's own \
         (`suspend_phase: \"applied\"`) is resumed; an unresolved one (`\"intent\"`) is \
         refused without touching the job (job.stop still kills it). Resuming a job that \
         is not suspended changes nothing.",
        object(
            vec![("job_id", job_id_prop()), ("finding_id", finding_id_prop())],
            &["job_id"],
        ),
    )
}

/// Spezifikation von `job.list`.
fn job_list_spec() -> ToolSpec {
    spec(
        JOB_LIST_TOOL,
        "Without kind: a summary per category (process = your background jobs from \
         job.start, work = durable work items) with counts per state. With \
         kind=\"process\": the rows (state, owner, sandbox profile, end reason, runtime, \
         progress). Use job.status for one job.",
        object(
            vec![(
                "kind",
                JsonSchema {
                    enum_values: Some(vec![json!("work"), json!("process")]),
                    ..prop(
                        JsonSchemaType::String,
                        "Category whose rows to list: process or work. Omit for the \
                         summary.",
                    )
                },
            )],
            &[],
        ),
    )
}

// ── Argumente ─────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartArgs {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default)]
    cwd: Option<String>,
    name: String,
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "harw_extension_api::lenient::lenient_opt_u64"
    )]
    notify_every_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobIdArgs {
    job_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogsArgs {
    job_id: String,
    #[serde(default)]
    stream: Option<String>,
    #[serde(
        default,
        deserialize_with = "harw_extension_api::lenient::lenient_opt_usize"
    )]
    tail: Option<usize>,
    #[serde(
        default,
        deserialize_with = "harw_extension_api::lenient::lenient_opt_u64"
    )]
    since_line: Option<u64>,
    #[serde(default)]
    grep: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopArgs {
    job_id: String,
    #[serde(default)]
    signal: Option<String>,
}

/// Argumente von `job.suspend` und `job.resume`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuspendArgs {
    job_id: String,
    #[serde(default)]
    finding_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    #[serde(default)]
    kind: Option<String>,
}

/// Kategorie der Zeilenansicht von `job.list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListKind {
    /// Durable Arbeitseinträge (für das Werkzeug unsichtbar).
    Work,
    /// Hintergrund-Jobs aus `job.start`.
    Process,
}

/// `None`/leer ⇒ Zusammenfassung; sonst `work` oder `process`.
fn parse_list_kind(raw: Option<&str>) -> Result<Option<ListKind>, ToolsError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some("work") => Ok(Some(ListKind::Work)),
        Some("process") => Ok(Some(ListKind::Process)),
        Some(other) => Err(invalid(
            JOB_LIST_TOOL,
            format!("kind must be work or process, got `{other}`"),
        )),
    }
}

fn invalid(tool: &str, reason: impl Into<String>) -> ToolsError {
    ToolsError::InvalidArguments {
        name: tool.to_owned(),
        reason: reason.into(),
    }
}

fn parse_args<T: DeserializeOwned>(tool: &str, call: &ToolCall) -> Result<T, ToolsError> {
    // `{}` statt `null` für Werkzeuge ohne Argumente.
    let arguments = if call.arguments.is_null() {
        json!({})
    } else {
        call.arguments.clone()
    };
    serde_json::from_value(arguments).map_err(|err| invalid(tool, err.to_string()))
}

fn parse_job_id(tool: &str, raw: &str) -> Result<JobId, ToolsError> {
    JobId::parse(raw).ok_or_else(|| invalid(tool, format!("invalid job_id `{raw}`")))
}

/// Ob `raw` eine UUIDv4 in kanonischer Schreibweise ist
/// (`xxxxxxxx-xxxx-4xxx-[89ab]xxx-xxxxxxxxxxxx`, Hex in beliebiger
/// Groß-/Kleinschreibung). Eine Null-UUID ist nie v4.
fn is_uuid_v4(raw: &str) -> bool {
    raw.len() == 36
        && raw.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Prüft die optionale `finding_id` von `job.suspend`/`job.resume`.
///
/// # Returns
/// `None` ohne (oder mit leerer) Angabe, sonst die UUIDv4 in Kleinbuchstaben
/// — danach enthält sie nur `[0-9a-f-]` und darf unverändert in Log und
/// Ergebnis. Eine ungültige Angabe wird nie zurückgegeben (auch nicht in der
/// Fehlermeldung).
fn parse_finding_id(tool: &str, raw: Option<&str>) -> Result<Option<String>, ToolsError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    if is_uuid_v4(raw) {
        Ok(Some(raw.to_ascii_lowercase()))
    } else {
        Err(invalid(
            tool,
            "finding_id must be a UUIDv4 (xxxxxxxx-xxxx-4xxx-[89ab]xxx-xxxxxxxxxxxx)",
        ))
    }
}

/// Quotet ein Wort für `/bin/sh` (einfache Anführungszeichen).
///
/// # Examples
/// ```rust
/// use harw_tool_job::shell_quote;
///
/// assert_eq!(shell_quote("cargo"), "cargo");
/// assert_eq!(shell_quote("it's here"), "'it'\\''s here'");
/// ```
#[must_use]
pub fn shell_quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte));
    if safe {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Geprüfter Start: Anzeige- und Ausführungsform.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Composed {
    name: String,
    display: String,
    shell: String,
    cwd: Option<PathBuf>,
    env_keys: Vec<String>,
}

fn compose(args: &StartArgs, workspace_root: &Path) -> Result<Composed, String> {
    let name = args.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("name must be 1-{MAX_NAME_CHARS} characters"));
    }
    if name.chars().any(char::is_control) {
        return Err("name must not contain control characters".to_owned());
    }

    let command = args.command.as_deref().filter(|c| !c.trim().is_empty());
    let argv = args.argv.as_ref().filter(|argv| !argv.is_empty());
    let display = match (command, argv) {
        (Some(_), Some(_)) => return Err("give either `command` or `argv`, not both".to_owned()),
        (None, None) => return Err("one of `command` or `argv` is required".to_owned()),
        (Some(command), None) => {
            if command.contains('\0') {
                return Err("command must not contain NUL bytes".to_owned());
            }
            command.to_owned()
        }
        (None, Some(argv)) => {
            if argv.iter().any(|word| word.contains('\0')) {
                return Err("argv must not contain NUL bytes".to_owned());
            }
            if argv[0].trim().is_empty() {
                return Err("argv[0] must not be blank".to_owned());
            }
            argv.iter()
                .map(String::as_str)
                .map(shell_quote)
                .collect::<Vec<_>>()
                .join(" ")
        }
    };

    let mut prefix = String::new();
    let mut env_keys = Vec::new();
    if let Some(env) = &args.env {
        if env.len() > MAX_ENV_VARS {
            return Err(format!("at most {MAX_ENV_VARS} env entries"));
        }
        let mut assignments = Vec::new();
        for entry in env {
            let Some((key, value)) = entry.split_once('=') else {
                return Err(format!("env entry `{entry}` must look like NAME=value"));
            };
            if !valid_env_name(key) {
                return Err(format!("invalid environment variable name `{key}`"));
            }
            if value.contains('\0') {
                return Err(format!("env value of `{key}` must not contain NUL bytes"));
            }
            assignments.push(format!("{key}={}", shell_quote(value)));
            env_keys.push(key.to_owned());
        }
        if !assignments.is_empty() {
            prefix.push_str("export ");
            prefix.push_str(&assignments.join(" "));
            prefix.push_str(" && ");
        }
    }

    let cwd = match args
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        None => None,
        Some(raw) => {
            let requested = Path::new(raw);
            let joined = if requested.is_absolute() {
                requested.to_path_buf()
            } else {
                workspace_root.join(requested)
            };
            let canonical = joined
                .canonicalize()
                .map_err(|err| format!("cwd `{raw}` is not accessible: {err}"))?;
            if !canonical.starts_with(workspace_root) {
                return Err(format!("cwd `{raw}` is outside the workspace"));
            }
            if !canonical.is_dir() {
                return Err(format!("cwd `{raw}` is not a directory"));
            }
            let text = canonical
                .to_str()
                .ok_or_else(|| format!("cwd `{raw}` is not valid UTF-8"))?
                .to_owned();
            prefix.push_str("cd ");
            prefix.push_str(&shell_quote(&text));
            prefix.push_str(" && ");
            Some(canonical)
        }
    };

    Ok(Composed {
        name: name.to_owned(),
        shell: format!("{prefix}{display}"),
        display,
        cwd,
        env_keys,
    })
}

// ── Ausgaben ──────────────────────────────────────────────────────────────────

fn status_json(status: &JobStatus) -> Value {
    status_json_at(status, Timestamp::now())
}

/// [`status_json`] zum Zeitpunkt `now` (Haltezeit und aktive Laufzeit).
fn status_json_at(status: &JobStatus, now: Timestamp) -> Value {
    let meta = &status.meta;
    let mut value = json!({
        "job_id": meta.job_id.as_str(),
        "name": meta.name,
        "state": meta.state.as_str(),
        "command": meta.command,
        "cwd": meta.cwd,
        "pid": meta.pid,
        "executed_on": if meta.executed_on_host { "host" } else { "sandbox" },
        "sandbox_profile": meta.sandbox_profile(),
        "end_reason": meta.end_reason().map(JobEndReason::as_str),
        "stragglers_reaped": meta.stragglers_reaped,
        "log_truncated": meta.log_truncated,
        "launch_warnings": meta.launch_warnings,
        "started_at": meta.started_at.map(|ts| ts.to_string()),
        "ended_at": meta.ended_at.map(|ts| ts.to_string()),
        "runtime_secs": status.runtime_secs,
        "exit_code": meta.exit_code,
        "signal": meta.signal,
        "progress": meta.progress.as_ref().map(|progress| json!({
            "summary": progress.render(),
            "percent": progress.percent,
            "done": progress.done,
            "total": progress.total,
            "phase": progress.phase,
        })),
        "warnings": meta.warnings,
        "errors": meta.errors,
        "stdout_lines": status.stdout_lines,
        "stderr_lines": status.stderr_lines,
        "last_lines": status.last_lines,
        "stop_requested": meta.stop_requested,
        "detached": meta.detached,
        "launch_error": meta.launch_error,
        "log_dir": status.log_dir.display().to_string(),
    });
    // PL-100 WP 3.5: suspension and active runtime (suspended time never
    // counts as active time). Inserted separately to keep `json!` shallow.
    insert_fields(
        &mut value,
        [
            ("suspended", json!(meta.is_suspended())),
            // `applied`: harw's own freeze, job.resume thaws it; `intent`:
            // unresolved, job.resume refuses it; `null`: not suspended.
            ("suspend_phase", json!(meta.suspension_phase())),
            (
                "suspended_at",
                json!(meta.suspended_at.map(|ts| ts.to_string())),
            ),
            ("suspended_secs", json!(meta.suspended_secs_at(now))),
            ("active_secs", json!(meta.active_secs_at(now))),
        ],
    );
    value
}

/// Fügt `fields` in das JSON-Objekt `value` ein (ohne Indexzugriff).
fn insert_fields<const N: usize>(value: &mut Value, fields: [(&str, Value); N]) {
    if let Some(object) = value.as_object_mut() {
        for (key, field) in fields {
            object.insert(key.to_owned(), field);
        }
    }
}

/// Ergebnis von `job.suspend`/`job.resume`: der Status wie bei `job.status`
/// plus `transition`, `changed`, `frozen` (Kernel-Sicht, `null` ohne
/// Änderung) und die geprüfte `finding_id` (`null` ohne).
fn suspend_json(outcome: &SuspendOutcome, finding_id: Option<&str>) -> Value {
    let mut value = status_json(&outcome.status);
    insert_fields(
        &mut value,
        [
            ("transition", json!(outcome.transition.as_str())),
            ("changed", json!(outcome.transition.changed())),
            ("frozen", json!(outcome.frozen)),
            ("finding_id", json!(finding_id)),
        ],
    );
    value
}

/// Ergebnis von `job.stop`: der Status wie bei `job.status` plus
/// `signal_sent` (das tatsächlich gesendete Signal) und, wenn das nicht das
/// verlangte war (angehaltener Job, eingefroren mit KILL beendet), ein
/// `note`.
fn stop_json(status: &JobStatus, requested: JobSignal, sent: JobSignal) -> Value {
    let mut value = status_json(status);
    insert_fields(&mut value, [("signal_sent", json!(sent.name()))]);
    if sent != requested {
        insert_fields(&mut value, [("note", json!(SUSPENDED_STOP_NOTE))]);
    }
    value
}

/// Schlüssel in `by_state` von `job.list` für abgelöste Jobs, die noch
/// angehalten sind (eingefroren abgelöst bzw. aus einer früheren Sitzung).
const SUSPENDED_DETACHED: &str = "suspended_detached";

/// Standardansicht von `job.list`: Zahlen je Kategorie und Zustand, keine
/// Zeilen. `count` oben bleibt die Zahl der sichtbaren Prozess-Jobs. Ein
/// abgelöster, noch angehaltener Job zählt unter
/// [`SUSPENDED_DETACHED`], damit ein eingefrorener Job nie als bloß
/// `detached` verschwindet (B13).
fn list_summary_json(jobs: &[JobStatus], limit: usize, running: usize) -> Value {
    let mut by_state: BTreeMap<&str, u64> = BTreeMap::new();
    for status in jobs {
        let meta = &status.meta;
        let key = if meta.state == JobState::Detached && meta.is_suspended() {
            SUSPENDED_DETACHED
        } else {
            meta.state.as_str()
        };
        let count = by_state.entry(key).or_insert(0);
        *count = count.saturating_add(1);
    }
    json!({
        "view": "summary",
        "count": jobs.len(),
        "categories": {
            "process": {
                "count": jobs.len(),
                "by_state": by_state,
                "permits": { "limit": limit, "running": running },
            },
            "work": { "visible": false, "note": WORK_NOT_VISIBLE },
        },
        "note": "Pass kind=\"process\" for the rows; job.status shows one job.",
    })
}

/// Zeilenansicht `kind=process`: die letzten [`MAX_LIST_ENTRIES`] Jobs.
fn list_process_rows_json(jobs: &[JobStatus]) -> Value {
    let count = jobs.len();
    let skip = count.saturating_sub(MAX_LIST_ENTRIES);
    let entries: Vec<Value> = jobs.iter().skip(skip).map(list_entry_json).collect();
    json!({
        "view": "rows",
        "kind": "process",
        "count": count,
        "truncated": skip > 0,
        "jobs": entries,
    })
}

/// Zeilenansicht `kind=work`: leer, das Werkzeug sieht keine Arbeitseinträge.
fn list_work_rows_json() -> Value {
    json!({
        "view": "rows",
        "kind": "work",
        "count": 0,
        "truncated": false,
        "jobs": [],
        "note": WORK_NOT_VISIBLE,
    })
}

fn list_entry_json(status: &JobStatus) -> Value {
    let meta = &status.meta;
    json!({
        "kind": "process",
        "job_id": meta.job_id.as_str(),
        "name": meta.name,
        "state": meta.state.as_str(),
        "suspended": meta.is_suspended(),
        "owner": meta.owner.session,
        "sandbox_profile": meta.sandbox_profile(),
        "end_reason": meta.end_reason().map(JobEndReason::as_str),
        "runtime_secs": status.runtime_secs,
        "exit_code": meta.exit_code,
        "progress": meta.progress.as_ref().map(crate::ProgressSnapshot::render),
        "errors": meta.errors,
    })
}

fn slice_json(slice: &LogSlice) -> Value {
    json!({
        "total_lines": slice.total_lines,
        "matched_lines": slice.matched_lines,
        "truncated": slice.truncated,
        "lines": slice
            .lines
            .iter()
            .map(|(number, text)| format!("{number}: {text}"))
            .collect::<Vec<_>>(),
    })
}

fn job_error(tool: &str, err: &JobError) -> ToolOutput {
    ToolOutput::error(format!("{tool}: {err}"))
}

// ── Ausführung ────────────────────────────────────────────────────────────────

struct JobToolExecutor {
    kind: Kind,
    shared: Arc<Shared>,
}

impl JobToolExecutor {
    async fn start(
        &self,
        context: &ToolExecutionContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolsError> {
        let args: StartArgs = parse_args(JOB_START_TOOL, call)?;
        let root = context.sandbox().workspace().canonical_root().to_path_buf();
        let composed = compose(&args, &root).map_err(|reason| invalid(JOB_START_TOOL, reason))?;

        if let Some(denied) = harw_tools::sandbox_guard::require_permission(
            context,
            Permission::ExecuteProcess,
            JOB_START_TOOL,
        ) {
            warn!("job.start denied: ExecuteProcess permission missing");
            return Ok(denied);
        }
        let manager = &self.shared.manager;
        if let Err(err) = manager.check_capacity() {
            return Ok(job_error(JOB_START_TOOL, &err));
        }

        // Der Startweg filtert auf dem Host die Umgebung (Allowlist plus
        // Namensfilter); Hinweise wie „ohne rlimits“ gehen mit in den Job.
        let launch = match self
            .shared
            .launcher
            .prepare_launch(context, &composed.shell, manager.config().cpu_budget_secs)
            .await
        {
            Ok(launch) => launch,
            Err(denied) => return Ok(denied),
        };

        let session = context.session_id();
        let owner = JobOwner::new(session.as_str(), self.shared.lineage.ancestors(session));
        let notify_every = manager
            .config()
            .effective_notify_every(args.notify_every_secs);
        let request = StartRequest {
            name: composed.name,
            command: composed.display,
            cwd: composed.cwd,
            env_keys: composed.env_keys,
            notify_every,
            owner,
        };
        // R18: Herkunft für die Verknüpfung Job ↔ Werkzeugzelle (TUI).
        let origin = JobOrigin {
            call_id: Some(call.id.as_str().to_owned()),
            tool: Some(call.name.as_str().to_owned()),
            owner_agent: None,
            kind: None,
        };
        match harw_command::with_work_observation(
            context.work_observer(),
            manager.start_launch_with_origin(request, launch, origin),
        )
        .await
        {
            Ok(status) => {
                info!(job_id = %status.meta.job_id, "job.start");
                let mut value = status_json(&status);
                value["notify_every_secs"] = json!(notify_every.as_secs());
                value["note"] = json!(
                    "Job runs in the background. You will receive progress/error/finish notes \
                     automatically, so do not poll; \
                     use job.status for a non-blocking snapshot, job.logs for output, \
                     job.stop to stop it."
                );
                Ok(ToolOutput::json(value))
            }
            Err(err) => Ok(job_error(JOB_START_TOOL, &err)),
        }
    }

    async fn logs(
        &self,
        context: &ToolExecutionContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolsError> {
        let args: LogsArgs = parse_args(JOB_LOGS_TOOL, call)?;
        let id = parse_job_id(JOB_LOGS_TOOL, &args.job_id)?;
        let streams: &[&str] = match args.stream.as_deref().map(str::trim) {
            None | Some("" | "both") => &[STDOUT_LOG, STDERR_LOG],
            Some("stdout") => &[STDOUT_LOG],
            Some("stderr") => &[STDERR_LOG],
            Some(other) => {
                return Err(invalid(
                    JOB_LOGS_TOOL,
                    format!("stream must be both, stdout or stderr, got `{other}`"),
                ));
            }
        };
        let caller = Caller::Agent(context.session_id().as_str());
        let dir = match self.shared.manager.log_dir(&id, caller) {
            Ok(dir) => dir,
            Err(err) => return Ok(job_error(JOB_LOGS_TOOL, &err)),
        };
        let tail = match (args.tail, args.since_line) {
            (None, None) => Some(DEFAULT_LOG_TAIL),
            (tail, _) => tail,
        };
        let query = LogQuery {
            tail,
            since_line: args.since_line,
            grep: args.grep.filter(|needle| !needle.is_empty()),
            max_lines: MAX_LOG_LINES,
            max_bytes: MAX_LOG_BYTES / streams.len(),
        };
        let mut value = json!({ "job_id": id.as_str() });
        for stream in streams {
            let path = dir.join(stream);
            let query = query.clone();
            let slice = tokio::task::spawn_blocking(move || read_log(&path, &query))
                .await
                .map_err(|err| ToolsError::ExecutionFailed(err.to_string()))?;
            let key = stream.trim_end_matches(".log");
            match slice {
                Ok(slice) => value[key] = slice_json(&slice),
                Err(err) => {
                    return Ok(ToolOutput::error(format!(
                        "{JOB_LOGS_TOOL}: reading {stream} failed: {err}"
                    )));
                }
            }
        }
        if let Ok(status) = self.shared.manager.status(&id, caller) {
            value["state"] = json!(status.meta.state.as_str());
        }
        Ok(ToolOutput::json(value))
    }

    async fn stop(
        &self,
        context: &ToolExecutionContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolsError> {
        let args: StopArgs = parse_args(JOB_STOP_TOOL, call)?;
        let id = parse_job_id(JOB_STOP_TOOL, &args.job_id)?;
        let signal = match args
            .signal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => JobSignal::Term,
            Some(raw) => JobSignal::parse(raw).ok_or_else(|| {
                invalid(
                    JOB_STOP_TOOL,
                    format!("signal must be TERM, INT, HUP or KILL, got `{raw}`"),
                )
            })?,
        };
        // Kein `ExecuteProcess`: `job.stop` startet nichts, es beendet nur
        // einen Job des Aufrufers bzw. seiner Nachfahren (Besitzprüfung im
        // Manager). So können Orchestratoren ohne Shell Jobs ihrer Worker
        // stoppen; im Plan-/Explore-Modus ist das Werkzeug nicht aktiv.
        let caller = Caller::Agent(context.session_id().as_str());
        // A suspended job is killed while frozen, never thawed (PL-100
        // WP 3.5): `signal_sent` reports the signal that actually went out.
        match self
            .shared
            .manager
            .stop_reporting_signal(&id, caller, signal)
            .await
        {
            Ok((status, sent)) => {
                info!(job_id = %id, signal = sent.name(), "job.stop");
                Ok(ToolOutput::json(stop_json(&status, signal, sent)))
            }
            Err(err) => Ok(job_error(JOB_STOP_TOOL, &err)),
        }
    }

    /// `job.suspend` bzw. `job.resume` (PL-100 WP 3.5).
    ///
    /// # Concurrency
    /// [`JobManager::suspend`] und [`JobManager::resume`] blockieren
    /// (`fsync` von `meta.json` und, beim Anhalten, des Job-Verzeichnisses;
    /// bis zu etwa 100 ms Warten auf die Sperre
    /// des Eindämmungsindex, nacheinander hinter anderen Aufrufen); sie
    /// laufen deshalb über `spawn_blocking` und halten keinen
    /// tokio-Worker an.
    ///
    /// # Errors
    /// [`ToolsError`] für ungültige Argumente oder eine nicht zu Ende
    /// gelaufene Hintergrundaufgabe.
    async fn suspend_or_resume(
        &self,
        context: &ToolExecutionContext,
        call: &ToolCall,
        resume: bool,
    ) -> Result<ToolOutput, ToolsError> {
        let tool = if resume {
            JOB_RESUME_TOOL
        } else {
            JOB_SUSPEND_TOOL
        };
        let args: SuspendArgs = parse_args(tool, call)?;
        let id = parse_job_id(tool, &args.job_id)?;
        let finding_id = parse_finding_id(tool, args.finding_id.as_deref())?;
        // Kein `ExecuteProcess`: wie `job.stop` wirkt es nur auf Jobs des
        // Aufrufers bzw. seiner Nachfahren (Besitzprüfung im Manager); die
        // Nachfrage regelt `ALWAYS_ASK_TOOLS` der Montage. Die `finding_id`
        // wird nur protokolliert und zurückgegeben, nie zur Zielwahl benutzt.
        let session = context.session_id().as_str().to_owned();
        let manager = Arc::clone(&self.shared.manager);
        let job = id.clone();
        let result = tokio::task::spawn_blocking(move || {
            let caller = Caller::Agent(&session);
            if resume {
                manager.resume(&job, caller)
            } else {
                manager.suspend(&job, caller)
            }
        })
        .await
        .map_err(|err| ToolsError::ExecutionFailed(err.to_string()))?;
        let finding = finding_id.as_deref().unwrap_or("-");
        match result {
            Ok(outcome) => {
                info!(
                    tool,
                    job_id = %id,
                    finding_id = finding,
                    transition = outcome.transition.as_str(),
                    "job suspend/resume"
                );
                Ok(ToolOutput::json(suspend_json(
                    &outcome,
                    finding_id.as_deref(),
                )))
            }
            Err(err) => {
                info!(
                    tool,
                    job_id = %id,
                    finding_id = finding,
                    error = %err,
                    "job suspend/resume refused"
                );
                Ok(job_error(tool, &err))
            }
        }
    }

    fn status(
        &self,
        context: &ToolExecutionContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolsError> {
        let args: JobIdArgs = parse_args(JOB_STATUS_TOOL, call)?;
        let id = parse_job_id(JOB_STATUS_TOOL, &args.job_id)?;
        let caller = Caller::Agent(context.session_id().as_str());
        Ok(match self.shared.manager.status(&id, caller) {
            Ok(status) => ToolOutput::json(status_json(&status)),
            Err(err) => job_error(JOB_STATUS_TOOL, &err),
        })
    }

    fn list(
        &self,
        context: &ToolExecutionContext,
        call: &ToolCall,
    ) -> Result<ToolOutput, ToolsError> {
        let args: ListArgs = parse_args(JOB_LIST_TOOL, call)?;
        let kind = parse_list_kind(args.kind.as_deref())?;
        let caller = Caller::Agent(context.session_id().as_str());
        Ok(ToolOutput::json(match kind {
            Some(ListKind::Work) => list_work_rows_json(),
            Some(ListKind::Process) => list_process_rows_json(&self.shared.manager.list(caller)),
            None => list_summary_json(
                &self.shared.manager.list(caller),
                self.shared.manager.max_running(),
                self.shared.manager.running_count(),
            ),
        }))
    }
}

impl ToolExecutor for JobToolExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            match self.kind {
                Kind::Start => self.start(context, call).await,
                Kind::Status => self.status(context, call),
                Kind::Logs => self.logs(context, call).await,
                Kind::Stop => self.stop(context, call).await,
                Kind::List => self.list(context, call),
                Kind::Suspend => self.suspend_or_resume(context, call, false).await,
                Kind::Resume => self.suspend_or_resume(context, call, true).await,
            }
        })
    }
}

// Die sieben Job-Werkzeuge. Alle teilen den Zustand [`Shared`] (Verwaltung,
// Launcher, Elternkette); nur die drei lesenden sind parallelsicher
// (`JOB_READ_TOOLS`), `job.start`, `job.stop`, `job.suspend` und
// `job.resume` nie.
harw_tools::tool_provider! {
    impl for JobToolProvider as provider,
    parallel_safe: [JOB_STATUS_TOOL, JOB_LOGS_TOOL, JOB_LIST_TOOL] {
        JOB_START_TOOL => {
            spec: job_start_spec(),
            executor: JobToolExecutor { kind: Kind::Start, shared: Arc::clone(&provider.shared) },
        },
        JOB_STATUS_TOOL => {
            spec: job_status_spec(),
            executor: JobToolExecutor { kind: Kind::Status, shared: Arc::clone(&provider.shared) },
        },
        JOB_LOGS_TOOL => {
            spec: job_logs_spec(),
            executor: JobToolExecutor { kind: Kind::Logs, shared: Arc::clone(&provider.shared) },
        },
        JOB_STOP_TOOL => {
            spec: job_stop_spec(),
            executor: JobToolExecutor { kind: Kind::Stop, shared: Arc::clone(&provider.shared) },
        },
        JOB_LIST_TOOL => {
            spec: job_list_spec(),
            executor: JobToolExecutor { kind: Kind::List, shared: Arc::clone(&provider.shared) },
        },
        JOB_SUSPEND_TOOL => {
            spec: job_suspend_spec(),
            executor: JobToolExecutor { kind: Kind::Suspend, shared: Arc::clone(&provider.shared) },
        },
        JOB_RESUME_TOOL => {
            spec: job_resume_spec(),
            executor: JobToolExecutor { kind: Kind::Resume, shared: Arc::clone(&provider.shared) },
        },
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod list_view_tests {
    //! Zusammenfassung/Zeilen von `job.list` und die neuen Statusfelder,
    //! gebaut aus `meta.json`-Fixtures (ohne laufende Prozesse).

    use super::*;
    use crate::model::JobMeta;
    use crate::test_support::{TestError, TestResult, ctx};

    /// v2-`meta.json` mit Pflichtfeldern; `extra` überschreibt Felder.
    fn status_of(id: &str, state: &str, extra: Value) -> TestResult<JobStatus> {
        let mut meta = json!({
            "version": 2,
            "job_id": id,
            "name": "fixture",
            "command": "true",
            "state": state,
            "harw_instance": "harw-test",
            "owner": {"session": "agent-x"},
            "created_at": "2026-01-01T00:00:00Z",
            "notify_every_secs": 60,
        });
        if let (Some(target), Value::Object(fields)) = (meta.as_object_mut(), extra) {
            for (key, value) in fields {
                target.insert(key, value);
            }
        }
        let meta: JobMeta = serde_json::from_value(meta).map_err(ctx("parse meta fixture"))?;
        Ok(JobStatus {
            meta,
            runtime_secs: None,
            stdout_lines: 0,
            stderr_lines: 0,
            last_lines: Vec::new(),
            log_dir: PathBuf::new(),
        })
    }

    #[test]
    fn test_list_summary_counts_per_state() -> TestResult {
        let jobs = vec![
            status_of("job-a", "running", json!({}))?,
            status_of("job-b", "running", json!({}))?,
            status_of("job-c", "failed", json!({"exit_code": 1}))?,
        ];
        let value = list_summary_json(&jobs, 4, 2);
        assert_eq!(
            value["categories"]["process"]["permits"],
            json!({"limit": 4, "running": 2})
        );
        assert_eq!(value["view"], json!("summary"));
        assert_eq!(value["count"], json!(3));
        assert_eq!(value["categories"]["process"]["count"], json!(3));
        assert_eq!(
            value["categories"]["process"]["by_state"],
            json!({"failed": 1, "running": 2})
        );
        assert!(value.get("jobs").is_none(), "{value}");
        assert_eq!(value["categories"]["work"]["visible"], json!(false));
        assert_eq!(value["categories"]["work"]["note"], json!(WORK_NOT_VISIBLE));
        Ok(())
    }

    #[test]
    fn test_list_rows_process_carry_owner_profile_end_reason() -> TestResult {
        let jobs = vec![
            status_of(
                "job-host",
                "succeeded",
                json!({"executed_on_host": true, "exit_code": 0}),
            )?,
            status_of(
                "job-bwrap",
                "stopped",
                json!({"signal": 15, "stop_requested": true}),
            )?,
        ];
        let value = list_process_rows_json(&jobs);
        assert_eq!(value["view"], json!("rows"));
        assert_eq!(value["kind"], json!("process"));
        assert_eq!(value["count"], json!(2));
        assert_eq!(value["truncated"], json!(false));
        let rows = value["jobs"]
            .as_array()
            .ok_or(TestError::Missing("jobs array"))?;
        assert_eq!(rows.len(), 2);
        let expected = [
            ("job-host", "host", "exited"),
            ("job-bwrap", "bwrap", "stopped"),
        ];
        for (row, (id, profile, reason)) in rows.iter().zip(expected) {
            assert_eq!(row["job_id"], json!(id));
            assert_eq!(row["kind"], json!("process"));
            assert_eq!(row["owner"], json!("agent-x"));
            assert_eq!(row["sandbox_profile"], json!(profile));
            assert_eq!(row["end_reason"], json!(reason));
        }
        Ok(())
    }

    #[test]
    fn test_list_kind_parsing() -> TestResult {
        assert_eq!(parse_list_kind(None).map_err(ctx("none"))?, None);
        assert_eq!(parse_list_kind(Some("")).map_err(ctx("empty"))?, None);
        assert_eq!(parse_list_kind(Some("  ")).map_err(ctx("blank"))?, None);
        assert_eq!(
            parse_list_kind(Some("process")).map_err(ctx("process"))?,
            Some(ListKind::Process)
        );
        assert_eq!(
            parse_list_kind(Some(" work ")).map_err(ctx("work"))?,
            Some(ListKind::Work)
        );
        match parse_list_kind(Some("all")) {
            Err(ToolsError::InvalidArguments { name, reason }) => {
                assert_eq!(name, JOB_LIST_TOOL);
                assert!(reason.contains("`all`"), "{reason}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected InvalidArguments, got {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn test_list_work_rows_are_empty_with_note() -> TestResult {
        let value = list_work_rows_json();
        assert_eq!(value["view"], json!("rows"));
        assert_eq!(value["kind"], json!("work"));
        assert_eq!(value["count"], json!(0));
        assert_eq!(value["truncated"], json!(false));
        assert_eq!(value["jobs"], json!([]));
        assert_eq!(value["note"], json!(WORK_NOT_VISIBLE));
        Ok(())
    }

    #[test]
    fn test_status_json_reports_profile_end_reason_reaped_truncated_warnings() -> TestResult {
        let status = status_of(
            "job-status",
            "failed",
            json!({
                "executed_on_host": true,
                "signal": 9,
                "stragglers_reaped": true,
                "log_truncated": true,
                "launch_warnings": ["x"],
            }),
        )?;
        let value = status_json(&status);
        assert_eq!(value["executed_on"], json!("host"));
        assert_eq!(value["sandbox_profile"], json!("host"));
        assert_eq!(value["end_reason"], json!("signal"));
        assert_eq!(value["stragglers_reaped"], json!(true));
        assert_eq!(value["log_truncated"], json!(true));
        assert_eq!(value["launch_warnings"], json!(["x"]));

        // Altes `meta.json` ohne die neuen Felder: Vorgaben, laufender Job
        // hat keinen Endgrund.
        let old = status_json(&status_of("job-old", "running", json!({}))?);
        assert_eq!(old["sandbox_profile"], json!("bwrap"));
        assert_eq!(old["end_reason"], Value::Null);
        assert_eq!(old["stragglers_reaped"], json!(false));
        assert_eq!(old["log_truncated"], json!(false));
        assert_eq!(old["launch_warnings"], json!([]));
        Ok(())
    }

    /// PL-100 WP 3.5: a suspended job shows its state, the open suspension
    /// and the active runtime without suspended time in `job.status`, and
    /// counts as `suspended` in `job.list`.
    #[test]
    fn test_suspended_job_renders_in_status_and_list() -> TestResult {
        let status = status_of(
            "job-frozen",
            "suspended",
            json!({
                "started_at": "2026-01-01T00:00:00Z",
                "suspended_at": "2026-01-01T00:00:10Z",
                "suspended_secs": 5,
            }),
        )?;
        let now: Timestamp = "2026-01-01T00:01:10Z".parse().map_err(ctx("now"))?;
        let value = status_json_at(&status, now);
        assert_eq!(value.get("state"), Some(&json!("suspended")));
        assert_eq!(value.get("suspended"), Some(&json!(true)));
        assert_eq!(
            value.get("suspended_at"),
            Some(&json!("2026-01-01T00:00:10Z"))
        );
        // 5 s of an earlier suspension plus 60 s of the open one.
        assert_eq!(value.get("suspended_secs"), Some(&json!(65)));
        assert_eq!(value.get("active_secs"), Some(&json!(5)));
        assert_eq!(value.get("end_reason"), Some(&Value::Null));
        // Review thread 4505015304: a record without a phase is an
        // unresolved intent (fail closed); a recorded effect is `applied`.
        assert_eq!(value.get("suspend_phase"), Some(&json!("intent")));
        let applied = status_of(
            "job-frozen-applied",
            "suspended",
            json!({
                "suspended_at": "2026-01-01T00:00:10Z",
                "suspend_phase": "applied",
            }),
        )?;
        assert_eq!(
            status_json_at(&applied, now).get("suspend_phase"),
            Some(&json!("applied"))
        );

        // A job that was detached (or loaded after a restart) while
        // suspended stays visible as suspended in both list views (B13).
        let detached = status_of(
            "job-frozen-detached",
            "detached",
            json!({"suspended_at": "2026-01-01T00:00:10Z", "detached": true}),
        )?;
        let jobs = vec![
            status.clone(),
            status_of("job-run", "running", json!({}))?,
            detached.clone(),
            status_of("job-away", "detached", json!({"detached": true}))?,
        ];
        let summary = list_summary_json(&jobs, 4, 2);
        assert_eq!(
            summary.pointer("/categories/process/by_state"),
            Some(&json!({
                "detached": 1,
                "running": 1,
                "suspended": 1,
                "suspended_detached": 1,
            }))
        );
        assert_eq!(
            summary.pointer("/categories/process/count"),
            Some(&json!(4))
        );
        let rows = list_process_rows_json(&[status, detached]);
        assert_eq!(rows.pointer("/jobs/0/state"), Some(&json!("suspended")));
        assert_eq!(rows.pointer("/jobs/0/suspended"), Some(&json!(true)));
        assert_eq!(rows.pointer("/jobs/1/state"), Some(&json!("detached")));
        assert_eq!(rows.pointer("/jobs/1/suspended"), Some(&json!(true)));
        let plain_rows = list_process_rows_json(&[status_of("job-run", "running", json!({}))?]);
        assert_eq!(plain_rows.pointer("/jobs/0/suspended"), Some(&json!(false)));

        // A job that was never suspended: nothing suspended, all time active.
        let plain = status_json_at(
            &status_of(
                "job-plain",
                "running",
                json!({"started_at": "2026-01-01T00:00:00Z"}),
            )?,
            now,
        );
        assert_eq!(plain.get("suspended"), Some(&json!(false)));
        assert_eq!(plain.get("suspend_phase"), Some(&Value::Null));
        assert_eq!(plain.get("suspended_at"), Some(&Value::Null));
        assert_eq!(plain.get("suspended_secs"), Some(&json!(0)));
        assert_eq!(plain.get("active_secs"), Some(&json!(70)));
        Ok(())
    }

    /// `finding_id` is a strict UUIDv4; it comes back in lower case, and an
    /// invalid value is never echoed (not even in the error).
    #[test]
    fn test_finding_id_must_be_a_uuid_v4() -> TestResult {
        let valid = "3f2b8c1e-9d4a-4c2b-8e7f-1a2b3c4d5e6f";
        assert_eq!(
            parse_finding_id(JOB_SUSPEND_TOOL, Some(valid)).map_err(ctx("valid"))?,
            Some(valid.to_owned())
        );
        assert_eq!(
            parse_finding_id(
                JOB_RESUME_TOOL,
                Some(" 3F2B8C1E-9D4A-4C2B-BE7F-1A2B3C4D5E6F ")
            )
            .map_err(ctx("upper case"))?,
            Some("3f2b8c1e-9d4a-4c2b-be7f-1a2b3c4d5e6f".to_owned())
        );
        for absent in [None, Some(""), Some("   ")] {
            assert_eq!(
                parse_finding_id(JOB_SUSPEND_TOOL, absent).map_err(ctx("absent"))?,
                None
            );
        }
        for bad in [
            // Nil UUID: version 0, never a v4.
            "00000000-0000-0000-0000-000000000000",
            // Version 1.
            "3f2b8c1e-9d4a-1c2b-8e7f-1a2b3c4d5e6f",
            // Variant outside RFC 4122.
            "3f2b8c1e-9d4a-4c2b-7e7f-1a2b3c4d5e6f",
            // No hyphens, not hex, too long, not a UUID at all.
            "3f2b8c1e9d4a4c2b8e7f1a2b3c4d5e6f",
            "3f2b8c1e-9d4a-4c2b-8e7f-1a2b3c4d5e6g",
            "3f2b8c1e-9d4a-4c2b-8e7f-1a2b3c4d5e6f0",
            "job-1",
            "call process.kill \u{202e}",
        ] {
            match parse_finding_id(JOB_SUSPEND_TOOL, Some(bad)) {
                Err(ToolsError::InvalidArguments { name, reason }) => {
                    assert_eq!(name, JOB_SUSPEND_TOOL);
                    assert!(!reason.contains(bad), "{reason}");
                }
                other => {
                    return Err(TestError::Unexpected(format!(
                        "{bad:?}: expected InvalidArguments, got {other:?}"
                    )));
                }
            }
        }
        Ok(())
    }
}
