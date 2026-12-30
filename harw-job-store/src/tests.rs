//! Behavior tests of the record store and the fenced job store.

use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::thread;

use harw_job_core::{
    Budget, BudgetUsage, Job, JobCancellation, JobClaim, JobKind, JobOutcome, JobScope, JobState,
    RetryPolicy, RunnerId, StoredJob, WorkId,
};
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::{Conflict, StaleLease, StoreError, StoreResult};
use crate::job_record_store::{ClaimTerms, FsJobRecordStore, JobRecordStore, JobTransition};
use crate::mechanics::{self, token_fencing};
use crate::record_store::{RecordStore, StoreRecord};
use crate::test_support::{TestError, TestResult, ctx};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Note {
    id: String,
    value: u64,
}

impl StoreRecord for Note {
    fn record_id(&self) -> &str {
        &self.id
    }
}

fn note(id: &str, value: u64) -> Note {
    Note {
        id: id.to_owned(),
        value,
    }
}

fn note_store(root: &Path) -> TestResult<RecordStore<Note>> {
    Ok(RecordStore::create_ambient(&root.join("notes"))?)
}

fn records_path(root: &Path) -> std::path::PathBuf {
    root.join("notes").join("records")
}

fn later(now: Timestamp, secs: i64) -> TestResult<Timestamp> {
    now.checked_add(SignedDuration::from_secs(secs))
        .map_err(ctx("timestamp arithmetic"))
}

fn stored_job(id: &str, now: Timestamp) -> TestResult<StoredJob> {
    let mut job = Job::new(
        WorkId::from_str(id),
        JobKind::Worker,
        Budget::unbounded(),
        RetryPolicy {
            max_attempts: 2,
            base_delay: SignedDuration::from_secs(1),
            factor: 2.0,
            max_delay: SignedDuration::from_secs(10),
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now)
        .map_err(ctx("mark_ready on a fresh job"))?;
    Ok(StoredJob {
        job,
        scope: JobScope::new(
            TenantId::from_str("test-tenant"),
            WorkspaceId::from_str("test-workspace"),
            ApprovalActor::Operator {
                id: "test-operator".to_owned(),
            },
        ),
        input: serde_json::json!({"task": "review"}),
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

fn runner(name: &str) -> TestResult<RunnerId> {
    RunnerId::new(name).map_err(ctx("runner id"))
}

fn terms(ttl_secs: i64, now: Timestamp) -> ClaimTerms {
    ClaimTerms {
        lease_ttl: SignedDuration::from_secs(ttl_secs),
        now,
    }
}

fn succeeded() -> JobOutcome {
    JobOutcome::Succeeded {
        result: serde_json::json!({}),
    }
}

fn channel_error(error: impl std::fmt::Display) -> StoreError {
    StoreError::Io(io::Error::other(error.to_string()))
}

fn increment(store: &RecordStore<Note>, id: &str) -> StoreResult<()> {
    loop {
        let outcome = store.update_locked(id, |record: &mut Note| {
            record.value += 1;
            Ok::<(), StoreError>(())
        });
        match outcome {
            Err(StoreError::Contended { .. }) => thread::yield_now(),
            other => return other,
        }
    }
}

fn file_names(dir: &Path) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .ok_or(TestError::Missing("UTF-8 file name"))?
            .to_owned();
        names.push(name);
    }
    names.sort();
    Ok(names)
}

// --- generic record store -------------------------------------------------

#[test]
fn create_then_load_round_trips_a_record_in_the_documented_layout() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-1", 7))?;

    assert_eq!(store.load("n-1")?, note("n-1", 7));
    assert!(records_path(temp.path()).join("n-1.json").is_file());
    assert!(temp.path().join("notes/locks/n-1.lock").is_file());
    let on_disk: Note =
        serde_json::from_slice(&std::fs::read(records_path(temp.path()).join("n-1.json"))?)?;
    assert_eq!(on_disk, note("n-1", 7));
    Ok(())
}

#[test]
fn create_never_overwrites_an_existing_record() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-once", 7))?;

    assert!(matches!(
        store.create(&note("n-once", 8)),
        Err(StoreError::AlreadyExists { ref id }) if id == "n-once"
    ));
    assert_eq!(store.load("n-once")?.value, 7);
    Ok(())
}

#[test]
fn checked_creation_reports_refusal_visible_unsynced_and_durable_result_loss() -> TestResult {
    use crate::record_store::CheckedCreateStage;
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    let refused = note("denied", 1);
    let status = store.create_once_checked_report(&refused, || {
        Err(StoreError::Io(io::Error::other("authority refused")))
    });
    assert!(matches!(status, Err(failure) if failure.stage == CheckedCreateStage::PredicateRefused));
    assert!(matches!(store.load("denied"), Err(StoreError::NotFound { .. })));

    let uncertain = note("linked", 2);
    let status = store.create_once_checked_report_with_sync(&uncertain, || Ok::<(), StoreError>(()), |_| {
        // This is the actual final name, after the actual no-clobber link.
        assert_eq!(store.load("linked").map_err(io::Error::other)?, uncertain);
        Err(io::Error::other("fixture: directory sync failed"))
    });
    assert!(matches!(status, Err(failure) if failure.stage == CheckedCreateStage::LinkedNotSynced));
    // Visibility on this process is deliberately NOT a crash-durability receipt.
    assert_eq!(store.load("linked")?, uncertain);
    let checked = std::cell::Cell::new(false);
    let status = store.create_once_checked_report(&uncertain, || {
        checked.set(true);
        Ok::<(), StoreError>(())
    });
    assert!(matches!(status, Err(failure) if failure.stage == CheckedCreateStage::BeforeLink
        && matches!(&failure.error, StoreError::AlreadyExists { .. })));
    assert!(!checked.get());

    let committed = note("durable", 3);
    store.create_once_checked_report(&committed, || Ok::<(), StoreError>(()))
        .map_err(|failure| failure.error)?;
    // Simulate losing the response after the store returned success. The
    // observer may compare the exact existing request; it must not resubmit.
    assert_eq!(store.load("durable")?, committed);
    let different = note("durable", 4);
    let status = store.create_once_checked_report(&different, || {
        checked.set(true);
        Ok::<(), StoreError>(())
    });
    assert!(matches!(status, Err(failure) if failure.stage == CheckedCreateStage::BeforeLink
        && matches!(&failure.error, StoreError::AlreadyExists { .. })));
    assert_eq!(store.load("durable")?, committed);
    assert_ne!(store.load("durable")?, different);
    assert!(!checked.get());
    Ok(())
}

#[test]
fn checked_once_creation_refuses_after_staging_and_keeps_quarantine_fence() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    let path = records_path(temp.path());
    let row = note("checked", 7);
    // Observe the actual synced staging file under the original ID lock.
    let refused = store.create_once_checked(&row, || -> TestResult {
        assert!(matches!(store.lock("checked"), Err(StoreError::Contended { .. })));
        assert!(matches!(store.load("checked"), Err(StoreError::NotFound { .. })));
        let staged = file_names(&path)?;
        assert_eq!(staged.len(), 1);
        assert!(staged[0].starts_with(".checked.") && staged[0].ends_with(".tmp"));
        let staged_row: Note = serde_json::from_slice(&std::fs::read(path.join(&staged[0]))?)?;
        assert_eq!(staged_row, row);
        Err(TestError::Missing("publish authority"))
    });
    assert!(matches!(refused, Err(TestError::Missing("publish authority"))));
    assert!(file_names(&path)?.is_empty());
    assert!(matches!(store.load("checked"), Err(StoreError::NotFound { .. })));
    // A refusal is not publication; an explicit new checked call is allowed.
    store.create_once_checked(&row, || Ok::<(), StoreError>(()))?;
    assert_eq!(store.load("checked")?, row);
    assert_eq!(file_names(&path)?, ["checked.json"]);
    let called = std::cell::Cell::new(false);
    let check = || { called.set(true); Ok::<(), StoreError>(()) };
    assert!(matches!(store.create_once_checked(&note("checked", 9), check),
        Err(StoreError::AlreadyExists { .. })));
    assert!(!called.get());
    std::fs::write(path.join("checked.json"), b"invalid")?;
    assert!(matches!(store.update_locked("checked", |_| Ok::<(), StoreError>(())),
        Err(StoreError::Corrupt { .. })));
    assert!(matches!(store.create_once_checked(&row, check), Err(StoreError::AlreadyExists { .. })));
    assert!(!called.get());
    Ok(())
}

#[test]
fn missing_records_and_unsafe_ids_are_typed_errors() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;

    assert!(matches!(
        store.load("absent"),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.load("../escape"),
        Err(StoreError::InvalidId { .. })
    ));
    assert!(matches!(
        store.create(&note("a/b", 1)),
        Err(StoreError::InvalidId { .. })
    ));
    assert!(RecordStore::<Note>::open_existing_ambient(&temp.path().join("nope"))?.is_none());
    Ok(())
}

#[test]
fn a_held_record_lock_rejects_a_concurrent_writer_without_blocking() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-lock", 0))?;
    let shared = &store;
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let held = thread::scope(|scope| -> TestResult<StoreResult<u64>> {
        let holder = scope.spawn(move || {
            shared.update_locked("n-lock", |record: &mut Note| {
                record.value += 1;
                entered_tx.send(()).map_err(channel_error)?;
                release_rx.recv().map_err(channel_error)?;
                Ok::<u64, StoreError>(record.value)
            })
        });
        entered_rx.recv().map_err(ctx("holder entered the lock"))?;

        let contended = shared.update_locked("n-lock", |record: &mut Note| {
            record.value += 100;
            Ok::<u64, StoreError>(record.value)
        });
        assert!(matches!(contended, Err(StoreError::Contended { .. })));

        release_tx.send(()).map_err(ctx("release the holder"))?;
        holder
            .join()
            .map_err(|_| TestError::Unexpected("lock holder thread panicked".to_owned()))
    })?;

    assert_eq!(held?, 1);
    assert_eq!(store.load("n-lock")?.value, 1);
    Ok(())
}

#[test]
fn concurrent_updates_are_serialized_by_the_record_lock() -> TestResult {
    const PER_THREAD: u64 = 25;
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-count", 0))?;
    let shared = &store;

    let results = thread::scope(|scope| {
        let workers: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(move || -> StoreResult<()> {
                    for _ in 0..PER_THREAD {
                        increment(shared, "n-count")?;
                    }
                    Ok(())
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join())
            .collect::<Vec<_>>()
    });
    for result in results {
        result.map_err(|_| TestError::Unexpected("worker thread panicked".to_owned()))??;
    }

    assert_eq!(store.load("n-count")?.value, 2 * PER_THREAD);
    Ok(())
}

#[test]
fn a_failed_mutation_writes_nothing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-keep", 3))?;
    let path = records_path(temp.path()).join("n-keep.json");
    let before = std::fs::read(&path)?;

    let outcome = store.update_locked("n-keep", |record: &mut Note| {
        record.value = 99;
        Err::<(), StoreError>(StoreError::conflict(
            "n-keep",
            Conflict::Rejected {
                detail: "refused".to_owned(),
            },
        ))
    });

    assert!(matches!(outcome, Err(StoreError::Conflict { .. })));
    assert_eq!(std::fs::read(&path)?, before);
    Ok(())
}

#[test]
fn crash_orphaned_temp_files_are_ignored_and_swept_under_the_lock() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-crash", 1))?;
    let records = records_path(temp.path());
    // A crash between temp write and rename leaves a half-written temp file.
    std::fs::write(
        records.join(".n-crash.4242-1-0.tmp"),
        b"{\"id\":\"n-crash\",\"val",
    )?;
    // A legacy `tempfile` leftover cannot be attributed to a record.
    std::fs::write(records.join(".tmpAbC123"), b"{")?;

    let page = store.list(None, 10, |_| true)?;
    assert_eq!(page.records, vec![note("n-crash", 1)]);
    assert_eq!(store.load("n-crash")?, note("n-crash", 1));

    assert_eq!(store.remove_orphaned_temps()?, 1);
    assert_eq!(file_names(&records)?, vec![".tmpAbC123", "n-crash.json"]);

    // Regular writes never leave temp files behind.
    store.update_locked("n-crash", |record: &mut Note| {
        record.value = 2;
        Ok::<(), StoreError>(())
    })?;
    assert_eq!(file_names(&records)?, vec![".tmpAbC123", "n-crash.json"]);
    assert_eq!(store.load("n-crash")?.value, 2);
    Ok(())
}

#[test]
fn a_corrupt_record_is_reported_and_quarantined_under_its_lock() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.ensure_layout()?;
    let records = records_path(temp.path());
    std::fs::write(records.join("n-bad.json"), b"{ not json")?;
    std::fs::write(
        records.join("n-other.json"),
        serde_json::to_vec(&note("n-elsewhere", 1))?,
    )?;

    assert!(matches!(
        store.load("n-bad"),
        Err(StoreError::Corrupt { .. })
    ));
    assert!(matches!(
        store.load("n-other"),
        Err(StoreError::Corrupt { .. })
    ));

    let outcome = store.update_locked("n-bad", |record: &mut Note| {
        record.value = 1;
        Ok::<(), StoreError>(())
    });
    assert!(matches!(outcome, Err(StoreError::Corrupt { .. })));
    let names = file_names(&records)?;
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("n-bad.json.corrupt-"))
    );
    assert!(!names.iter().any(|name| name == "n-bad.json"));
    assert!(matches!(
        store.load("n-bad"),
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn list_skips_and_quarantines_corrupt_records_instead_of_failing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-a", 1))?;
    store.create(&note("n-b", 2))?;
    let records = records_path(temp.path());
    std::fs::write(records.join("n-c.json"), b"{ truncated")?;

    let page = store.list(None, 10, |_| true)?;

    assert_eq!(page.records, vec![note("n-a", 1), note("n-b", 2)]);
    assert!(
        file_names(&records)?
            .iter()
            .any(|name| name.starts_with("n-c.json.corrupt-"))
    );
    Ok(())
}

#[test]
fn list_paginates_by_id_with_cursor_filter_and_clamped_limit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    for (value, id) in (0_u64..).zip(["n-e", "n-c", "n-a", "n-d", "n-b"]) {
        store.create(&note(id, value))?;
    }
    let ids = |page: &crate::Page<Note>| -> Vec<String> {
        page.records
            .iter()
            .map(|record| record.id.clone())
            .collect()
    };

    let first = store.list(None, 2, |_| true)?;
    assert_eq!(ids(&first), vec!["n-a", "n-b"]);
    assert_eq!(first.next_cursor.as_deref(), Some("n-b"));
    let second = store.list(first.next_cursor.as_deref(), 2, |_| true)?;
    assert_eq!(ids(&second), vec!["n-c", "n-d"]);
    let third = store.list(second.next_cursor.as_deref(), 2, |_| true)?;
    assert_eq!(ids(&third), vec!["n-e"]);
    assert_eq!(third.next_cursor, None);

    let filtered = store.list(None, 10, |record| record.value >= 2)?;
    assert_eq!(ids(&filtered), vec!["n-a", "n-b", "n-d"]);
    assert_eq!(store.list(None, 0, |_| true)?.records.len(), 1);
    assert_eq!(store.list_all(|_| true)?.len(), 5);
    Ok(())
}

#[test]
fn sidecars_round_trip_and_reserved_kinds_are_rejected() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;

    assert_eq!(store.read_sidecar("approvals", "n-1")?, None);
    store.write_sidecar("approvals", "n-1", b"{\"ok\":true}")?;
    assert_eq!(
        store.read_sidecar("approvals", "n-1")?,
        Some(b"{\"ok\":true}".to_vec())
    );
    assert!(temp.path().join("notes/approvals/n-1.json").is_file());
    assert!(matches!(
        store.write_sidecar("records", "n-1", b"{}"),
        Err(StoreError::InvalidId { .. })
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn records_are_created_owner_only_like_tempfile() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-mode", 1))?;
    let path = records_path(temp.path()).join("n-mode.json");
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );

    store.update_locked("n-mode", |record: &mut Note| {
        record.value = 2;
        Ok::<(), StoreError>(())
    })?;
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinked_records_are_rejected_without_touching_their_target() -> TestResult {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let store = note_store(temp.path())?;
    store.create(&note("n-link", 1))?;
    let path = records_path(temp.path()).join("n-link.json");
    std::fs::remove_file(&path)?;
    let external = temp.path().join("external.json");
    let external_bytes = serde_json::to_vec(&note("n-link", 5))?;
    std::fs::write(&external, &external_bytes)?;
    symlink(&external, &path)?;

    assert!(matches!(store.load("n-link"), Err(StoreError::Io(_))));
    let outcome = store.update_locked("n-link", |record: &mut Note| {
        record.value = 9;
        Ok::<(), StoreError>(())
    });
    assert!(matches!(outcome, Err(StoreError::Io(_))));
    assert!(store.list(None, 10, |_| true)?.records.is_empty());
    assert_eq!(std::fs::read(&external)?, external_bytes);
    Ok(())
}

// --- fenced job store -----------------------------------------------------

#[test]
fn a_stale_runner_cannot_mutate_after_its_lease_was_reclaimed() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-fenced");
    store.create_job(stored_job(work_id.as_str(), now)?)?;

    let first = store.claim_job(&work_id, &runner("runner-a")?, terms(1, now))?;
    let expiry = later(now, 2)?;
    let page = store.reconcile_expired(expiry, 100, None)?;
    assert_eq!(page.expired.len(), 1);
    assert_eq!(page.next_cursor, None);

    let second = store.claim_job(&work_id, &runner("runner-b")?, terms(60, later(expiry, 2)?))?;
    assert!(token_fencing(&second.token).supersedes(token_fencing(&first.token)));

    let before = store.load(&work_id)?;
    let stale_complete = store.transition(
        &first,
        JobTransition::Complete {
            completed_at: later(expiry, 3)?,
            outcome: succeeded(),
        },
    );
    assert!(matches!(
        stale_complete,
        Err(StoreError::StaleLease {
            reason: StaleLease::TokenMismatch,
            ..
        })
    ));
    let stale_renew = store.transition(
        &first,
        JobTransition::Renew {
            now: later(expiry, 3)?,
        },
    );
    assert!(stale_renew.as_ref().is_err_and(StoreError::is_lease_lost));
    assert_eq!(store.load(&work_id)?, before);

    let done = store.transition(
        &second,
        JobTransition::Complete {
            completed_at: later(expiry, 4)?,
            outcome: succeeded(),
        },
    )?;
    assert_eq!(done.job.state, JobState::Completed);
    assert!(done.lease.is_none());
    Ok(())
}

#[test]
fn only_reconciliation_writes_the_exact_lease_expiry_reason() -> TestResult {
    use crate::LEASE_EXPIRED_EXHAUSTED_REASON;

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("jobs");
    let store = FsJobRecordStore::create_ambient(&root)?;
    let now = Timestamp::now();
    for (id, reported) in [
        ("quoted", Some(LEASE_EXPIRED_EXHAUSTED_REASON)),
        ("ordinary", Some("worker lease expired")),
        ("expired", None),
    ] {
        let mut job = stored_job(id, now)?;
        job.job.retry.max_attempts = 1;
        let work = job.job.id.clone();
        store.create_job(job)?;
        let claim = store.claim_job(&work, &runner("runner-a")?, terms(1, now))?;
        let expected = if let Some(reason) = reported {
            store.transition(
                &claim,
                JobTransition::Complete {
                    completed_at: now,
                    outcome: JobOutcome::Failed {
                        reason: reason.into(),
                    },
                },
            )?;
            if reason == LEASE_EXPIRED_EXHAUSTED_REASON {
                format!("[worker] {reason}")
            } else {
                reason.to_owned()
            }
        } else {
            let page = store.reconcile_expired(claim.lease.expires_at, 10, None)?;
            assert_eq!(page.expired.len(), 1);
            LEASE_EXPIRED_EXHAUSTED_REASON.to_owned()
        };
        let persisted = FsJobRecordStore::create_ambient(&root)?.load(&work)?;
        assert_eq!(persisted.job.state, JobState::Failed);
        assert!(persisted.lease.is_none());
        let completion = persisted
            .completion
            .ok_or(TestError::Missing("completion"))?;
        assert_eq!(completion.outcome, JobOutcome::Failed { reason: expected });
    }
    Ok(())
}

#[test]
fn a_serialized_retry_without_trace_can_still_finish_normally() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("jobs");
    let now = Timestamp::now();
    // Legacy Ready row after cancellation before the first claim and an
    // immediate retry. Its timestamp and input remain unchanged.
    let mut retry = stored_job("legacy-retry", now)?;
    retry.job.attempts = 1;
    retry.lease_epoch = 1;
    retry.revision = 2;
    let work = retry.job.id.clone();
    let raw = serde_json::to_value(&retry)?;
    assert!(raw.get("trace").is_none());
    FsJobRecordStore::create_ambient(&root)?.create_job(serde_json::from_value(raw)?)?;
    let store = FsJobRecordStore::create_ambient(&root)?;
    assert_eq!(store.load(&work)?, retry);
    let claim = store.claim_job(&work, &runner("runner-a")?, terms(60, now))?;
    let done = store.transition(
        &claim,
        JobTransition::Complete {
            completed_at: now,
            outcome: succeeded(),
        },
    )?;
    assert_eq!(done.job.state, JobState::Completed);
    assert_eq!(done.job.attempts, 1);
    assert_eq!(
        done.completion.map(|value| value.outcome),
        Some(succeeded())
    );
    Ok(())
}

#[test]
fn an_expired_lease_can_neither_renew_nor_complete() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-expired");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(1, now))?;

    let renew = store.transition(
        &claim,
        JobTransition::Renew {
            now: later(now, 2)?,
        },
    );
    assert!(matches!(
        renew,
        Err(StoreError::StaleLease {
            reason: StaleLease::Expired { .. },
            ..
        })
    ));
    let renewed = store.transition(
        &claim,
        JobTransition::Renew {
            now: now
                .checked_add(SignedDuration::from_millis(500))
                .map_err(ctx("now + 0.5s"))?,
        },
    )?;
    assert_eq!(renewed.job.state, JobState::Running);
    Ok(())
}

#[test]
fn claim_rejects_non_ready_ineligible_and_invalid_requests() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let mut pending = stored_job("job-pending", now)?;
    pending.job.state = JobState::Pending;
    store.create_job(pending)?;
    let mut future = stored_job("job-future", now)?;
    future.not_before = later(now, 60)?;
    store.create_job(future)?;
    let runner_a = runner("runner-a")?;

    assert!(matches!(
        store.claim_job(&WorkId::from_str("job-pending"), &runner_a, terms(60, now)),
        Err(StoreError::Conflict {
            conflict: Conflict::NotClaimable {
                state: JobState::Pending
            },
            ..
        })
    ));
    assert!(matches!(
        store.claim_job(&WorkId::from_str("job-future"), &runner_a, terms(60, now)),
        Err(StoreError::Conflict {
            conflict: Conflict::NotEligible { .. },
            ..
        })
    ));
    assert!(matches!(
        store.claim_job(&WorkId::from_str("job-future"), &runner_a, terms(0, now)),
        Err(StoreError::Conflict {
            conflict: Conflict::InvalidLeaseTtl,
            ..
        })
    ));
    assert!(matches!(
        store.claim_job(&WorkId::from_str("job-absent"), &runner_a, terms(60, now)),
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn cancellation_fences_the_running_lease() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-cancel");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(60, now))?;

    let cancelled = store.cancel_job(
        &work_id,
        JobCancellation {
            cancelled_at: later(now, 1)?,
            cancelled_by: ApprovalActor::Operator {
                id: "operator-a".to_owned(),
            },
            reason: "operator stopped the task".to_owned(),
        },
    )?;
    assert_eq!(cancelled.previous_state, JobState::Running);
    assert_eq!(cancelled.prior_lease, Some(claim.lease.clone()));
    let persisted = store.load(&work_id)?;
    assert_eq!(persisted.job.state, JobState::Cancelled);
    assert!(persisted.lease_epoch > claim.token.epoch);

    assert!(matches!(
        store.transition(
            &claim,
            JobTransition::Renew {
                now: later(now, 2)?,
            },
        ),
        Err(StoreError::StaleLease {
            reason: StaleLease::Missing,
            ..
        })
    ));
    Ok(())
}

#[test]
fn the_recovery_set_holds_exactly_the_running_jobs_of_one_runner() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let runner_a = runner("runner-a")?;
    let runner_b = runner("runner-b")?;
    for id in ["job-a1", "job-b1", "job-ready", "job-a-done"] {
        store.create_job(stored_job(id, now)?)?;
    }
    store.claim_job(&WorkId::from_str("job-a1"), &runner_a, terms(60, now))?;
    store.claim_job(&WorkId::from_str("job-b1"), &runner_b, terms(60, now))?;
    let done = store.claim_job(&WorkId::from_str("job-a-done"), &runner_a, terms(60, now))?;
    store.transition(
        &done,
        JobTransition::Complete {
            completed_at: later(now, 1)?,
            outcome: succeeded(),
        },
    )?;

    let recovery = store.load_recovery_set(&runner_a)?;

    let ids: Vec<&str> = recovery
        .iter()
        .map(|record| record.job.id.as_str())
        .collect();
    assert_eq!(ids, vec!["job-a1"]);
    assert!(store.load_recovery_set(&runner("runner-c")?)?.is_empty());
    Ok(())
}

#[test]
fn a_stored_job_survives_the_store_round_trip_unchanged() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let record = stored_job("job-round-trip", Timestamp::now())?;

    let created = store.create_job(record.clone())?;

    assert_eq!(created, record);
    assert_eq!(store.load(&WorkId::from_str("job-round-trip"))?, record);
    let raw = std::fs::read(temp.path().join("jobs/records/job-round-trip.json"))?;
    assert_eq!(raw, serde_json::to_vec(&record)?);
    Ok(())
}

// --- persisted job budget usage ---------------------------------------------

fn usage(tokens: u64, wall_secs: i64, tool_calls: u32) -> BudgetUsage {
    BudgetUsage {
        tokens,
        wall: SignedDuration::from_secs(wall_secs),
        tool_calls,
    }
}

fn record_usage(
    store: &FsJobRecordStore,
    claim: &JobClaim,
    reported: &BudgetUsage,
    now: Timestamp,
) -> StoreResult<BudgetUsage> {
    store
        .records()
        .update_locked(claim.job.id.as_str(), |record| {
            mechanics::record_usage(record, &claim.token, reported, now)
        })
}

#[test]
fn record_usage_persists_and_returns_stored_usage() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(60, now))?;
    let claimed = store.load(&work_id)?;
    assert_eq!(claimed.job.usage, BudgetUsage::default());

    let at = later(now, 1)?;
    let reported = usage(120, 7, 3);
    let stored = record_usage(&store, &claim, &reported, at)?;

    assert_eq!(stored, reported);
    let persisted = store.load(&work_id)?;
    assert_eq!(persisted.job.usage, reported);
    assert_eq!(persisted.job.updated_at, at);
    assert_eq!(persisted.revision, claimed.revision.saturating_add(1));
    assert_eq!(persisted.lease, claimed.lease);
    assert_eq!(persisted.job.state, JobState::Running);
    Ok(())
}

#[test]
fn record_usage_is_idempotent_for_equal_usage_and_does_not_bump_revision() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-idem");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(60, now))?;
    let reported = usage(50, 4, 2);
    record_usage(&store, &claim, &reported, later(now, 1)?)?;
    let before = store.load(&work_id)?;

    let again = record_usage(&store, &claim, &reported, later(now, 2)?)?;

    assert_eq!(again, reported);
    let after = store.load(&work_id)?;
    assert_eq!(after, before);
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.job.updated_at, before.job.updated_at);
    Ok(())
}

#[test]
fn record_usage_rejects_a_decrease_in_each_field_and_writes_nothing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-regress");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(60, now))?;
    let baseline = usage(100, 10, 5);
    record_usage(&store, &claim, &baseline, later(now, 1)?)?;
    let before = store.load(&work_id)?;

    let regressions = [
        ("tokens", usage(99, 10, 5)),
        ("wall", usage(100, 9, 5)),
        ("tool_calls", usage(100, 10, 4)),
    ];
    for (field, regressed) in regressions {
        let result = record_usage(&store, &claim, &regressed, later(now, 2)?);
        assert!(
            matches!(
                &result,
                Err(StoreError::Conflict {
                    conflict: Conflict::Rejected { detail },
                    ..
                }) if detail.contains(field)
            ),
            "decreasing {field} must be rejected, got {result:?}"
        );
        assert_eq!(store.load(&work_id)?, before, "{field} regression wrote");
    }
    Ok(())
}

#[test]
fn record_usage_accepts_a_partial_increase() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-partial");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(60, now))?;
    record_usage(&store, &claim, &usage(100, 10, 5), later(now, 1)?)?;
    let before = store.load(&work_id)?;

    let partial = usage(150, 10, 5);
    let stored = record_usage(&store, &claim, &partial, later(now, 2)?)?;

    assert_eq!(stored, partial);
    let after = store.load(&work_id)?;
    assert_eq!(after.job.usage, partial);
    assert_eq!(after.revision, before.revision.saturating_add(1));
    Ok(())
}

#[test]
fn record_usage_with_a_stale_token_is_rejected_after_reclaim() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-stale");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let first = store.claim_job(&work_id, &runner("runner-a")?, terms(1, now))?;
    let expiry = later(now, 2)?;
    let page = store.reconcile_expired(expiry, 100, None)?;
    assert_eq!(page.expired.len(), 1);
    let second = store.claim_job(&work_id, &runner("runner-b")?, terms(60, later(expiry, 2)?))?;
    let before = store.load(&work_id)?;

    let stale = record_usage(&store, &first, &usage(10, 1, 1), later(expiry, 3)?);

    assert!(matches!(
        stale,
        Err(StoreError::StaleLease {
            reason: StaleLease::TokenMismatch,
            ..
        })
    ));
    assert_eq!(store.load(&work_id)?, before);
    let fresh = record_usage(&store, &second, &usage(10, 1, 1), later(expiry, 3)?)?;
    assert_eq!(fresh, usage(10, 1, 1));
    Ok(())
}

#[test]
fn record_usage_after_lease_expiry_is_rejected() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-expired");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(1, now))?;
    let before = store.load(&work_id)?;

    let late = record_usage(&store, &claim, &usage(10, 1, 1), later(now, 2)?);

    assert!(matches!(
        late,
        Err(StoreError::StaleLease {
            reason: StaleLease::Expired { .. },
            ..
        })
    ));
    assert_eq!(store.load(&work_id)?, before);
    Ok(())
}

#[test]
fn record_usage_on_a_terminal_job_is_rejected() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-terminal");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let claim = store.claim_job(&work_id, &runner("runner-a")?, terms(60, now))?;
    store.transition(
        &claim,
        JobTransition::Complete {
            completed_at: later(now, 1)?,
            outcome: succeeded(),
        },
    )?;
    let before = store.load(&work_id)?;

    let after_done = record_usage(&store, &claim, &usage(10, 1, 1), later(now, 2)?);

    assert!(matches!(
        after_done,
        Err(StoreError::Conflict {
            conflict: Conflict::AlreadyTerminal {
                state: JobState::Completed
            },
            ..
        })
    ));
    assert_eq!(store.load(&work_id)?, before);
    Ok(())
}

#[test]
fn usage_survives_reclaim_and_is_visible_in_the_next_claim() -> TestResult {
    let temp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?;
    let now = Timestamp::now();
    let work_id = WorkId::from_str("job-usage-reclaim");
    store.create_job(stored_job(work_id.as_str(), now)?)?;
    let first = store.claim_job(&work_id, &runner("runner-a")?, terms(10, now))?;
    let reported = usage(300, 12, 6);
    record_usage(&store, &first, &reported, later(now, 1)?)?;

    let expiry = later(now, 20)?;
    let page = store.reconcile_expired(expiry, 100, None)?;
    assert_eq!(page.expired.len(), 1);
    assert_eq!(store.load(&work_id)?.job.usage, reported);

    let second = store.claim_job(&work_id, &runner("runner-b")?, terms(60, later(expiry, 2)?))?;

    assert_eq!(second.job.usage, reported);
    Ok(())
}

#[cfg(unix)]
#[test]
fn bounded_source_reads_charge_actual_bytes_and_refuse_changed_or_oversized_records() -> TestResult {
    use crate::bounded_source::{SourceReadBudget,SourceReadRefusal as E};
    use std::{cell::Cell,fs,os::unix::fs::symlink};
    let temp=tempfile::tempdir()?;
    let store=note_store(temp.path())?;
    let original=note("one",17);
    store.create(&original)?;
    store.write_sidecar("attempts","one",b"abcdef")?;
    store.write_control("tip",b"tip")?;
    let row_len=fs::metadata(records_path(temp.path()).join("one.json"))?.len();
    let new=|n| SourceReadBudget::new(n).ok_or(TestError::Missing("budget"));
    let mut budget=new(2*row_len+2*6+3+1)?;
    let mut live=||true;
    for _ in 0..2 {
        assert_eq!(store.read_bounded_record("one",1024,&mut budget,&mut live),Ok(Some(original.clone())));
        assert_eq!(store.read_bounded_sidecar("attempts","one",6,&mut budget,&mut live),Ok(Some(b"abcdef".to_vec())));
    }
    assert_eq!(store.read_bounded_control("tip",3,&mut budget,&mut live),Ok(Some(b"tip".to_vec())));
    assert_eq!(budget.used_bytes(),2*row_len+15);
    assert_eq!(store.read_bounded_control("absent",3,&mut budget,&mut live),Ok(None));
    assert_eq!(store.read_bounded_control("tip",3,&mut budget,&mut live),Err(E::Budget));
    assert!(!budget.available());
    assert_eq!(budget.used_bytes(),2*row_len+15);
    assert_eq!(store.read_bounded_record("one",1024,&mut budget,&mut live),Err(E::Denied));

    // Refuse the known size before payload I/O; no sentinel outside the cap.
    let mut short=new(row_len)?;
    assert_eq!(store.read_bounded_record("one",1024,&mut short,&mut live),Err(E::Budget));
    assert_eq!(short.used_bytes(),0);
    // Prove cancellation after actual read retires even a complete document.
    let mut first=new(1024)?;
    let count=Cell::new(0);
    let mut cancel=||{count.set(count.get()+1); count.get()<3};
    assert_eq!(store.read_bounded_control("tip",3,&mut first,&mut cancel),Err(E::Denied));
    assert_eq!(first.used_bytes(),3);
    assert!(!first.available());

    // Replace the name after the first actual read, before the EOF probe.
    // The old descriptor may still be readable but it no longer binds tip.
    let mut replaced=new(1024)?;
    let calls=Cell::new(0);
    let mut replace=||{
        calls.set(calls.get()+1);
        calls.get()!=3 || store.write_control("tip",b"new").is_ok()
    };
    assert_eq!(store.read_bounded_control("tip",3,&mut replaced,&mut replace),Err(E::Changed));
    assert_eq!(replaced.used_bytes(),3);
    assert!(!replaced.available());
    assert_eq!(store.read_control("tip",3)?,Some(b"new".to_vec()));

    let mut foreign=new(1024)?;
    symlink(records_path(temp.path()).join("one.json"),temp.path().join("notes").join("link.json"))?;
    assert!(store.read_bounded_control("link",1024,&mut foreign,&mut live).is_err());
    assert_eq!(foreign.used_bytes(),0);
    let mut malformed=new(1024)?;
    fs::write(records_path(temp.path()).join("one.json"),b"{}")?;
    assert_eq!(store.read_bounded_record("one",1024,&mut malformed,&mut live),Err(E::Invalid));
    assert!(!malformed.available());
    assert_eq!(fs::read(records_path(temp.path()).join("one.json"))?,b"{}");
    Ok(())
}
