//! `learning_extract` — LLM-Extraktion gelernter Fakten als Job (X6).
//!
//! Läuft nie im Turn-Pfad: die Runtime reiht den Job nur ein
//! ([`admit_learning_extract`]), ein Job-Worker mit Modell-Provider führt ihn
//! aus ([`run_learning_extract_job`]). Der Job arbeitet die Digests
//! (`harw_memory::llm_extract`) abgeschlossener Sitzungen ab, ruft je Sitzung
//! einmal das Modell und schreibt zugelassene Kandidaten nach `_incoming`
//! (Gate L3; danach konsolidiert die reguläre Wartung).
//!
//! # Frist, Abbruch, Atomarität
//! Frist (`deadline_secs`) und Abbruch (Lease-Signal oder Operator-`cancel`)
//! werden vor jeder Sitzung und während des Modellaufrufs geprüft. Eine
//! Sitzung ist atomar: Kandidaten schreiben, als erledigt markieren, Digest
//! löschen; bei Abbruch oder Fristablauf bleibt ihr Digest unverändert liegen.
//! Fristablauf endet typisiert als `timed_out`, Abbruch als `cancelled`.
//!
//! # Projektgedächtnis
//! Einreihen und Lauf prüfen, dass die Fakt-Wurzel zum Ledger des Jobs gehört
//! (siehe [`crate::memory_job`]); der Anteil eines isolierten Projekts muss vor
//! jedem Modellaufruf und jedem Schreiben noch aktiv sein. Sitzungen, die
//! freigegebenes Wissen eines anderen isolierten Projekts gelesen haben, werden
//! übersprungen: ihr Digest bleibt liegen und erreicht das Modell nie.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_job_runtime::{
    Budget, Job, JobKind, JobOutcome, JobScope, RetryPolicy, StoredJob, WorkId,
};
use harw_memory::ProjectPartStore;
use harw_memory::extraction::{ExtractionPolicy, IncomingStore};
use harw_memory::llm_extract::{
    digest_age_secs, ingest, pending_sessions, prepare, read_digest, remove_digest,
};
use harw_session_store::JobStore;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::memory_job::{
    JobMemoryError, MaintenanceFailure, hide_part, parts_root_of, require_active_ledger,
    require_own_ledger, store_says_cancelled,
};

/// [`JobKind::Custom`]-Name der Extraktionsjobs.
pub const LEARNING_EXTRACT_JOB_KIND: &str = "learning_extract";
/// Version der Payload.
pub const LEARNING_EXTRACT_SCHEMA_VERSION: u32 = 1;
/// Digests älter als dies (Sekunden) werden ohne Extraktion verworfen.
pub const STALE_DIGEST_SECS: u64 = 7 * 24 * 3600;
const POLL: Duration = Duration::from_millis(150);

/// Modellaufruf der Extraktion (vom Worker bereitgestellt).
pub trait ExtractionModel: Send + Sync {
    /// Liefert die Textantwort auf `system`/`user` oder einen Fehlertext.
    fn complete<'a>(
        &'a self,
        system: &'a str,
        user: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
}

/// Payload eines `learning_extract`-Jobs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LearningExtractSpec {
    /// Siehe [`LEARNING_EXTRACT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Absolute Projekt-Fakt-Wurzel (`…/.harw/memories`).
    pub memories_root: PathBuf,
    /// Frist der Ausführung in Sekunden.
    pub deadline_secs: u64,
    /// Höchstzahl Sitzungen je Lauf.
    pub max_sessions: usize,
    /// Mindest-Ruhezeit eines Digests, bevor die Sitzung als beendet gilt.
    pub idle_min_secs: u64,
}

impl LearningExtractSpec {
    /// Spezifikation mit den Standardgrenzen der Extraktion.
    #[must_use]
    pub fn new(memories_root: PathBuf, deadline_secs: u64) -> Self {
        let policy = ExtractionPolicy::default();
        Self {
            schema_version: LEARNING_EXTRACT_SCHEMA_VERSION,
            memories_root,
            deadline_secs,
            max_sessions: policy.max_sessions_per_run,
            idle_min_secs: policy.idle_min_secs,
        }
    }
}

/// `true` für `JobKind::Custom("learning_extract")`.
#[must_use]
pub fn is_learning_extract_kind(kind: &JobKind) -> bool {
    matches!(kind, JobKind::Custom(name) if name == LEARNING_EXTRACT_JOB_KIND)
}

/// Legt einen `Ready`-Job an und gibt seine Id sofort zurück (führt nichts aus).
///
/// # Errors
/// Beschreibung bei ungültiger Payload (Frist 0, relativer Pfad), wenn die
/// Fakt-Wurzel nicht zu diesem Ledger gehört oder der Store den Job ablehnt.
pub fn admit_learning_extract(
    jobs: &JobStore,
    scope: JobScope,
    spec: &LearningExtractSpec,
) -> Result<WorkId, String> {
    if spec.deadline_secs == 0 {
        return Err("deadline_secs muss größer als 0 sein".to_owned());
    }
    if !spec.memories_root.is_absolute() {
        return Err("memories_root muss ein absoluter Pfad sein".to_owned());
    }
    require_own_ledger(Some(&spec.memories_root), jobs).map_err(|error| error.to_string())?;
    let now = Timestamp::now();
    let wall = SignedDuration::from_secs(i64::try_from(spec.deadline_secs).unwrap_or(i64::MAX));
    let mut job = Job::new(
        WorkId::new(),
        JobKind::Custom(LEARNING_EXTRACT_JOB_KIND.to_owned()),
        Budget {
            max_tokens: None,
            max_wall: Some(wall),
            max_tool_calls: None,
        },
        RetryPolicy {
            max_attempts: 1,
            base_delay: SignedDuration::from_secs(30),
            factor: 2.0,
            max_delay: SignedDuration::from_secs(300),
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now).map_err(|error| error.to_string())?;
    let input = serde_json::to_value(spec).map_err(|error| error.to_string())?;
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

/// Stopp-Gründe zwischen den Schritten.
enum Stop {
    Cancelled,
    TimedOut,
    /// Der Job darf mit diesem Projektgedächtnis nicht (mehr) arbeiten.
    Refused(JobMemoryError),
}

struct Gate<'a, F> {
    started: Instant,
    limit: Duration,
    store: &'a JobStore,
    work_id: &'a WorkId,
    signal: std::pin::Pin<&'a mut F>,
    signalled: bool,
}

impl<F: Future<Output = ()>> Gate<'_, F> {
    fn poll_signal(&mut self) {
        if !self.signalled {
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            if self.signal.as_mut().poll(&mut cx).is_ready() {
                self.signalled = true;
            }
        }
    }

    fn check(&mut self) -> Result<(), Stop> {
        self.poll_signal();
        if self.signalled || store_says_cancelled(self.store, self.work_id) {
            return Err(Stop::Cancelled);
        }
        if self.started.elapsed() >= self.limit {
            return Err(Stop::TimedOut);
        }
        Ok(())
    }

    fn remaining(&self) -> Duration {
        self.limit.saturating_sub(self.started.elapsed())
    }
}

/// Prüft, dass die Fakt-Wurzel zum Ledger gehört und dessen Anteil aktiv ist.
fn check_memory(spec: &LearningExtractSpec, jobs: &JobStore) -> Result<(), Stop> {
    require_own_ledger(Some(&spec.memories_root), jobs)
        .and_then(|()| require_active_ledger(jobs))
        .map_err(Stop::Refused)
}

/// Ob `session` als Leserin eines Anteils verzeichnet ist.
fn read_released_memory(session: &str, jobs: &JobStore) -> Result<bool, Stop> {
    let records = parts_root_of(jobs)
        .and_then(|root| {
            ProjectPartStore::new(root)
                .list()
                .map_err(|_| JobMemoryError::Unavailable)
        })
        .map_err(Stop::Refused)?;
    Ok(records
        .iter()
        .flat_map(|record| record.readers())
        .any(|reader| reader.session() == session))
}

/// Führt einen `learning_extract`-Job aus (asynchron, abbrechbar, fristgebunden).
///
/// # Returns
/// `Succeeded` mit Zählern, `Cancelled`, `Failed` mit `timed_out: …` oder
/// `Failed` (ungültige Payload oder nicht nutzbares Projektgedächtnis).
pub async fn run_learning_extract_job<F>(
    spec: LearningExtractSpec,
    work_id: WorkId,
    store: Arc<JobStore>,
    cancel_signal: F,
    model: Arc<dyn ExtractionModel>,
) -> JobOutcome
where
    F: Future<Output = ()> + Send,
{
    if spec.schema_version != LEARNING_EXTRACT_SCHEMA_VERSION {
        return JobOutcome::Failed {
            reason: format!("unbekannte Payload-Version {}", spec.schema_version),
        };
    }
    if !spec.memories_root.is_absolute() || spec.deadline_secs == 0 {
        return JobOutcome::Failed {
            reason: "ungültige learning_extract-Payload".to_owned(),
        };
    }
    if store_says_cancelled(&store, &work_id) {
        return JobOutcome::Cancelled {
            reason: "cancelled before the extraction started".to_owned(),
        };
    }
    tokio::pin!(cancel_signal);
    let mut gate = Gate {
        started: Instant::now(),
        limit: Duration::from_secs(spec.deadline_secs),
        store: &store,
        work_id: &work_id,
        signal: cancel_signal,
        signalled: false,
    };
    match extract_sessions(&spec, &mut gate, model.as_ref()).await {
        Ok(result) => JobOutcome::Succeeded { result },
        Err(Stop::Cancelled) => JobOutcome::Cancelled {
            reason: "learning extraction cancelled".to_owned(),
        },
        Err(Stop::TimedOut) => MaintenanceFailure::TimedOut(
            "the learning extraction did not finish in time".to_owned(),
        )
        .into_outcome(),
        Err(Stop::Refused(error)) => JobOutcome::Failed {
            reason: error.to_string(),
        },
    }
}

async fn extract_sessions<F: Future<Output = ()>>(
    spec: &LearningExtractSpec,
    gate: &mut Gate<'_, F>,
    model: &dyn ExtractionModel,
) -> Result<serde_json::Value, Stop> {
    // Vor dem Öffnen: der Store legt Verzeichnisse an.
    check_memory(spec, gate.store)?;
    let policy = ExtractionPolicy::default();
    let incoming = match IncomingStore::open(&spec.memories_root) {
        Ok(incoming) => incoming,
        Err(error) => {
            let error = hide_part(&spec.memories_root, error.to_string());
            tracing::warn!(%error, "learning_extract.incoming_open_failed");
            return Ok(serde_json::json!({"extracted": 0, "error": "incoming store"}));
        }
    };
    let (mut extracted, mut written, mut skipped, mut failed) = (0usize, 0usize, 0usize, 0usize);
    for session in pending_sessions(&spec.memories_root) {
        gate.check()?;
        if extracted + failed >= spec.max_sessions {
            break;
        }
        let Some(age) = digest_age_secs(&spec.memories_root, &session) else {
            continue;
        };
        if age > STALE_DIGEST_SECS || incoming.is_session_done(&session) {
            remove_digest(&spec.memories_root, &session);
            skipped += 1;
            continue;
        }
        if age < spec.idle_min_secs {
            skipped += 1;
            continue;
        }
        if read_released_memory(&session, gate.store)? {
            skipped += 1;
            continue;
        }
        let entries = read_digest(&spec.memories_root, &session);
        let Some(prompt) = prepare(&entries, &policy) else {
            remove_digest(&spec.memories_root, &session);
            skipped += 1;
            continue;
        };
        gate.check()?;
        check_memory(spec, gate.store)?;
        let call = model.complete(&prompt.system, &prompt.user);
        tokio::pin!(call);
        let remaining = gate.remaining();
        let response = loop {
            tokio::select! {
                response = &mut call => break response,
                () = tokio::time::sleep(POLL) => gate.check()?,
                () = tokio::time::sleep(remaining) => return Err(Stop::TimedOut),
            }
        };
        match response {
            Ok(text) => {
                // Während des Aufrufs kann der Anteil gelöscht oder die Sitzung
                // zur Leserin geworden sein.
                check_memory(spec, gate.store)?;
                if read_released_memory(&session, gate.store)? {
                    skipped += 1;
                    continue;
                }
                match ingest(
                    &incoming,
                    &session,
                    &text,
                    &policy,
                    time::OffsetDateTime::now_utc(),
                ) {
                    Ok(report) => {
                        extracted += 1;
                        written += report.written;
                        remove_digest(&spec.memories_root, &session);
                    }
                    Err(error) => {
                        failed += 1;
                        let error = hide_part(&spec.memories_root, error.to_string());
                        tracing::warn!(%error, "learning_extract.ingest_failed");
                    }
                }
            }
            Err(error) => {
                failed += 1;
                tracing::warn!(%error, "learning_extract.model_failed");
            }
        }
    }
    Ok(serde_json::json!({
        "extracted": extracted,
        "candidates_written": written,
        "skipped": skipped,
        "failed": failed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_memory::extraction::EntryRole;
    use harw_memory::llm_extract::DigestWriter;

    struct Canned(&'static str);
    impl ExtractionModel for Canned {
        fn complete<'a>(
            &'a self,
            _system: &'a str,
            _user: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
            let text = self.0.to_owned();
            Box::pin(async move { Ok(text) })
        }
    }

    fn spec_for(root: &std::path::Path) -> LearningExtractSpec {
        let mut spec = LearningExtractSpec::new(root.to_path_buf(), 30);
        spec.idle_min_secs = 0;
        spec
    }

    fn tmp(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("harw-learning-job-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn spec_roundtrips_and_rejects_unknown_fields() {
        let spec = LearningExtractSpec::new(PathBuf::from("/tmp/x"), 60);
        let json = serde_json::to_value(&spec).unwrap_or_default();
        assert_eq!(
            serde_json::from_value::<LearningExtractSpec>(json.clone()).ok(),
            Some(spec)
        );
        let mut bad = json;
        bad["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<LearningExtractSpec>(bad).is_err());
        assert!(is_learning_extract_kind(&JobKind::Custom(
            LEARNING_EXTRACT_JOB_KIND.to_owned()
        )));
    }

    #[test]
    fn a_session_digest_becomes_a_gated_candidate_and_is_deleted() {
        let root = tmp("flow");
        DigestWriter::new(&root).append(
            "s-1",
            EntryRole::User,
            "Nutze immer nextest statt cargo test",
        );
        let response = r#"{"facts":[{"name":"prefer-nextest","description":"Tests mit nextest","type":"preference","body":"x","confidence":0.7,"sources":["session:s-1"]}]}"#;
        let spec = spec_for(&root);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build();
        let Ok(runtime) = runtime else { return };
        let temp_jobs =
            std::env::temp_dir().join(format!("harw-learning-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_jobs);
        let store = JobStore::new(&temp_jobs);
        let store = Arc::new(store);
        let outcome = runtime.block_on(run_learning_extract_job(
            spec,
            WorkId::new(),
            Arc::clone(&store),
            std::future::pending::<()>(),
            Arc::new(Canned(response)),
        ));
        let JobOutcome::Succeeded { result } = outcome else {
            panic!("expected success, got {outcome:?}");
        };
        assert_eq!(result["extracted"], 1);
        assert_eq!(result["candidates_written"], 1);
        assert!(
            read_digest(&root, "s-1").is_empty(),
            "digest removed after extraction"
        );
        let incoming = IncomingStore::open(&root).ok();
        assert_eq!(
            incoming.and_then(|i| i.list().ok()).map(|l| l.len()),
            Some(1)
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&temp_jobs);
    }

    #[test]
    fn cancel_signal_stops_before_touching_a_digest() {
        let root = tmp("cancel");
        DigestWriter::new(&root).append("s-1", EntryRole::User, "Nutze immer nextest");
        let spec = spec_for(&root);
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        else {
            return;
        };
        let temp_jobs =
            std::env::temp_dir().join(format!("harw-learning-jobs-c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_jobs);
        let store = JobStore::new(&temp_jobs);
        let outcome = runtime.block_on(run_learning_extract_job(
            spec,
            WorkId::new(),
            Arc::new(store),
            std::future::ready(()),
            Arc::new(Canned("{}")),
        ));
        assert!(
            matches!(outcome, JobOutcome::Cancelled { .. }),
            "{outcome:?}"
        );
        assert_eq!(read_digest(&root, "s-1").len(), 1, "digest untouched");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&temp_jobs);
    }

    // -- Projektgedächtnis --------------------------------------------------

    use crate::project_memory::fixture::{IsolatedProject, Reads};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_memory::{PartId, ProjectId};
    use std::sync::Mutex;

    /// Schreibt die Prompts mit und führt vor jeder Antwort `during` aus.
    struct Recording<F> {
        prompts: Mutex<Vec<String>>,
        during: F,
    }

    impl<F: Fn() + Send + Sync> Recording<F> {
        fn new(during: F) -> Arc<Self> {
            Arc::new(Self {
                prompts: Mutex::new(Vec::new()),
                during,
            })
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts
                .lock()
                .map(|prompts| prompts.clone())
                .unwrap_or_default()
        }
    }

    impl<F: Fn() + Send + Sync> ExtractionModel for Recording<F> {
        fn complete<'a>(
            &'a self,
            _system: &'a str,
            user: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
            if let Ok(mut prompts) = self.prompts.lock() {
                prompts.push(user.to_owned());
            }
            (self.during)();
            Box::pin(async {
                Ok(r#"{"facts":[{"name":"prefer-nextest","description":"Tests mit nextest","type":"preference","body":"x","confidence":0.7,"sources":["session:s-1"]}]}"#.to_owned())
            })
        }
    }

    fn run_with(
        root: &std::path::Path,
        jobs: JobStore,
        model: Arc<dyn ExtractionModel>,
    ) -> TestResult<JobOutcome> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(ctx("runtime"))?;
        Ok(runtime.block_on(run_learning_extract_job(
            spec_for(root),
            WorkId::new(),
            Arc::new(jobs),
            std::future::pending::<()>(),
            model,
        )))
    }

    /// Ein isoliertes Projekt mit angelegtem Anteil und dessen Fakt-Wurzel.
    fn part_with_memories() -> TestResult<(IsolatedProject, PathBuf, PathBuf)> {
        let project = IsolatedProject::new(Reads::default())?;
        project
            .parts()
            .create(&project.part()?, &project.project()?)
            .map_err(ctx("create part"))?;
        let part = project.layout()?.root;
        let memories = part.join("memories");
        Ok((project, part, memories))
    }

    #[test]
    fn a_foreign_ledger_is_refused_before_anything_is_created() -> TestResult {
        let (project, part, memories) = part_with_memories()?;
        let ordinary = project.home.join("memories");
        let profile = project.profile_dir();
        let refused = JobMemoryError::WrongLedger.to_string();
        let scope = || {
            JobScope::new(
                harw_types::TenantId::from_str("test-tenant"),
                harw_types::WorkspaceId::from_str("ws"),
                harw_types::ApprovalActor::Operator {
                    id: "tester".to_owned(),
                },
            )
        };
        for (ledger, root) in [(&profile, &memories), (&part, &ordinary)] {
            assert_eq!(
                admit_learning_extract(&JobStore::new(ledger), scope(), &spec_for(root)),
                Err(refused.clone())
            );
            let model = Recording::new(|| {});
            let outcome = run_with(root, JobStore::new(ledger), model.clone())?;
            assert_eq!(
                outcome,
                JobOutcome::Failed {
                    reason: refused.clone()
                }
            );
            assert!(model.prompts().is_empty());
            assert!(!root.exists(), "nothing is created");
        }
        Ok(())
    }

    #[test]
    fn a_reading_session_never_reaches_the_model_and_keeps_its_digest() -> TestResult {
        let (project, part, memories) = part_with_memories()?;
        let source = PartId::parse(&"a".repeat(64)).map_err(ctx("source part"))?;
        let owner = ProjectId::parse(&"b".repeat(32)).map_err(ctx("source project"))?;
        let parts = project.parts();
        parts
            .create(&source, &owner)
            .map_err(ctx("create source part"))?;
        parts
            .record_reader(&source, "s-reader", &project.project()?)
            .map_err(ctx("record reader"))?;
        let ordinary = project.home.join("memories");
        for (ledger, root) in [(&part, &memories), (&project.profile_dir(), &ordinary)] {
            let digests = DigestWriter::new(root);
            digests.append("s-1", EntryRole::User, "Nutze immer nextest");
            digests.append("s-reader", EntryRole::User, "Nutze immer das Geheimnis");
            let model = Recording::new(|| {});
            let outcome = run_with(root, JobStore::new(ledger), model.clone())?;
            let JobOutcome::Succeeded { result } = outcome else {
                return Err(TestError::Unexpected(format!("{outcome:?}")));
            };
            assert_eq!(result["extracted"], 1);
            assert_eq!(result["skipped"], 1);
            let prompts = model.prompts();
            assert_eq!(prompts.len(), 1);
            assert!(!prompts[0].contains("Geheimnis"));
            assert_eq!(read_digest(root, "s-reader").len(), 1);
        }
        Ok(())
    }

    #[test]
    fn a_part_deleted_during_the_model_call_gets_no_candidate() -> TestResult {
        let (project, part, memories) = part_with_memories()?;
        DigestWriter::new(&memories).append("s-1", EntryRole::User, "Nutze immer nextest");
        let (parts, id, owner) = (project.parts(), project.part()?, project.project()?);
        let model = Recording::new(move || {
            let _ = parts.begin_delete(&id, &owner);
        });
        let outcome = run_with(&memories, JobStore::new(&part), model.clone())?;
        assert_eq!(
            outcome,
            JobOutcome::Failed {
                reason: JobMemoryError::Unavailable.to_string()
            }
        );
        assert_eq!(model.prompts().len(), 1);
        assert_eq!(read_digest(&memories, "s-1").len(), 1, "digest kept");
        let candidates = IncomingStore::open(&memories)
            .and_then(|incoming| incoming.list())
            .map_err(ctx("list candidates"))?;
        assert!(candidates.is_empty());
        Ok(())
    }
}
