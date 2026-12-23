//! Optional live overlap with an independently commissioned EOP owner and
//! worker. This directory synchronizes the two test fixtures only. Neither
//! production endpoint reads it, and no authority or transport travels here.
use std::{
    fs::File,
    io::Read as _,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use harw_fsutil::{AtomicWriteOptions, OpenMode};
use harw_job_runtime::{JobOutcome, JobState, StoredJob};
use harw_job_store::RecordStore;
use harw_protocol::internal_probe::runtime::WorkerOperation;
use harw_session_store::JobStore;
use harw_types::{ContentDigest, SessionId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::TestResult;

const WINDOW: &str = "HARW_TEST_EOP_WINDOW";

#[derive(Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Held {
    trial: ContentDigest,
    work_id: WorkId,
    attempt: u32,
    epoch: u64,
    lease: ContentDigest,
    nonce: ContentDigest,
}

pub(super) struct Window {
    root: PathBuf,
    jobs: JobStore,
    records: RecordStore<()>,
    held: Held,
    slot: String,
    operation: ContentDigest,
    prior: Option<(WorkId, u64)>,
    released: Option<(Instant, Timestamp)>,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> TestResult<T> {
    let file = harw_fsutil::open_nofollow(path, OpenMode::read_only())?;
    harw_fsutil::ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.len() > 4096 || meta.nlink() != 1 {
        return Err("invalid private EOP control record".into());
    }
    let mut bytes = vec![];
    file.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err("changed private EOP control record".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn publish(root: &Path, name: &str, data: Value) -> TestResult {
    let path = root.join(name);
    if path.try_exists()? {
        return Err("EOP cutover marker already exists".into());
    }
    harw_fsutil::write_atomic(
        &path,
        &serde_json::to_vec(&data)?,
        AtomicWriteOptions::private(),
    )?;
    Ok(())
}

/// Accepts only a fresh private directory. It blocks, so it runs off the runtime.
fn check_fresh(root: &Path) -> TestResult {
    let dir = File::from(harw_fsutil::open_dir_nofollow(root)?);
    harw_fsutil::ensure_owned_directory(&dir)?;
    if root.canonicalize()? != root
        || dir.metadata()?.mode() & 0o077 != 0
        || root.file_name() != Some(std::ffi::OsStr::new("cutover"))
        || root.read_dir()?.count() != 1
        || read::<Value>(&root.join("arm.json"))?
            != json!({"version":1,"purpose":"signed-client-with-internal"})
    {
        return Err("expected a fresh disposable EOP owner cutover directory".into());
    }
    Ok(())
}

impl Window {
    pub(super) async fn open() -> TestResult<Option<Self>> {
        let Some(root) = std::env::var_os(WINDOW) else {
            return Ok(None);
        };
        let root = PathBuf::from(root);
        let checked = root.clone();
        // The boxed error is not `Send`, so only its text comes back.
        tokio::task::spawn_blocking(move || {
            check_fresh(&checked).map_err(|error| error.to_string())
        })
        .await??;
        let owner = root.parent().ok_or("missing EOP owner root")?;
        let jobs = JobStore::new(&owner.join("job-root"));
        let records =
            RecordStore::open_existing_ambient(jobs.root())?.ok_or("missing EOP owner store")?;
        let trial = ContentDigest::of(SessionId::new().as_str().as_bytes());
        publish(&root, "published.json", json!({"trial":trial}))?;
        let path = root.join("held.json");
        tokio::time::timeout(Duration::from_secs(900), async {
            while !path.try_exists()? {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Ok::<_, std::io::Error>(())
        })
        .await??;
        let held: Held = read(&path)?;
        if held.trial != trial || held.attempt != 1 || held.epoch == 0 {
            return Err("worker was not held during this Client exercise".into());
        }
        let slot = ContentDigest::of(&serde_json::to_vec(&(
            "harw.worker.boot.slot/v1",
            &held.work_id,
            held.attempt,
        ))?)
        .to_string();
        let boot = records
            .read_sidecar("worker_boot", &slot)?
            .ok_or("missing worker boot")?;
        let operation =
            serde_json::from_value(serde_json::from_slice::<Value>(&boot)?["operation"].clone())?;
        let this = Self {
            root,
            jobs,
            records,
            held,
            slot,
            operation,
            prior: None,
            released: None,
        };
        this.running()?;
        Ok(Some(this))
    }

    fn record(&self, name: &str) -> TestResult<Value> {
        let bytes = self
            .records
            .read_sidecar(name, &self.slot)?
            .ok_or("missing EOP record")?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn running(&self) -> TestResult<u64> {
        let worker = &self.held;
        let live = self.jobs.get(&worker.work_id)?;
        let slot = self.record("worker_reserved")?;
        let boot = self.record("worker_boot")?;
        if !live.admits_endpoint_attempt(
            worker.attempt,
            worker.epoch,
            worker.lease,
            Timestamp::now(),
        ) || live.job.id != worker.work_id
            || live.input.get("embedded_worker").is_none()
            || slot["work_id"] != json!(worker.work_id)
            || slot["attempt"] != worker.attempt
            || slot["epoch"] != worker.epoch
            || slot["lease"] != json!(worker.lease)
            || boot["nonce"] != json!(worker.nonce)
            || boot["operation"] != json!(self.operation)
            || boot.get("result") != Some(&Value::Null)
            || self
                .records
                .read_sidecar("worker_result", &self.slot)?
                .is_some()
            || read::<Held>(&self.root.join("held.json"))? != self.held
        {
            return Err("Internal work changed or ended before the Client cutover".into());
        }
        Ok(live.revision)
    }

    fn marker(&self, cycle: &StoredJob, generation: u64, revision: u64) -> Value {
        json!({
            "worker": self.held, "operation": self.operation, "revision":revision,
            "cycle":cycle.job.id, "generation":generation, "at":Timestamp::now()
        })
    }

    pub(super) fn before(&mut self, cycle: &StoredJob) -> TestResult {
        let revision = self.running()?;
        assert_ne!(cycle.job.id, self.held.work_id);
        publish(&self.root, "before.json", self.marker(cycle, 1, revision))?;
        self.prior = Some((cycle.job.id.clone(), revision));
        Ok(())
    }

    pub(super) fn after(&mut self, cycle: &StoredJob) -> TestResult {
        let (original, prior) = self
            .prior
            .take()
            .ok_or("missing EOP pre-commit observation")?;
        let revision = self.running()?;
        assert_eq!(cycle.job.id, original);
        assert!(revision >= prior);
        self.released = Some((Instant::now(), Timestamp::now()));
        publish(&self.root, "after.json", self.marker(cycle, 2, revision))
    }

    pub(super) async fn complete(self) -> TestResult {
        let (release, confirmed) = self.released.ok_or("missing confirmed Client successor")?;
        let held = &self.held;
        let terminal = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let current = self.jobs.get(&held.work_id)?;
                if current.job.state != JobState::Running {
                    return Ok::<_, Box<dyn std::error::Error>>(current);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await??;
        // The controlled provider must wait beyond both the ten-second
        // confirmation window and the entire 28-second negotiated stream.
        assert!(release.elapsed() > Duration::from_secs(28));
        assert_eq!(terminal.job.state, JobState::Completed);
        assert_eq!(terminal.job.id, held.work_id);
        assert_eq!(terminal.lease_epoch, held.epoch);
        assert_eq!(terminal.job.attempts, 0);
        assert!(terminal.cancellation.is_none() && terminal.lease.is_none());
        let completion = terminal
            .completion
            .as_ref()
            .ok_or("missing Internal terminal event")?;
        // Read the event time recorded by the independent owner as well.
        // Finishing the Client cycle slowly cannot hide an early handoff.
        assert!(
            completion.completed_at.duration_since(confirmed) > jiff::SignedDuration::from_secs(28)
        );
        let JobOutcome::Succeeded { result } = &completion.outcome else {
            return Err("Internal worker did not succeed".into());
        };
        let finish = WorkerOperation::Finish {
            nonce: held.nonce,
            completed: true,
            tokens: 72,
            outcome: ContentDigest::of(b"EOP_FIXTURE_WORKER_OK"),
        };
        let evidence = finish.commitment().ok_or("missing handoff commitment")?;
        let boot = self.record("worker_boot")?;
        assert_eq!(boot["operation"], json!(self.operation));
        assert_eq!(boot["result"], json!(finish));
        assert_eq!(
            self.record("worker_result")?,
            json!({
                "lease":held.lease, "handoff":finish, "evidence":evidence,
            })
        );
        assert_eq!(result["receipt"], json!(evidence));
        assert_eq!(result["tokens"], 72);
        assert_eq!(
            result["result_digest"],
            json!(ContentDigest::of(b"EOP_FIXTURE_WORKER_OK"))
        );
        assert_eq!(terminal.job.usage.tokens, 72);
        publish(
            &self.root,
            "terminal.json",
            json!({
                "worker":held, "operation":self.operation, "receipt":evidence, "tokens":72
            }),
        )
    }
}
