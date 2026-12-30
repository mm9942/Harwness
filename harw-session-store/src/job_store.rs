//! Durable, fenced job persistence for worker and MCP orchestration.
//!
//! Thin Harwness adapter over `harw-job-store` (Eco-Doc §33): the generic
//! file mechanics — `records/<id>.json`, `locks/<id>.lock`, per-record fs4
//! try-locks, atomic temp + rename + parent-directory fsync, quarantine of
//! corrupt records, paginated listing — and the pure lease/fencing mutations
//! (claim, renew, complete, cancel, reclaim, expiry) live there. This module
//! keeps the Harwness semantics: the public request/response types, the
//! trusted-actor provenance (`ApprovalActor`), approval sidecars under
//! `jobs/approvals/`, `unblock`/`deny_blocked`/`retry`/`mark_ready`, and the
//! redacted [`JobLifecycleEvent`] publication. Existing records stay readable.
//! A personal release temporarily uses a versioned approval envelope.
//!
//! Every mutation verifies the current lease token and fencing epoch, so an
//! expired or restarted worker cannot overwrite a job reclaimed by another
//! worker. Jede Mutation (Claim, Renew, Complete, Cancel, Reconcile) synct
//! nach dem atomaren Ersetzen zusätzlich das Verzeichnis des
//! Job-Datensatzes; ein hier verlorener Fortschritt hieße stillen Stillstand
//! statt eines bloß veralteten Zustands.
//!
//! A-STORE (G-020, F-179): ein defekter `*.json`-Datensatz legt `list` nicht
//! mehr lahm — er wird (unter seinem Record-Lock) nach
//! `<id>.json.corrupt-<ts>` verschoben und übersprungen. `admit` schreibt
//! ohne Überschreiben (no-clobber). `reconcile_expired` arbeitet seitenweise
//! (`limit`/`cursor`) und überspringt einzelne gesperrte/defekte Jobs, statt
//! den ganzen Lauf abzubrechen. `unblock` führt einen `Blocked`-Job
//! (Approval-Pause) nach `Ready` zurück. `mark_ready` gibt einen
//! `Pending`-Job frei (`Pending → Ready`, idempotent für `Ready`); `reclaim`
//! holt einen einzelnen `Running`-Job wie der Massen-Reclaim zurück.

mod driver_approval;
mod driver_control;
pub mod job_owned_policy;
mod observed_control;
mod observations;
pub use observations::{DriverJournalPin, DriverJournalReadBudget, DriverObservation, DriverStartWatch};
pub use harw_job_store::{CheckedCreateFailure, CheckedCreateStage};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_job_core::{
    BudgetUsage, JobCancellation, JobClaim, JobCompletion, JobOutcome, JobRuntimeError, JobState,
    Lease, LeaseToken, StoredJob,
};
use harw_job_store::{
    Conflict, LEASE_EXPIRED_EXHAUSTED_REASON, RecordLock, RecordStore, StaleLease, StoreError,
    mechanics, validate_id,
};
use harw_types::{
    ApprovalActor, ContentDigest, IngressSurface, PermissionTier, Principal, PrincipalKind,
    TenantId, WorkId, WorkspaceId,
};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::{SessionStoreError, SessionStoreResult};

/// Sidecar kind (`jobs/approvals/<id>.json`) of [`JobApproval`] records.
const APPROVALS_KIND: &str = "approvals";

/// One bounded discovery ledger per local human and workspace. Its entries
/// are declined proposal IDs only, with no executable job or approval data.
const WORK_DRIVER_DECLINES_KIND: &str = "work-driver-declines";
const MAX_WORK_DRIVER_DECLINES: usize = 64;

/// Immutable canonical workspace binding written before detached admission.
pub const WORK_DRIVER_LAUNCHES: &str = "work-driver-launches";
/// Optional Personal UIA route paired with a detached workspace binding.
pub const WORK_DRIVER_PERSONAL_ROUTES: &str = "work-driver-personal-routes";

/// Reason recorded when an explicit [`JobStore::reclaim`] exhausts the retry
/// budget (unchanged wire text).
const RECLAIM_EXHAUSTED_REASON: &str = "job reclaimed and retry budget is exhausted";

/// Further attempts of [`JobStore::hold_live_lease`] on a contended job lock
/// (the same budget the worker's usage flush uses).
const HOLD_LOCK_RETRIES: u32 = 5;

/// Pause before retry `n` of [`JobStore::hold_live_lease`] is `n` times this
/// (20 + 40 + … + 100 ms, 300 ms at most in total).
const HOLD_LOCK_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// Proof that a job lease is the current claim, with the deadline until
/// which it stays live.
///
/// The guard holds the job's per-record lock, the same lock every lease
/// mutation (`claim`, `renew`, `record_usage`, `complete`, `cancel`,
/// `reclaim`, `reconcile_expired`, …) takes, so none of them can replace
/// the lease until the guard is dropped — they are refused as
/// [`SessionStoreError::JobLockContended`] (the heartbeat retries, the
/// expiry scan skips the job for this pass). A record lock cannot stop the
/// wall clock, though: the lease still expires at [`JobLeaseGuard::deadline`]
/// (a full TTL after [`JobStore::hold_live_lease`] renewed it). A caller
/// therefore checks [`JobLeaseGuard::still_live`] immediately before it
/// publishes the commit the guard protects. Dropping the guard releases the
/// lock. Keep it for one short commit only.
#[must_use = "the lease is only held while the guard lives"]
pub struct JobLeaseGuard {
    _lock: RecordLock,
    source: Arc<RecordStore<StoredJob>>,
    root: PathBuf,
    root_retired:std::sync::atomic::AtomicBool,
    work_id: WorkId,
    deadline: Timestamp,
}

// Keep Result diagnostics usable without exposing the store, its path,
// the lock, job identity or lease metadata.
impl std::fmt::Debug for JobLeaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobLeaseGuard").finish_non_exhaustive()
    }
}

impl JobLeaseGuard {
    /// When the held lease expires (its renewed `expires_at`). While the
    /// guard lives nobody can renew or replace the lease, so this is exact.
    #[must_use]
    pub fn deadline(&self) -> Timestamp {
        self.deadline
    }

    /// `Ok` while the held lease has not expired (`now < deadline`).
    ///
    /// # Errors
    /// [`SessionStoreError::JobLeaseExpired`] once the deadline has passed:
    /// the protected commit must not be published.
    pub fn still_live(&self) -> SessionStoreResult<()> {
        use std::sync::atomic::Ordering;
        if self.root_retired.load(Ordering::Acquire) || !source_root_current(&self.root,&self.source) {
            self.root_retired.store(true,Ordering::Release);
            return Err(SessionStoreError::JobClaimChanged { work_id: self.work_id.clone() });
        }
        if Timestamp::now() < self.deadline {
            Ok(())
        } else {
            Err(SessionStoreError::JobLeaseExpired {
                work_id: self.work_id.clone(),
                expired_at: self.deadline,
            })
        }
    }

    /// Test seam: moves the deadline (e.g. into the past) without waiting.
    #[cfg(test)]
    fn with_deadline(mut self, deadline: Timestamp) -> Self {
        self.deadline = deadline;
        self
    }
}

/// Query for an eventually-consistent job list snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobListQuery {
    pub states: Option<Vec<JobState>>,
    pub holder: Option<String>,
    pub limit: usize,
    pub cursor: Option<WorkId>,
}

impl Default for JobListQuery {
    fn default() -> Self {
        Self {
            states: None,
            holder: None,
            limit: 50,
            cursor: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobPage {
    pub jobs: Vec<StoredJob>,
    pub next_cursor: Option<WorkId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaimRequest {
    pub worker_id: String,
    pub lease_ttl: SignedDuration,
    pub now: Timestamp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenewalRequest {
    pub token: LeaseToken,
    pub now: Timestamp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompleteRequest {
    pub token: LeaseToken,
    pub completed_at: Timestamp,
    pub outcome: JobOutcome,
}

/// Process-local provenance of a successful exact worker claim. Unlike the
/// serializable JobClaim/StoredJob, this value cannot be constructed from a
/// row, from a restored lease, or from the worker name. It is not a renewed
/// lease, admission to a model, or proof that the original claim is live.
pub struct IssuedWorkerClaim {
    store:std::sync::Weak<JobStore>,
    // Exact opened descriptor that published the claim, not a reconstruction
    // of a bearer token or a reopening of JobStore.root.
    source:Arc<RecordStore<StoredJob>>,
    claim:JobClaim,
    startup_taken: std::sync::atomic::AtomicBool,
    startup_live: Arc<std::sync::atomic::AtomicBool>,
    job_policy_taken: std::sync::atomic::AtomicBool,
    job_policy_scope: Option<ContentDigest>,
}

impl Drop for IssuedWorkerClaim {
    fn drop(&mut self) {
        self.retire_worker_source();
    }
}

/// Single-use local handoff for the actual runner's initial lease hold.
/// Only a genuine issued receipt can produce it, without transferring
/// ownership of the original receipt. No clone, serialization or raw-token
/// constructor. A prepared handoff is neither a renewed lease nor authority.
#[must_use]
pub struct PreparedWorkerStart {
    store: std::sync::Weak<JobStore>,
    source: std::sync::Weak<RecordStore<StoredJob>>,
    original: JobClaim,
    live: std::sync::Weak<std::sync::atomic::AtomicBool>,
}

impl IssuedWorkerClaim {
    /// Withdraw this local issued source permanently. The physical runner
    /// owner calls this on completion or cancellation even if a temporary
    /// scoped reader still holds its allocation. It cannot grant or renew
    /// a job lease and can never revive the same witness.
    pub fn retire_worker_source(&self) {
        self.startup_live.store(false,std::sync::atomic::Ordering::Release);
    }


    /// Borrow the issued claim only against the original live store instance.
    /// Callers must still prove the exact live lease, revision and permissions.
    /// A reopened handle to the same directory is intentionally not sufficient.
    #[must_use]
    pub fn claim_for(&self,store:&JobStore)->Option<&JobClaim> {
        self.store.upgrade().filter(|owner|std::ptr::eq(owner.as_ref(),store))?;
        if !source_root_current(store.root(), &self.source) {
            // A detected replacement permanently retires the process-local
            // witness, even if the old pathname is restored later.
            self.startup_live.store(false, std::sync::atomic::Ordering::Release);
            return None;
        }
        self.startup_live.load(std::sync::atomic::Ordering::Acquire).then_some(&self.claim)
    }

    /// Prepare at most one runner startup on this exact store. The actual
    /// scheduler must keep its physical reservation and all policy gates
    /// independently; this only carries original publication provenance.
    #[must_use]
    pub fn prepare_worker_start(&self, store: &JobStore) -> Option<PreparedWorkerStart> {
        self.claim_for(store)?;
        self.startup_taken.compare_exchange(false, true,
            std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire).ok()?;
        Some(PreparedWorkerStart { store: self.store.clone(), source: Arc::downgrade(&self.source),
            original: self.claim.clone(), live: Arc::downgrade(&self.startup_live) })
    }
}

/// A cancellation command accepted only from a trusted authority boundary.
///
/// The request must be constructed from an authenticated operator or paired
/// channel peer; raw model tool arguments are not a valid source for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    pub cancelled_at: Timestamp,
    pub cancelled_by: ApprovalActor,
    pub reason: String,
}

enum CancelTarget {
    Active,
    Blocked,
    ActiveOrBlocked,
}

/// Atomic cancellation result, including the old worker lease that an outer
/// supervisor should signal after the durable fence has been persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancellationTransition {
    pub work_id: WorkId,
    pub previous_state: JobState,
    pub prior_lease: Option<Lease>,
    pub completion: JobCompletion,
    pub revision: u64,
}

/// A requeue command accepted only from a trusted authority boundary, mirroring
/// [`CancelRequest`]'s provenance contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRequest {
    pub retried_at: Timestamp,
    pub retried_by: ApprovalActor,
}

/// One operator review of a parked personal WorkDriver. The typed viewer
/// renders the questions from these exact checkpoint bytes. An identifier
/// selects a decision and grants no permission on its own.
pub struct WorkDriverPause {
    pub approval_id: String,
    pub checkpoint: Vec<u8>,
    workspace: [u8; 32],
}

impl WorkDriverPause {
    /// Character bound used by existing WorkDriver completion summaries.
    pub const SUMMARY_CHARS: usize = 600;

    /// Reproduce the bounded completion text from the full private question.
    #[must_use]
    pub fn summary(question: &str) -> String {
        if question.chars().count() <= Self::SUMMARY_CHARS {
            return question.to_owned();
        }
        let mut summary: String = question.chars().take(Self::SUMMARY_CHARS - 1).collect();
        summary.push('…');
        summary
    }

    /// Check the exact canonical root of the local work session.
    #[must_use]
    pub fn in_workspace(&self, cwd: &Path) -> bool {
        &self.workspace == work_driver_workspace_digest(cwd).as_bytes()
    }
}

/// Workspace half of a local WorkDriver launch binding.
#[must_use]
pub fn work_driver_workspace_digest(cwd: &Path) -> ContentDigest {
    let mut bytes = b"harw/work-driver/local-launch-workspace/v1\0".to_vec();
    bytes.extend_from_slice(cwd.as_os_str().as_encoded_bytes());
    ContentDigest::of(&bytes)
}

/// Durable record of who approved a `Blocked → Ready` transition and why.
///
/// # Beschreibung
/// [`StoredJob`] (`harw-job-core`) trägt kein Akteurs-/Freitextfeld für
/// eine Freigabe — dessen Schema liegt außerhalb dieser Crate. Diese Struktur
/// wird deshalb als eigenständiger Sidecar-Datensatz unter `jobs/approvals/`
/// persistiert, adressiert über dieselbe `WorkId` wie der Job-Datensatz
/// selbst, statt den Job-Datensatz-Typ zu erweitern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobApproval {
    pub work_id: WorkId,
    pub approved_at: Timestamp,
    pub approved_by: ApprovalActor,
    /// Fence held by the blocked record when it was released. Older rows
    /// remain readable but cannot prove a particular resumed claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unblocked_lease_epoch: Option<u64>,
    /// Optional operator free text, e.g. why the job was approved.
    pub note: Option<String>,
    /// The job record revision produced by the unblocking transition, so a
    /// reader can correlate this sidecar with the exact job state it approved.
    pub revision: u64,
}

/// One page of [`JobStore::reconcile_expired`].
///
/// `expired` holds the leases revoked on this page; `next_cursor` is the
/// scan position to pass as `cursor` for the next page (`None` = done). The
/// cursor advances over *scanned* Running jobs, not only revoked ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcilePage {
    pub expired: Vec<ExpiredJob>,
    pub next_cursor: Option<WorkId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpiredJob {
    pub work_id: WorkId,
    pub expired_lease: Lease,
    pub reclaimed_at: Timestamp,
    pub retry_scheduled_for: Option<Timestamp>,
}

/// Redacted lifecycle notification emitted after a durable job mutation.
///
/// This deliberately contains no input, outcome payload, lease, worker
/// identity, or authority data. Consumers may use it to advance an event
/// cursor or wake a bounded transport without becoming a second source of
/// truth for job state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLifecycleEvent {
    pub work_id: WorkId,
    pub state: JobState,
    pub revision: u64,
}

/// Composition-boundary publication hook for durable lifecycle events.
pub trait JobEventSink: Send + Sync {
    fn publish(&self, event: JobLifecycleEvent);
}

#[derive(Debug, Default)]
pub struct NoopJobEventSink;

impl JobEventSink for NoopJobEventSink {
    fn publish(&self, _event: JobLifecycleEvent) {}
}

// Unix source identity is the live device/inode associated with the opened
// capability. Holding that descriptor prevents inode reuse. The pathname
// check is only a conservative retirement check, never the source of data.
#[cfg(unix)]
fn source_identity(source:&RecordStore<StoredJob>)->Option<(u64,u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta=source.root_dir().try_clone().ok()?.into_std_file().metadata().ok()?;
    meta.is_dir().then_some((meta.dev(),meta.ino()))
}
#[cfg(unix)]
fn same_source_root(a:&RecordStore<StoredJob>,b:&RecordStore<StoredJob>)->bool {
    source_identity(a).is_some_and(|id|source_identity(b)==Some(id))
}
#[cfg(unix)]
fn source_root_current(root:&Path,source:&RecordStore<StoredJob>)->bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(root).ok().is_some_and(|meta|
        meta.is_dir() && source_identity(source)==Some((meta.dev(),meta.ino())))
}
// Preserve non-Unix legacy worker behavior. The Unix-only bounded source
// route must not be enabled without an equivalent physical identity check.
#[cfg(not(unix))]
fn source_root_current(_root:&Path,_source:&RecordStore<StoredJob>)->bool {true}
#[cfg(not(unix))]
fn same_source_root(_a:&RecordStore<StoredJob>,_b:&RecordStore<StoredJob>)->bool {true}

/// File-backed job records. Lock granularity is one job, allowing unrelated
/// workers to claim or finish different jobs concurrently.
pub struct JobStore {
    root: PathBuf,
    event_sink: Arc<dyn JobEventSink>,
    driver_pins: observations::DriverPins,
    driver_starts: observations::DriverStarts,
}

impl JobStore {
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.join("jobs"),
            event_sink: Arc::new(NoopJobEventSink),
            driver_pins: Default::default(),
            driver_starts: Default::default(),
        }
    }

    /// Constructs a store with a composition-provided lifecycle publisher.
    /// Publication happens only after the record has been durably replaced;
    /// sink behavior can never change the mutation result.
    #[must_use]
    pub fn new_with_event_sink(root: &Path, event_sink: Arc<dyn JobEventSink>) -> Self {
        Self {
            root: root.join("jobs"),
            event_sink,
            driver_pins: Default::default(),
            driver_starts: Default::default(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reads declined WorkDriver proposal IDs for the authenticated local TUI
    /// operator and its trusted tenant/workspace. These entries suppress only
    /// automatic discovery prompts and carry no authority to admit work.
    /// Call on a blocking thread.
    ///
    /// # Errors
    /// Invalid principal, malformed sidecar or filesystem error.
    pub fn read_work_driver_declines(
        &self,
        principal: &Principal,
        tenant: &TenantId,
        workspace: &WorkspaceId,
    ) -> SessionStoreResult<Vec<WorkId>> {
        let scope = work_driver_decline_scope(principal, tenant, workspace)?;
        match self.existing_store()? {
            Some(store) => load_work_driver_declines(&store, &scope),
            None => Ok(Vec::new()),
        }
    }

    /// Remembers one explicit negative response for the given proposal revision.
    /// The caller provides the authenticated principal and trusted workspace
    /// from the prompt. Concurrent writers merge under the existing exclusive
    /// store lock. Adding an entry beyond the limit evicts the oldest one.
    /// Call on a blocking thread.
    ///
    /// # Errors
    /// Invalid principal/proposal, contended lock after bounded retries,
    /// malformed sidecar or filesystem error.
    pub fn record_work_driver_decline(
        &self,
        principal: &Principal,
        tenant: &TenantId,
        workspace: &WorkspaceId,
        proposal: &WorkId,
    ) -> SessionStoreResult<()> {
        let scope = work_driver_decline_scope(principal, tenant, workspace)?;
        let proposal_digest = proposal
            .as_str()
            .strip_prefix("work-driver-")
            .and_then(|digest| digest.parse::<ContentDigest>().ok());
        if proposal_digest.is_none() {
            return Err(SessionStoreError::UnsafeJobPath(
                proposal.as_str().to_owned(),
            ));
        }
        let store = self.store()?;
        let mut attempt = 0;
        let _lock = loop {
            match store.lock(&scope) {
                Ok(lock) => break lock,
                Err(StoreError::Contended { .. }) if attempt < HOLD_LOCK_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(HOLD_LOCK_RETRY_PAUSE * attempt);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let mut declines = load_work_driver_declines(&store, &scope)?;
        declines.retain(|id| id != proposal);
        declines.push(proposal.clone());
        let overflow = declines.len().saturating_sub(MAX_WORK_DRIVER_DECLINES);
        drop(declines.drain(..overflow));
        let bytes = serde_json::to_vec(&declines)?;
        store.write_sidecar_checked(WORK_DRIVER_DECLINES_KIND, &scope, &bytes, || Ok(()))
    }

    /// Checks whether an admitted WorkDriver job needs host launch validation.
    /// Either sidecar requires the check, including a partial preparation. The
    /// host alone can validate the binding. This returns no route data.
    ///
    /// # Errors
    /// Unsafe IDs, unavailable stores or unreadable sidecars.
    pub fn has_work_driver_launch_metadata(&self, work_id: &WorkId) -> SessionStoreResult<bool> {
        let id = validate_id(work_id.as_str())?;
        let store = self
            .existing_store()?
            .ok_or_else(|| SessionStoreError::JobNotFound {
                work_id: work_id.clone(),
            })?;
        Ok(store.read_sidecar(WORK_DRIVER_LAUNCHES, id)?.is_some()
            || store
                .read_sidecar(WORK_DRIVER_PERSONAL_ROUTES, id)?
                .is_some())
    }

    /// Exclude personal or ambiguous launches before projecting a stored job
    /// into a generic profile overview. Does not authorize a caller or return
    /// route data. The caller still enforces tenant and capability checks.
    ///
    /// # Errors
    /// Unsafe IDs, unavailable stores or unreadable launch metadata.
    pub fn is_ordinary_profile_job(&self, record: &StoredJob) -> SessionStoreResult<bool> {
        self.is_ordinary_profile_job_at(record,None)
    }

    fn is_ordinary_profile_job_at(&self,record:&StoredJob,
        opened:Option<&RecordStore<StoredJob>>)->SessionStoreResult<bool> {
        let kind = match &record.job.kind {
            harw_job_core::JobKind::Custom(name) => name.as_str(),
            _ => return Ok(true),
        };
        if !matches!(kind, "intent_cycle" | "work_driver") {
            return Ok(true);
        }
        let Some(input) = record.input.as_object() else {
            return Ok(false);
        };
        // Same presence rule as the Intent Cycle launcher, including null.
        if input.contains_key("personal_execution") {
            return Ok(false);
        }
        let id = validate_id(record.job.id.as_str())?;
        let reopened;
        let store=match opened {
            Some(store)=>store,
            None=>{
                reopened=self.existing_store()?.ok_or_else(||SessionStoreError::JobNotFound{
                    work_id:record.job.id.clone(),
                })?;
                &reopened
            }
        };
        if kind == "intent_cycle" {
            // Preparation precedes admission. A missing input marker alone
            // cannot make a partially prepared personal cycle public.
            return Ok(store.read_sidecar("personal-intent-cycles", id)?.is_none()
                && store.read_sidecar("personal-cycle-launches", id)?.is_none());
        }
        if store
            .read_sidecar(WORK_DRIVER_PERSONAL_ROUTES, id)?
            .is_some()
        {
            return Ok(false);
        }
        let Ok(admitted) = input
            .get("admitted_launch_digest")
            .map(|value| serde_json::from_value::<ContentDigest>(value.clone()))
            .transpose()
        else {
            return Ok(false);
        };
        let Some(binding) = store.read_sidecar(WORK_DRIVER_LAUNCHES, id)? else {
            // A legacy proposal with both sidecars lost is ambiguous. Direct
            // jobs with worker-generated IDs need no launch sidecar.
            let proposal = id
                .strip_prefix("work-driver-")
                .is_some_and(|suffix| suffix.parse::<ContentDigest>().is_ok());
            return Ok(admitted.is_none() && !proposal);
        };
        // Ordinary launches bind one workspace digest. Personal ones append
        // a second digest for the route, even if its sidecar was later lost.
        Ok(binding.len() == 32 && admitted.is_none_or(|pin| pin == ContentDigest::of(&binding)))
    }

    /// Validate an ordinary prepared launch before the job exists. This
    /// fallback is for a local TUI host with a launcher and no additional
    /// activity filter. Personal routes always need their host predicate.
    ///
    /// # Errors
    /// Unsafe IDs or unreadable launch metadata.
    pub fn prepared_local_work_driver(
        &self,
        work: &WorkId,
        canonical_root: &Path,
    ) -> SessionStoreResult<bool> {
        let id = validate_id(work.as_str())?;
        if !id
            .strip_prefix("work-driver-")
            .is_some_and(|s| s.parse::<ContentDigest>().is_ok())
        {
            return Ok(false);
        }
        let Some(store) = self.existing_store()? else {
            return Ok(false);
        };
        if store
            .read_sidecar(WORK_DRIVER_PERSONAL_ROUTES, id)?
            .is_some()
        {
            return Ok(false);
        }
        Ok(store.read_sidecar(WORK_DRIVER_LAUNCHES, id)?.as_deref()
            == Some(
                work_driver_workspace_digest(canonical_root)
                    .as_bytes()
                    .as_slice(),
            ))
    }

    /// Commit to the launcher's immutable workspace binding, which also
    /// covers the exact Personal UIA origin when present. The host must still
    /// verify both sidecars and its current authority. A fresh direct enqueue
    /// may precede creation of the store.
    ///
    /// # Errors
    /// Unsafe IDs, unreadable metadata or a partial Personal UIA preparation.
    pub fn work_driver_launch_digest(
        &self,
        work_id: &WorkId,
    ) -> SessionStoreResult<Option<ContentDigest>> {
        let id = validate_id(work_id.as_str())?;
        let Some(store) = self.existing_store()? else {
            return Ok(None);
        };
        if let Some(binding) = store.read_sidecar(WORK_DRIVER_LAUNCHES, id)? {
            return Ok(Some(ContentDigest::of(&binding)));
        }
        if store
            .read_sidecar(WORK_DRIVER_PERSONAL_ROUTES, id)?
            .is_some()
        {
            return Err(SessionStoreError::CorruptJob {
                work_id: work_id.clone(),
                detail: "WorkDriver personal origin lacks a launch binding".into(),
            });
        }
        Ok(None)
    }

    /// Reads a WorkDriver checkpoint for observation, without claiming it.
    /// This snapshot never grants authority to resume execution.
    ///
    /// # Errors
    /// Unsafe IDs, malformed filesystem entries or I/O errors.
    pub fn read_work_driver_state(&self, work_id: &WorkId) -> SessionStoreResult<Option<Vec<u8>>> {
        validate_id(work_id.as_str())?;
        match self.existing_store()? {
            Some(store) => store
                .read_sidecar("work_driver", work_id.as_str())
                .map_err(Into::into),
            None => Ok(None),
        }
    }

    /// Reads a WorkDriver checkpoint while holding its current live claim.
    /// This read does not renew or publish anything. The guard is released
    /// after reading; later effects need their own admission and lease window,
    /// and publication must use [`Self::write_work_driver_state`].
    /// Blocking: call from a blocking worker, never across a model await.
    ///
    /// # Errors
    /// Lease validation failures or errors from [`Self::read_work_driver_state`].
    pub fn read_claimed_work_driver_state(
        &self,
        token: &LeaseToken,
    ) -> SessionStoreResult<Option<Vec<u8>>> {
        let (store, _row, held) = self.lock_live_claim_read(token)?;
        // Read from the same opened store under the existing job lock,
        // using only its current deadline.
        let state = store.read_sidecar("work_driver", token.work_id.as_str())?;
        held.still_live()?;
        Ok(state)
    }

    /// Compare a single exact live record without renewing it. The predicate
    /// runs once under the original per-ID lock, with the current lease's
    /// existing deadline checked again before returning true or false. It
    /// must be a short read-only comparison: no external effects, store
    /// reentry or model invocation. This grants no authority for later work.
    /// Blocking: call on a blocking worker, never the async reactor.
    ///
    /// # Errors
    /// Invalid or expired claim, contention or I/O errors; no predicate is
    /// called after a failed fence acquisition.
    pub fn check_live_claim_snapshot(
        &self, token: &LeaseToken, compare: impl FnOnce(&StoredJob) -> bool,
    ) -> SessionStoreResult<bool> {
        let (_store, row, held) = self.lock_live_claim_read(token)?;
        let result = compare(&row);
        held.still_live()?;
        Ok(result)
    }

    // Private read owner: it cannot be confused with the renewed publication
    // guard exposed by hold_live_lease. Retries concern acquisition only;
    // a caller's comparison is never retried after execution.
    fn lock_live_claim_read(&self, token: &LeaseToken)
        -> SessionStoreResult<(Arc<RecordStore<StoredJob>>, StoredJob, JobLeaseGuard)> {
        let store=Arc::new(self.existing_store()?.ok_or_else(||SessionStoreError::JobNotFound{
            work_id:token.work_id.clone(),
        })?);
        let (row,held)=self.lock_live_claim_read_in(&store,token)?;
        Ok((store,row,held))
    }

    // Same physical capability throughout acquisition, read and fence.
    // The prospective bounded source route will separately replace the
    // ordinary unbounded load and layout-creating lock.
    fn lock_live_claim_read_in(&self,store:&Arc<RecordStore<StoredJob>>,token:&LeaseToken)
        ->SessionStoreResult<(StoredJob,JobLeaseGuard)> {
        let id = validate_id(token.work_id.as_str())?;
        let mut attempt = 0_u32;
        loop {
            if !source_root_current(self.root(),store) {
                return Err(SessionStoreError::JobClaimChanged{work_id:token.work_id.clone()});
            }
            let lock = match store.lock(id) {
                Ok(lock) => lock,
                Err(StoreError::Contended { .. }) if attempt < HOLD_LOCK_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(HOLD_LOCK_RETRY_PAUSE * attempt);
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let mut row = store.load(id)?;
            if mechanics::is_terminal(row.job.state) {
                return Err(SessionStoreError::JobAlreadyTerminal {
                    work_id: token.work_id.clone(), state: row.job.state,
                });
            }
            let deadline = mechanics::verify_lease(&mut row, token, Timestamp::now())?.expires_at;
            let held = JobLeaseGuard { _lock: lock, source:Arc::clone(store), root:self.root.clone(),
                root_retired:std::sync::atomic::AtomicBool::new(false),
                work_id: token.work_id.clone(), deadline };
            held.still_live()?;
            return Ok((row, held));
        }
    }

    /// Atomically publishes a WorkDriver checkpoint under the current claim.
    /// Holds the job record lock (excluding reclaim/cancel) through temp sync,
    /// final deadline validation, rename and directory sync. Old/expired
    /// tokens cannot overwrite a newer claim's checkpoint. As with the cycle
    /// store, the wall clock can advance between the final check and rename;
    /// the lock prevents claim replacement, not passage of time. Existing JSON
    /// checkpoint bytes remain compatible. This is neither checkpoint CAS
    /// nor a transaction with external worker effects or the Plan store.
    /// Blocking: call from a blocking worker.
    ///
    /// # Errors
    /// Lease validation failures, unsafe IDs or I/O errors. A directory-sync
    /// error may occur after publication; never assume such a write did not run.
    pub fn write_work_driver_state(
        &self,
        token: &LeaseToken,
        bytes: &[u8],
    ) -> SessionStoreResult<()> {
        self.write_work_driver_state_checked(token, bytes, || Ok(()))
    }

    // Shared publication path; the private hook makes lock lifetime testable
    // at the exact post-sync commit boundary without sleeps or timing races.
    fn write_work_driver_state_checked(
        &self,
        token: &LeaseToken,
        bytes: &[u8],
        before_publish: impl FnOnce() -> SessionStoreResult<()>,
    ) -> SessionStoreResult<()> {
        let held = self.hold_live_lease(token)?;
        held.source
            .write_sidecar_checked("work_driver", token.work_id.as_str(), bytes, || {
                before_publish()?;
                held.still_live()
            })
    }

    /// Persists a server-resolved job request. Existing work IDs are never
    /// overwritten, even if an earlier record has reached a terminal state.
    pub fn admit(&self, record: &StoredJob) -> SessionStoreResult<()> {
        use harw_job_core::job::ReviewRoute;
        // A quarantined one-shot request may already have reached the worker.
        // Never reinterpret its absence as permission to use that review again.
        if matches!(record.job.kind.review_route(), ReviewRoute::AssignedRead
            | ReviewRoute::PythonReviewed | ReviewRoute::FrontendProjection)
        {
            if record.job.state != harw_job_core::JobState::Ready || record.revision != 0
                || record.lease.is_some() || record.lease_epoch != 0 || record.job.attempts != 0
                || record.completion.is_some() || record.cancellation.is_some()
                || record.job.usage != harw_job_core::BudgetUsage::default()
            {
                return Err(SessionStoreError::JobClaimChanged { work_id: record.job.id.clone() });
            }
            return self.store()?.create_once(record).map_err(SessionStoreError::from);
        }
        // A quarantined driver may already have durable observations even if
        // its checkpoint or final job outcome was never published.
        if observations::driver_candidate(record) {
            return self.store()?.create_once(record).map_err(SessionStoreError::from);
        }
        // F-179: atomar und ohne Überschreiben — ein Absturz hinterlässt nie
        // eine halbe Datei, ein paralleler Eintrag wird nie ersetzt.
        self.store()?
            .create(record)
            .map_err(SessionStoreError::from)
    }

    /// Narrow checked creation for a fresh direct WorkDriver admission.
    /// The trusted caller still owns tenant, intent, human review and policy;
    /// the predicate must recheck that authority at the final publish point.
    /// Not a claim or execution grant. No launched, personal, released or
    /// recovered row is admitted by this route. Ordinary admit is unchanged.
    /// # Errors
    /// Changed authority, non-direct row, conflicting metadata, collision,
    /// quarantined record or I/O error (which can follow publication).
    pub fn admit_direct_work_driver_checked(&self, record: &StoredJob,
        commit_ok: impl FnOnce() -> bool) -> SessionStoreResult<()> {
        self.admit_direct_work_driver_checked_report(record, commit_ok)
            .map_err(|failure| failure.error)
    }

    /// The hosted admission path must distinguish a refusal before the link
    /// from unconfirmed publication and an already-synced record. No failure
    /// is an original turn observation or permission to submit again.
    /// # Errors
    /// Same checks as checked admission, with the actual publication stage.
    pub fn admit_direct_work_driver_checked_report(&self, record: &StoredJob,
        commit_ok: impl FnOnce() -> bool)
        -> Result<(), CheckedCreateFailure<SessionStoreError>> {
        let refused = || SessionStoreError::JobClaimChanged { work_id: record.job.id.clone() };
        let before_link = |error| CheckedCreateFailure { stage: CheckedCreateStage::BeforeLink, error };
        if !matches!(&record.job.kind, harw_job_core::JobKind::Custom(kind) if kind == "work_driver")
            || record.job.state != JobState::Ready || record.revision != 0
            || record.lease.is_some() || record.lease_epoch != 0 || record.job.attempts != 0
            || record.completion.is_some() || record.cancellation.is_some()
            || record.job.usage != harw_job_core::BudgetUsage::default()
            || !record.input.is_object()
            || ["work_kind", "personal_execution", "admitted_launch_digest", "project_observation_origin"]
                .iter().any(|key| record.input.get(*key).is_some())
        { return Err(before_link(refused())); }
        let store = self.store().map_err(before_link)?;
        store.create_once_checked_report(record, || {
            // Read only from this exact opened store, under the ID lock.
            // Never reopen the job or acquire its lock within the predicate.
            let id = record.job.id.as_str();
            if !matches!(driver_launch_origin(record, &store)?, DriverLaunch::Direct)
                || store.read_sidecar("work_driver", id)?.is_some()
                || store.read_sidecar(APPROVALS_KIND, id)?.is_some()
                || !commit_ok()
            { return Err(refused()); }
            Ok(())
        })
    }

    /// Pure commitment to the immutable job-owned review admission. This
    /// does not authorize or renew the row; trusted callers must compare it
    /// against an actual live claim from this store. Keep native paths and
    /// raw job inputs on the host side.
    pub fn job_owned_review_scope(&self, row: &StoredJob) -> SessionStoreResult<ContentDigest> {
        Ok(ContentDigest::of(&serde_json::to_vec(&(
            "harw.job-owned-command-scope/v1", self.root(), &row.job.id, row.submitted_at,
            &row.scope, &row.input, &row.job.kind, &row.job.budget, &row.job.retry,
        ))?))
    }

    pub fn get(&self, work_id: &WorkId) -> SessionStoreResult<StoredJob> {
        validate_id(work_id.as_str())?;
        match self.existing_store()? {
            Some(store) => store
                .load(work_id.as_str())
                .map_err(SessionStoreError::from),
            None => Err(SessionStoreError::JobNotFound {
                work_id: work_id.clone(),
            }),
        }
    }

    /// Protect one short endpoint admission with the live job record lock
    /// without renewing the lease or rewriting the record.
    pub fn with_admitted_endpoint_attempt<T>(
        &self,
        work_id: &WorkId,
        attempt: u32,
        lease_epoch: u64,
        commitment: ContentDigest,
        effect: impl FnOnce(&StoredJob) -> T,
    ) -> SessionStoreResult<Option<T>> {
        let id = validate_id(work_id.as_str())?;
        let Some(store) = self.existing_store()? else {
            return Ok(None);
        };
        let _lock = store.lock(id)?;
        let record = store.load(id)?;
        if !record.admits_endpoint_attempt(attempt, lease_epoch, commitment, Timestamp::now()) {
            return Ok(None);
        }
        Ok(Some(effect(&record)))
    }

    /// Lists an eventually-consistent snapshot. Point mutations take a
    /// per-record lock; list readers deliberately do not serialize every job.
    pub fn list(&self, query: &JobListQuery) -> SessionStoreResult<JobPage> {
        let Some(store) = self.existing_store()? else {
            return Ok(JobPage {
                jobs: Vec::new(),
                next_cursor: None,
            });
        };
        let page = store.list(
            query.cursor.as_ref().map(WorkId::as_str),
            query.limit,
            |record| {
                query
                    .states
                    .as_ref()
                    .is_none_or(|states| states.contains(&record.job.state))
                    && query.holder.as_ref().is_none_or(|holder| {
                        record.lease.as_ref().map(|lease| &lease.holder) == Some(holder)
                    })
            },
        )?;
        Ok(JobPage {
            jobs: page.records,
            next_cursor: page.next_cursor.map(WorkId::from_str),
        })
    }

    /// Atomically acquires a new fenced lease for a Ready, eligible job.
    pub fn claim(&self, work_id: &WorkId, request: &ClaimRequest) -> SessionStoreResult<JobClaim> {
        self.claim_select(work_id, request, None, || Ok(()))
    }

    /// Acquire a lease only if the caller's authorized durable record still
    /// matches under the same lock that establishes the lease.
    pub fn claim_exact(
        &self,
        expected: &StoredJob,
        request: &ClaimRequest,
    ) -> SessionStoreResult<JobClaim> {
        self.claim_select(&expected.job.id, request, Some(expected), || Ok(()))
    }

    /// Validate a worker's launch and shutdown fence again at publication.
    /// A partially prepared personal cycle must never fall back to a
    /// generic worker. Dedicated personal cycles use their own entry.
    ///
    /// # Errors
    /// Refuses a changed job, abandoned launch, ambiguous cycle, or
    /// unreadable metadata.
    pub fn claim_worker_exact(
        &self,
        expected: &StoredJob,
        request: &ClaimRequest,
        still_current: impl FnOnce() -> bool,
    ) -> SessionStoreResult<JobClaim> {
        if request.lease_ttl<=SignedDuration::ZERO{return Err(SessionStoreError::InvalidJobLeaseTtl);}
        let source=self.store()?;
        self.claim_worker_exact_in(&source,expected,request,still_current)
    }

    fn claim_worker_exact_in(&self,source:&RecordStore<StoredJob>,expected:&StoredJob,
        request:&ClaimRequest,still_current:impl FnOnce()->bool)->SessionStoreResult<JobClaim> {
        self.claim_select_in(source,&expected.job.id,request,Some(expected),||{
            let cycle = matches!(&expected.job.kind, harw_job_core::JobKind::Custom(name) if name == "intent_cycle");
            if (cycle && !self.is_ordinary_profile_job_at(expected,Some(source))?) || !still_current() {
                return Err(SessionStoreError::JobClaimChanged {
                    work_id: expected.job.id.clone(),
                });
            }
            Ok(())
        })
    }

    /// Same exact worker claim and shutdown/launch fence, with an opaque
    /// in-process proof that it was actually issued by this store. Do not
    /// mint this from get(), renew(), recovery or a deserialized claim.
    pub fn claim_worker_exact_issued(
        self:&Arc<Self>,
        expected:&StoredJob,
        request:&ClaimRequest,
        still_current:impl FnOnce()->bool,
    )->SessionStoreResult<IssuedWorkerClaim> {
        let job_policy_scope = matches!(&expected.job.kind, harw_job_core::JobKind::Custom(kind) if kind=="work_driver")
            .then(|| self.job_owned_review_scope(expected).ok()).flatten();
        if request.lease_ttl<=SignedDuration::ZERO{return Err(SessionStoreError::InvalidJobLeaseTtl);}
        let source=Arc::new(self.store()?);
        let claim=self.claim_worker_exact_in(&source,expected,request,still_current)?;
        Ok(IssuedWorkerClaim {store:Arc::downgrade(self),source,claim,
            startup_taken: std::sync::atomic::AtomicBool::new(false),
            startup_live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            job_policy_taken: std::sync::atomic::AtomicBool::new(false),job_policy_scope})
    }

    /// Read the original immutable observation from this ledger after a
    /// restart. Never upgrade legacy success rows, or return lease secrets.
    pub fn verified_assigned_read(&self, id: &WorkId) -> SessionStoreResult<StoredJob> {
        let record = self.get(id)?;
        if record.job.id != *id || !record.verified_assigned_read_at(Timestamp::now()) {
            return Err(SessionStoreError::JobCompletionRefused { work_id: id.clone() });
        }
        Ok(record)
    }

    /// Claim the exact new record. No ready queue worker can consume this job.
    pub fn claim_assigned_read_exact(
        &self, expected: &StoredJob, request: &ClaimRequest,
    ) -> SessionStoreResult<JobClaim> {
        let work_id = &expected.job.id;
        let (claim, revision) = self.store()?.update_locked_checked(
            work_id.as_str(),
            |record| {
                if &*record != expected || request.now > Timestamp::now() {
                    return Err(SessionStoreError::JobClaimChanged { work_id: work_id.clone() });
                }
                let claim = mechanics::claim_assigned_read(record, &request.worker_id,
                    request.lease_ttl, Timestamp::now(), WorkId::new().as_str().to_owned())?;
                Ok((claim, record.revision))
            },
            || Ok::<_, SessionStoreError>(()),
        )?;
        self.publish(JobLifecycleEvent { work_id: work_id.clone(), state: claim.job.state, revision });
        Ok(claim)
    }

    /// Under the job lock only check the live monotone grant fence and clock.
    pub fn complete_assigned_read_checked(
        &self,
        work_id: &WorkId,
        request: &CompleteRequest,
        publish: impl FnOnce(Timestamp) -> bool,
    ) -> SessionStoreResult<JobCompletion> {
        if request.token.work_id != *work_id {
            return Err(SessionStoreError::LeaseTokenMismatch {
                work_id: work_id.clone(),
            });
        }
        let deadline = std::cell::Cell::new(Timestamp::MIN);
        let (completion, revision) = self.store()?.update_locked_checked(
            work_id.as_str(),
            |record| {
                // A successful completion consumes the lease.
                if let Some(lease) = &record.lease {
                    deadline.set(lease.expires_at);
                }
                let completion = mechanics::complete_assigned_read(
                    record,
                    &request.token,
                    request.completed_at,
                    request.outcome.clone(),
                )?;
                Ok((completion, record.revision))
            },
            || {
                if request.completed_at > Timestamp::now() || Timestamp::now() >= deadline.get()
                    || !publish(deadline.get()) || Timestamp::now() >= deadline.get()
                {
                    return Err(SessionStoreError::JobCompletionRefused {
                        work_id: work_id.clone(),
                    });
                }
                Ok(())
            },
        )?;
        self.publish(JobLifecycleEvent {
            work_id: work_id.clone(),
            state: mechanics::outcome_state(&request.outcome),
            revision,
        });
        Ok(completion)
    }

    fn claim_select(
        &self,
        work_id: &WorkId,
        request: &ClaimRequest,
        expected: Option<&StoredJob>,
        before_publish: impl FnOnce() -> SessionStoreResult<()>,
    ) -> SessionStoreResult<JobClaim> {
        if request.lease_ttl <= SignedDuration::ZERO {
            return Err(SessionStoreError::InvalidJobLeaseTtl);
        }
        let source=self.store()?;
        self.claim_select_in(&source,work_id,request,expected,before_publish)
    }

    fn claim_select_in(&self,source:&RecordStore<StoredJob>,work_id:&WorkId,
        request:&ClaimRequest,expected:Option<&StoredJob>,
        before_publish:impl FnOnce()->SessionStoreResult<()>)->SessionStoreResult<JobClaim> {
        if request.lease_ttl <= SignedDuration::ZERO {
            return Err(SessionStoreError::InvalidJobLeaseTtl);
        }
        let check_source=||{
            source_root_current(self.root(),source).then_some(())
                .ok_or_else(||SessionStoreError::JobClaimChanged{work_id:work_id.clone()})
        };
        check_source()?;
        let acquire = |record: &mut StoredJob| {
            if expected.is_some_and(|expected| expected != &*record) {
                return Err(SessionStoreError::JobClaimChanged {
                    work_id: work_id.clone(),
                });
            }
            check_source()?;
            let release = self.driver_claim_release(source,record, request.now)?;
            let nonce = WorkId::new().as_str().to_owned();
            let claim = mechanics::claim(
                record,
                &request.worker_id,
                request.lease_ttl,
                request.now,
                nonce,
            )?;
            if let Some(release) = release {
                // Both the staged and plain forms describe the same durable
                // Ready release if the claim itself fails before its rename.
                source.write_sidecar_checked::<SessionStoreError>(
                    APPROVALS_KIND,
                    work_id.as_str(),
                    &release,
                    ||check_source(),
                )?;
            }
            Ok((claim, record.revision))
        };
        let (claim, revision) = source.update_locked_checked(work_id.as_str(),acquire,||{
            before_publish()?;
            check_source()
        })?;
        // Observe the actual committed claim before publishing or handing it
        // out. Losing a race only removes continuity, never a successful claim.
        if revision == 1 {
            let _ = self.observe_driver_start(source,&claim);
        }
        self.publish(JobLifecycleEvent {
            work_id: claim.job.id.clone(),
            state: claim.job.state,
            revision,
        });
        Ok(claim)
    }

    pub fn renew(&self, request: &RenewalRequest) -> SessionStoreResult<Lease> {
        let work_id = request.token.work_id.clone();
        self.with_locked(&work_id, |record| {
            mechanics::renew(record, &request.token, request.now).map_err(SessionStoreError::from)
        })
    }

    /// Persists the running job's budget usage under the current lease.
    ///
    /// Fenced like [`JobStore::renew`]: only the holder of the current,
    /// non-expired lease may record usage, so a stale worker can never
    /// overwrite the usage of a reclaimed attempt. Usage is monotonic; a
    /// regression is rejected with [`SessionStoreError::JobRuntime`] and
    /// writes nothing. Returns the usage that is stored after the call.
    /// Publishes no lifecycle event, because the job state does not change.
    pub fn record_usage(
        &self,
        work_id: &WorkId,
        token: &LeaseToken,
        usage: &BudgetUsage,
    ) -> SessionStoreResult<BudgetUsage> {
        if token.work_id != *work_id {
            return Err(SessionStoreError::LeaseTokenMismatch {
                work_id: work_id.clone(),
            });
        }
        self.with_locked(work_id, |record| {
            mechanics::record_usage(record, token, usage, Timestamp::now())
                .map_err(SessionStoreError::from)
        })
    }

    /// Renews the lease of `token` durably, takes the job's per-record lock,
    /// verifies under it that `token` is still the current, non-expired
    /// lease, and returns a [`JobLeaseGuard`] that keeps the lock until it is
    /// dropped and knows the lease's deadline.
    ///
    /// 1. **Renew**: the same fenced [`mechanics::renew`] the heartbeat uses
    ///    ([`JobStore::renew`]), after the terminal-state check of
    ///    [`JobStore::record_usage`]. The lease's `expires_at` moves to
    ///    `now + ttl` and is persisted, so the protected commit starts with a
    ///    fresh, bounded window instead of whatever was left — a hold taken
    ///    just before expiry does not inherit a few milliseconds.
    /// 2. **Hold and re-verify**: the lock is taken and the record re-read
    ///    under it; a cancellation or reclaim that slipped in between the
    ///    renewal and the lock is seen here and refused. The deadline is the
    ///    `expires_at` read under the lock.
    ///
    /// While the guard lives, the lease can be neither replaced nor renewed,
    /// so a caller that commits *while* holding it and checks
    /// [`JobLeaseGuard::still_live`] right before publishing commits under a
    /// lease that is current and unexpired at that moment. What remains is
    /// the time between that final check and the caller's atomic publish
    /// (microseconds to an fsync), bounded by the renewed TTL. Lock order for
    /// such callers: this job lock first, then their own record lock (the
    /// intent-cycle store); never the other way round.
    ///
    /// A contended lock (typically the holder's own heartbeat renewing at
    /// the same moment) is retried `HOLD_LOCK_RETRIES` (5) times with a
    /// growing pause, so a live lease does not look dead. Blocking (it
    /// sleeps between retries); call it from a blocking thread. Publishes no
    /// lifecycle event (the job state does not change).
    ///
    /// # Errors
    /// [`SessionStoreError::JobNotFound`],
    /// [`SessionStoreError::JobAlreadyTerminal`],
    /// [`SessionStoreError::LeaseTokenMismatch`] (no lease, another nonce or
    /// epoch), [`SessionStoreError::JobLeaseExpired`] (nothing is renewed
    /// then), [`SessionStoreError::JobLockContended`] once the retries are
    /// used up, or a read/write error. The lock is released on every error.
    pub fn hold_live_lease(&self, token: &LeaseToken) -> SessionStoreResult<JobLeaseGuard> {
        self.hold_live_lease_inner(token, None).map(|(guard, _)| guard)
    }

    /// Consume the issued worker handoff in the same initial fenced lease
    /// hold the runner already requires. The exact publication and readback
    /// can credit one startup transition to a pre-existing observer, but
    /// never create it or add a journal entry. Ordinary holds do not do so.
    ///
    /// # Errors
    /// Foreign original store, wrong TTL, or any error of hold_live_lease.
    pub fn hold_prepared_worker_start(
        &self, prepared: PreparedWorkerStart, lease_ttl: SignedDuration,
    ) -> SessionStoreResult<(JobLeaseGuard, JobClaim)> {
        let original = prepared.original;
        let token = &original.token;
        if prepared.store.upgrade().is_none_or(|owner| !std::ptr::eq(owner.as_ref(), self))
            || original.lease.ttl != lease_ttl
        {
            return Err(SessionStoreError::LeaseTokenMismatch { work_id: token.work_id.clone() });
        }
        let live = prepared.live.upgrade().filter(|live|
            live.load(std::sync::atomic::Ordering::Acquire))
            .ok_or_else(|| SessionStoreError::JobClaimChanged { work_id: token.work_id.clone() })?;
        let source=prepared.source.upgrade().ok_or_else(||SessionStoreError::JobClaimChanged{
            work_id:token.work_id.clone(),
        })?;
        if !source_root_current(self.root(),&source) {
            live.store(false,std::sync::atomic::Ordering::Release);
            return Err(SessionStoreError::JobClaimChanged{work_id:token.work_id.clone()});
        }
        let (held, row) = self.hold_live_lease_inner(token, Some((&original, live.as_ref(),&source)))?;
        let lease = row.lease.ok_or_else(|| SessionStoreError::LeaseTokenMismatch {
            work_id: token.work_id.clone(),
        })?;
        if lease.ttl != lease_ttl || !lease.matches_token(token) || row.scope != original.scope {
            return Err(SessionStoreError::LeaseTokenMismatch { work_id: token.work_id.clone() });
        }
        held.still_live()?;
        if !live.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SessionStoreError::JobClaimChanged { work_id: token.work_id.clone() });
        }
        Ok((held, JobClaim { job: row.job, scope: row.scope, lease, token: token.clone() }))
    }

    fn hold_live_lease_inner(&self, token: &LeaseToken, startup: Option<(&JobClaim, &std::sync::atomic::AtomicBool,&Arc<RecordStore<StoredJob>>)>)
        -> SessionStoreResult<(JobLeaseGuard, StoredJob)> {
        let id = validate_id(token.work_id.as_str())?;
        let mut attempt = 0_u32;
        loop {
            match self.renew_and_hold(id, token, startup) {
                Err(SessionStoreError::JobLockContended { .. }) if attempt < HOLD_LOCK_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(HOLD_LOCK_RETRY_PAUSE * attempt);
                }
                other => return other,
            }
        }
    }

    // Ein Versuch von `hold_live_lease`: erneuern (persistiert), dann sperren
    // und unter der Sperre erneut prüfen.
    fn renew_and_hold(&self, id: &str, token: &LeaseToken, startup: Option<(&JobClaim, &std::sync::atomic::AtomicBool,&Arc<RecordStore<StoredJob>>)>)
        -> SessionStoreResult<(JobLeaseGuard, StoredJob)> {
        // Keep the same opened capability directory for the mutation and
        // readback. A retry or failed sync cannot manufacture a continuity step.
        let source=match startup {
            Some((_,_,source))=>Arc::clone(source),
            None=>Arc::new(self.store()?),
        };
        let store=source.as_ref();
        let current_startup = || {
            if !source_root_current(self.root(),store) {
                if let Some((_,live,_))=startup {live.store(false,std::sync::atomic::Ordering::Release);}
                return Err(SessionStoreError::JobClaimChanged {work_id:token.work_id.clone()});
            }
            if startup.is_some_and(|(_,live,_)| !live.load(std::sync::atomic::Ordering::Acquire)) {
                return Err(SessionStoreError::JobClaimChanged { work_id: token.work_id.clone() });
            }
            Ok(())
        };
        let delta: Option<(StoredJob, StoredJob)> = store.update_locked_checked(id, |record| {
            current_startup()?;
            if startup.is_some_and(|(claim, _,_)| {
                record.job.id != claim.job.id || record.scope != claim.scope
                    || record.job.kind != claim.job.kind
                    || record.job.created_at != claim.job.created_at
                    || record.job.budget != claim.job.budget || record.job.retry != claim.job.retry
                    || record.lease.as_ref().is_none_or(|lease|
                        lease.holder != claim.lease.holder || lease.acquired_at != claim.lease.acquired_at)
            }) {
                return Err(SessionStoreError::JobClaimChanged { work_id: token.work_id.clone() });
            }
            if mechanics::is_terminal(record.job.state) {
                return Err(SessionStoreError::JobAlreadyTerminal {
                    work_id: token.work_id.clone(),
                    state: record.job.state,
                });
            }
            let before = startup.filter(|(claim, _,_)| record.revision == 1
                && matches!(&record.job.kind, harw_job_core::JobKind::Custom(kind) if kind == "work_driver")
                && self.driver_pins.lock().ok().is_some_and(|pins| pins.get(&record.job.id)
                    .is_some_and(|pin| pin.strong_count() != 0))
                && record.job == claim.job && record.scope == claim.scope
                && record.lease.as_ref() == Some(&claim.lease)
                && claim.lease.token() == claim.token && claim.token == *token)
                .map(|_| record.clone());
            mechanics::renew(record, token, Timestamp::now()).map_err(SessionStoreError::from)?;
            Ok::<_, SessionStoreError>(before.map(|before| (before, record.clone())))
        }, || current_startup())?;
        let lock = store.lock(id)?;
        current_startup()?;
        // Unter der Sperre: der Datensatz kann sich bis zum Drop des Guards
        // nicht ändern. Geprüft wird nur die In-Memory-Kopie.
        let mut record = store.load(id)?;
        if mechanics::is_terminal(record.job.state) {
            return Err(SessionStoreError::JobAlreadyTerminal {
                work_id: token.work_id.clone(),
                state: record.job.state,
            });
        }
        let deadline = mechanics::verify_lease(&mut record, token, Timestamp::now())?.expires_at;
        if let Some((before, after)) = delta
            && after == record
            && let Some((_, live,_)) = startup
        {
            // Only the successful, exact original mutation and locked
            // readback may move the existing in-process observer.
            let _ = self.note_driver_startup(store, &before, &after, live);
        }
        current_startup()?;
        Ok((JobLeaseGuard {
            _lock: lock, source:Arc::clone(&source),root:self.root.clone(),
            root_retired:std::sync::atomic::AtomicBool::new(false),
            work_id: token.work_id.clone(),
            deadline,
        }, record))
    }

    /// Completes a Running job exactly once with the current non-expired lease.
    pub fn complete(
        &self,
        work_id: &WorkId,
        request: &CompleteRequest,
    ) -> SessionStoreResult<JobCompletion> {
        self.complete_checked(work_id, request, |_| true)
    }

    /// Like [`Self::complete`], with an additional pre-rename check under the
    /// job lock. The predicate receives the actual fenced lease deadline.
    /// It must not take authority locks or call back into this store.
    ///
    /// # Errors
    /// The errors of [`Self::complete`], or [`SessionStoreError::JobCompletionRefused`]
    /// if the predicate rejects publication. A refusal emits no lifecycle event.
    pub fn complete_checked(
        &self,
        work_id: &WorkId,
        request: &CompleteRequest,
        publish: impl FnOnce(Timestamp) -> bool,
    ) -> SessionStoreResult<JobCompletion> {
        if request.token.work_id != *work_id {
            return Err(SessionStoreError::LeaseTokenMismatch {
                work_id: work_id.clone(),
            });
        }
        let deadline = std::cell::Cell::new(Timestamp::MIN);
        let (completion, revision) = self.store()?.update_locked_checked(
            work_id.as_str(),
            |record| {
                // A successful completion consumes the lease.
                if let Some(lease) = &record.lease {
                    deadline.set(lease.expires_at);
                }
                let completion = mechanics::complete(
                    record,
                    &request.token,
                    request.completed_at,
                    request.outcome.clone(),
                )?;
                Ok((completion, record.revision))
            },
            || {
                if !publish(deadline.get()) {
                    return Err(SessionStoreError::JobCompletionRefused {
                        work_id: work_id.clone(),
                    });
                }
                Ok(())
            },
        )?;
        self.publish(JobLifecycleEvent {
            work_id: work_id.clone(),
            state: mechanics::outcome_state(&request.outcome),
            revision,
        });
        Ok(completion)
    }

    /// Atomically cancels an unclaimed or running job.
    ///
    /// A running job's lease epoch is advanced before the old lease is
    /// returned, so a zombie worker cannot renew or complete after external
    /// cancellation signalling begins.
    pub fn cancel(
        &self,
        work_id: &WorkId,
        request: &CancelRequest,
    ) -> SessionStoreResult<CancellationTransition> {
        self.cancel_selected(work_id, request, CancelTarget::Active)
    }

    /// Stop a job even if its worker has just parked it for input. The caller
    /// must be authorized to cancel active work and deny blocked work. Select
    /// the transition under the same record lock that persists the stop.
    ///
    /// # Errors
    /// As for [`Self::cancel`] and [`Self::deny_blocked`]. Final outcomes
    /// cannot be replaced.
    pub fn cancel_or_deny_blocked(
        &self,
        work_id: &WorkId,
        request: &CancelRequest,
    ) -> SessionStoreResult<CancellationTransition> {
        self.cancel_selected(work_id, request, CancelTarget::ActiveOrBlocked)
    }

    /// Can the profile worker consider this Ready WorkDriver in the supplied
    /// canonical workspace? A direct enqueue needs no workspace sidecar.
    /// The claim repeats the launch and checkpoint checks under the job lock.
    ///
    /// # Errors
    /// Missing records, unreadable metadata or inconsistent launch evidence.
    pub fn work_driver_ready_for_serve(
        &self,
        work: &WorkId,
        cwd: Option<&Path>,
    ) -> SessionStoreResult<bool> {
        let store = self
            .existing_store()?
            .ok_or_else(|| SessionStoreError::JobNotFound {
                work_id: work.clone(),
            })?;
        let row = store.load(work.as_str())?;
        if row.job.state != JobState::Ready
            || !matches!(&row.job.kind, harw_job_core::JobKind::Custom(name) if name == "work_driver")
        {
            return Ok(false);
        }
        Ok(match driver_launch(&row, &store)? {
            DriverLaunch::Direct => true,
            DriverLaunch::Local(workspace) => {
                cwd.is_some_and(|path| work_driver_workspace_digest(path).as_bytes() == &workspace)
            }
            DriverLaunch::Personal { .. } => false,
        })
    }

    /// Bind the whole displayed pause to the original launch and checkpoint.
    /// Returns `None` for ordinary jobs and outside an active pause.
    ///
    /// # Errors
    /// Damaged or missing personal state cannot fall back to a bare Work ID.
    pub fn work_driver_pause(
        &self,
        record: &StoredJob,
    ) -> SessionStoreResult<Option<WorkDriverPause>> {
        self.work_driver_pause_at(record,None)
    }

    fn work_driver_pause_at(&self,record:&StoredJob,opened:Option<&RecordStore<StoredJob>>)
        ->SessionStoreResult<Option<WorkDriverPause>> {
        if record.job.state != JobState::Blocked
            || !matches!(&record.job.kind, harw_job_core::JobKind::Custom(name) if name == "work_driver")
        {
            return Ok(None);
        }
        let work = &record.job.id;
        let mismatch = || SessionStoreError::JobApprovalMismatch {
            work_id: work.clone(),
        };
        let reopened;
        let store=match opened {
            Some(store)=>store,
            None=>{reopened=self.existing_store()?.ok_or_else(mismatch)?;&reopened}
        };
        let DriverLaunch::Personal { binding, workspace } = driver_launch(record, store)? else {
            return Ok(None);
        };

        let (checkpoint, question) = parked_checkpoint(record, store)?;
        if record.job.attempts != 0
            || record.lease.is_some()
            || record.cancellation.is_some()
            || !matches!(
                &record.completion,
                Some(JobCompletion { completed_at, outcome: JobOutcome::Blocked { reason } })
                    if *completed_at == record.job.updated_at
                        && !reason.trim().is_empty()
                        && question.as_deref().is_none_or(|question| {
                            WorkDriverPause::summary(question) == *reason
                        })
            )
        {
            return Err(mismatch());
        }
        let digest = ContentDigest::of(&serde_json::to_vec(&(
            "harw/personal-work-driver/pause/v1",
            record,
            binding,
            ContentDigest::of(&checkpoint),
        ))?);
        Ok(Some(WorkDriverPause {
            approval_id: format!("{work}@{digest}"),
            checkpoint,
            workspace,
        }))
    }

    /// Returns a `Blocked` job (e.g. paused for an approval) to `Ready`,
    /// recording who approved it and an optional note as a durable sidecar.
    ///
    /// # Description
    /// A-STORE (G-020): under the per-record lock the job must be
    /// [`JobState::Blocked`]; it becomes `Ready`, its `updated_at` is `now`,
    /// the blocking completion and any stale lease are cleared and the
    /// revision is bumped. `not_before`, attempts and the lease epoch stay
    /// unchanged. A redacted lifecycle event is published after the durable
    /// write. Once the job record is durable, `actor` and `note` are written
    /// to a [`JobApproval`] sidecar (see [`JobStore::get_approval`]) keyed by
    /// the same `work_id` — [`StoredJob`] itself carries no actor/note field
    /// (that shape lives in `harw-job-core`, outside this crate).
    ///
    /// # Arguments
    /// - `work_id` (`&WorkId`): the blocked job.
    /// - `now` (`Timestamp`): server time of the transition (injected).
    /// - `actor` (`ApprovalActor`): the trusted approving identity.
    /// - `note` (`Option<String>`): optional free text explaining the approval.
    ///
    /// # Returns
    /// The published [`JobLifecycleEvent`] (`state == Ready`).
    ///
    /// # Errors
    /// - [`SessionStoreError::JobNotBlocked`]: the job is in another state.
    /// - [`SessionStoreError::JobApprovalMismatch`]: personal WorkDriver
    ///   pauses require [`Self::unblock_reviewed`] with the displayed ID.
    /// - [`SessionStoreError::JobNotFound`], [`SessionStoreError::CorruptJob`]
    ///   (the record is quarantined), [`SessionStoreError::JobLockContended`],
    ///   [`SessionStoreError::UnsafeJobPath`], [`SessionStoreError::Io`],
    ///   [`SessionStoreError::Serde`] (approval sidecar write failure — the
    ///   job's own `Blocked → Ready` transition has already been persisted by
    ///   the time this can occur and is not rolled back).
    ///
    /// # Concurrency
    /// Takes the job's exclusive try-lock; never blocks. The caller is the
    /// trusted approval boundary — model input is not a valid source.
    pub fn unblock(
        &self,
        work_id: &WorkId,
        now: Timestamp,
        actor: ApprovalActor,
        note: Option<String>,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        self.unblock_reviewed(work_id, None, now, actor, note)
    }

    /// Like [`Self::unblock`], with the reviewed ID for a personal WorkDriver.
    /// No checkpoint writer can replace its questions under this job lock.
    /// For an exact personal decision the approval slot is synced first.
    /// The record rename selects the visible decision across interruption.
    ///
    /// # Errors
    /// As for [`Self::unblock`]. A missing or stale personal ID, or an ID
    /// supplied for an ordinary job, leaves both record and release unchanged.
    /// Failure to stage a personal release leaves the job blocked. If the
    /// final sync fails, reopen the job to find the committed decision.
    pub fn unblock_reviewed(
        &self,
        work_id: &WorkId,
        approval_id: Option<&str>,
        now: Timestamp,
        actor: ApprovalActor,
        note: Option<String>,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        self.unblock_reviewed_checked(work_id, approval_id, now, actor, note, || Ok(()))
    }

    fn unblock_reviewed_checked(
        &self,
        work_id: &WorkId,
        approval_id: Option<&str>,
        now: Timestamp,
        actor: ApprovalActor,
        note: Option<String>,
        before_publish: impl FnOnce() -> SessionStoreResult<()>,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        let prepare = |record: &mut StoredJob| {
            if record.job.state != JobState::Blocked {
                return Err(SessionStoreError::JobNotBlocked {
                    work_id: work_id.clone(),
                    state: record.job.state,
                });
            }
            let pause = self.work_driver_pause(record)?;
            if pause.as_ref().map(|pause| pause.approval_id.as_str()) != approval_id
                || (pause.is_some()
                    && (now < record.job.updated_at
                        || !matches!(&actor, ApprovalActor::Operator { .. })))
            {
                return Err(SessionStoreError::JobApprovalMismatch {
                    work_id: work_id.clone(),
                });
            }
            let approval = JobApproval {
                work_id: work_id.clone(),
                unblocked_lease_epoch: Some(record.lease_epoch),
                approved_at: now,
                approved_by: actor,
                note,
                revision: record.revision.saturating_add(1),
            };
            if let Some(pause) = pause {
                self.stage_driver_release(record, &pause.approval_id, approval.clone())?;
            }
            record.job.state = JobState::Ready;
            record.job.updated_at = now;
            record.lease = None;
            record.completion = None;
            record.revision = approval.revision;
            Ok(approval)
        };
        let approval =
            self.store()?
                .update_locked_checked(work_id.as_str(), prepare, before_publish)?;
        if approval_id.is_none() {
            self.persist_approval(&approval)?;
        }
        let event = JobLifecycleEvent {
            work_id: work_id.clone(),
            state: JobState::Ready,
            revision: approval.revision,
        };
        self.publish(event.clone());
        Ok(event)
    }

    /// Reads the durable [`JobApproval`] sidecar for `work_id`, if one exists.
    ///
    /// # Returns
    /// `Some(approval)` from the most recent [`JobStore::unblock`] call for
    /// this `work_id`, or `None` if the job has never been approved.
    /// A staged personal release becomes visible only with its matching
    /// durable Ready row. Reading it never claims, publishes or writes.
    ///
    /// # Errors
    /// [`SessionStoreError::Io`] or [`SessionStoreError::Serde`] if the
    /// sidecar exists but cannot be read or decoded. A changed record,
    /// checkpoint or launch can invalidate a staged personal decision.
    ///
    /// # Concurrency
    /// Lock-free read, like [`JobStore::list`]; may race a concurrent
    /// [`JobStore::unblock`] and observe either the old or the new sidecar.
    /// If a concurrent claim replaces a staged release during the read,
    /// the reader can get [`SessionStoreError::JobApprovalMismatch`].
    pub fn get_approval(&self, work_id: &WorkId) -> SessionStoreResult<Option<JobApproval>> {
        validate_id(work_id.as_str())?;
        let Some(store) = self.existing_store()? else {
            return Ok(None);
        };
        self.read_approval(&store, work_id)
    }

    /// Denies a job that is `Blocked` awaiting an approval, transitioning it
    /// to `Cancelled`.
    ///
    /// # Description
    /// A-STORE: [`JobStore::cancel`] explicitly excludes [`JobState::Blocked`]
    /// as a source state, so a job paused on an open approval request cannot
    /// be denied through it. This transition covers exactly that case: the
    /// source state must be `Blocked`; every other state is rejected with
    /// [`SessionStoreError::JobNotDeniable`] (callers should fall back to
    /// [`JobStore::cancel`] for those). The recorded outcome, cancellation
    /// provenance and revision bump mirror `cancel` exactly, so both paths
    /// produce an indistinguishable terminal shape.
    ///
    /// # Fencing
    /// A `Blocked` job's lease is already cleared by the time it reaches
    /// `Blocked` (see [`JobStore::complete`] with a `Blocked` outcome), so
    /// there is normally no active lease to fence. This still defensively
    /// mirrors [`JobStore::cancel`]'s convention: if a lease is nonetheless
    /// present, the fencing epoch is advanced before it is discarded, so a
    /// stale holder's token can never validate against a future claim.
    ///
    /// # Arguments
    /// - `work_id` (`&WorkId`): the blocked job.
    /// - `request` (`&CancelRequest`): denial timestamp, trusted actor and a
    ///   non-empty reason (reused from [`JobStore::cancel`]'s contract).
    ///
    /// # Returns
    /// The [`CancellationTransition`], `previous_state == Blocked`.
    ///
    /// # Errors
    /// - [`SessionStoreError::InvalidJobCancellationReason`]: empty reason.
    /// - [`SessionStoreError::JobNotDeniable`]: the job is not `Blocked`.
    /// - [`SessionStoreError::JobLeaseEpochExhausted`], plus the same
    ///   record-access errors as [`JobStore::cancel`].
    ///
    /// # Concurrency
    /// Takes the job's exclusive try-lock; never blocks. The caller is the
    /// trusted approval boundary — model input is not a valid source.
    pub fn deny_blocked(
        &self,
        work_id: &WorkId,
        request: &CancelRequest,
    ) -> SessionStoreResult<CancellationTransition> {
        self.cancel_selected(work_id, request, CancelTarget::Blocked)
    }

    /// For an owner-authorized operation. Check the reviewed snapshot while the
    /// job lock is held, before the cancellation is published.
    pub fn cancel_exact_checked(
        &self,
        expected: &StoredJob,
        request: &CancelRequest,
        current: impl FnOnce() -> bool,
    ) -> SessionStoreResult<CancellationTransition> {
        let id = &expected.job.id;
        self.cancel_selected_when(id, request, CancelTarget::Active, |store| {
            let actual = store.load(id.as_str())?;
            if actual != *expected || actual.revision == u64::MAX || !current() {
                return Err(SessionStoreError::JobClaimChanged { work_id: id.clone() });
            }
            Ok(())
        })
    }

    fn cancel_selected(
        &self,
        work_id: &WorkId,
        request: &CancelRequest,
        target: CancelTarget,
    ) -> SessionStoreResult<CancellationTransition> {
        self.cancel_selected_when(work_id, request, target, |_| Ok(()))
    }

    fn cancel_selected_when(
        &self,
        work_id: &WorkId,
        request: &CancelRequest,
        target: CancelTarget,
        authorize: impl FnOnce(&RecordStore<StoredJob>) -> SessionStoreResult<()>,
    ) -> SessionStoreResult<CancellationTransition> {
        if request.reason.trim().is_empty() {
            return Err(SessionStoreError::InvalidJobCancellationReason);
        }
        let store = self.store()?;
        let transition = store.update_locked_checked(
            work_id.as_str(),
            |record| {
                let previous_state = record.job.state;
                match (target, previous_state) {
                    (CancelTarget::Blocked | CancelTarget::ActiveOrBlocked, JobState::Blocked) => {}
                    (CancelTarget::Blocked, state) => {
                        return Err(SessionStoreError::JobNotDeniable {
                            work_id: work_id.clone(),
                            state,
                        });
                    }
                    _ => {
                        let cancelled = mechanics::cancel(
                            record,
                            JobCancellation {
                                cancelled_at: request.cancelled_at,
                                cancelled_by: request.cancelled_by.clone(),
                                reason: request.reason.clone(),
                            },
                        )?;
                        return Ok(CancellationTransition {
                            work_id: work_id.clone(),
                            previous_state: cancelled.previous_state,
                            prior_lease: cancelled.prior_lease,
                            completion: cancelled.completion,
                            revision: record.revision,
                        });
                    }
                }

                let prior_lease = record.lease.take();
                if prior_lease.is_some() {
                    record.lease_epoch = record.lease_epoch.checked_add(1).ok_or_else(|| {
                        SessionStoreError::JobLeaseEpochExhausted {
                            work_id: work_id.clone(),
                        }
                    })?;
                }
                let completion = JobCompletion {
                    completed_at: request.cancelled_at,
                    outcome: JobOutcome::Cancelled {
                        reason: request.reason.clone(),
                    },
                };
                record.job.state = JobState::Cancelled;
                record.job.updated_at = request.cancelled_at;
                record.completion = Some(completion.clone());
                record.cancellation = Some(JobCancellation {
                    cancelled_at: request.cancelled_at,
                    cancelled_by: request.cancelled_by.clone(),
                    reason: request.reason.clone(),
                });
                record.revision = record.revision.saturating_add(1);
                Ok(CancellationTransition {
                    work_id: work_id.clone(),
                    previous_state,
                    prior_lease,
                    completion,
                    revision: record.revision,
                })
            },
            || authorize(&store),
        )?;
        self.publish(JobLifecycleEvent {
            work_id: transition.work_id.clone(),
            state: JobState::Cancelled,
            revision: transition.revision,
        });
        Ok(transition)
    }

    /// Requeues a terminally `Failed` or `Cancelled` job for another attempt,
    /// respecting the job's own [`harw_job_core::RetryPolicy`] ceiling.
    ///
    /// # Description
    /// The source state must be [`JobState::Failed`] or
    /// [`JobState::Cancelled`]; any other state is rejected with
    /// [`SessionStoreError::JobNotRetryable`]. If `job.attempts` has already
    /// reached `job.retry.max_attempts`, the job is **not** requeued —
    /// [`SessionStoreError::JobRetryLimitExhausted`] is returned instead, so a
    /// caller can never silently retry past its own configured ceiling.
    /// Otherwise `attempts` is incremented, the job becomes `Ready`,
    /// `not_before` is set to `now` (immediately eligible — this is an
    /// explicit, operator-triggered requeue, not the backoff schedule used by
    /// [`JobStore::reconcile_expired`]), and any stale completion/cancellation
    /// record is cleared so [`JobStore::get`]/`review` reflect the fresh
    /// attempt, not the prior terminal one.
    ///
    /// # Fencing
    /// Mirrors [`JobStore::cancel`]'s convention: the fencing epoch is always
    /// advanced past whatever epoch the job carried in its prior life, so a
    /// worker holding a token from before the retry — even one for a lease
    /// that was already logically cleared — can never have it match a future
    /// claim.
    ///
    /// # Arguments
    /// - `work_id` (`&WorkId`): the job to requeue.
    /// - `request` (`&RetryRequest`): requeue timestamp and trusted actor.
    ///
    /// # Returns
    /// The published [`JobLifecycleEvent`] (`state == Ready`).
    ///
    /// # Errors
    /// - [`SessionStoreError::JobNotRetryable`]: the job is neither `Failed`
    ///   nor `Cancelled`.
    /// - [`SessionStoreError::JobRetryLimitExhausted`]: the retry policy has
    ///   no attempts left.
    /// - [`SessionStoreError::JobLeaseEpochExhausted`], plus the same
    ///   record-access errors as [`JobStore::cancel`].
    ///
    /// # Concurrency
    /// Takes the job's exclusive try-lock; never blocks. The caller is the
    /// trusted approval boundary — model input is not a valid source.
    pub fn retry(
        &self,
        work_id: &WorkId,
        request: &RetryRequest,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        self.retry_when(work_id, request, |_| Ok(()))
    }

    fn retry_when(
        &self,
        work_id: &WorkId,
        request: &RetryRequest,
        authorize: impl FnOnce(&RecordStore<StoredJob>) -> SessionStoreResult<()>,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        let store = self.store()?;
        let event = store.update_locked_checked(
            work_id.as_str(),
            |record| {
                let previous_state = record.job.state;
                if !matches!(previous_state, JobState::Failed | JobState::Cancelled) {
                    return Err(SessionStoreError::JobNotRetryable {
                        work_id: work_id.clone(),
                        state: previous_state,
                    });
                }
                if record.job.attempts >= record.job.retry.max_attempts {
                    return Err(SessionStoreError::JobRetryLimitExhausted {
                        work_id: work_id.clone(),
                        attempts: record.job.attempts,
                        max_attempts: record.job.retry.max_attempts,
                    });
                }

                // Defense in depth: advance the fencing epoch on every retry, even
                // though a Failed/Cancelled job's lease is already cleared by the
                // transition that got it there — mirrors `cancel`'s convention so
                // no token from a prior life of this job can ever validate again.
                record.lease = None;
                record.lease_epoch = record.lease_epoch.saturating_add(1);

                record.job.attempts = record.job.attempts.saturating_add(1);
                record.job.state = JobState::Ready;
                record.job.updated_at = request.retried_at;
                record.not_before = request.retried_at;
                record.completion = None;
                record.cancellation = None;
                record.revision = record.revision.saturating_add(1);
                // `RetryRequest::retried_by` has no durable home on `StoredJob`
                // (same constraint as `JobApproval`, see `unblock`'s module doc);
                // it is logged so the requeue still has an audit trail.
                Ok(JobLifecycleEvent {
                    work_id: work_id.clone(),
                    state: JobState::Ready,
                    revision: record.revision,
                })
            },
            || authorize(&store),
        )?;
        tracing::info!(
            work_id = %work_id,
            retried_by = ?request.retried_by,
            revision = event.revision,
            "job requeued for retry"
        );
        self.publish(event.clone());
        Ok(event)
    }

    /// Gibt einen `Pending`-Job für einen Worker-Claim frei (`Pending → Ready`).
    ///
    /// # Beschreibung
    /// Unter der Datensatz-Sperre validiert [`harw_job_core::Job::mark_ready`]
    /// den Übergang (Zustandsmaschine aus `harw-job-core`); der Job wird
    /// `Ready`, `updated_at` wird `now`, die Revision steigt, und nach dem
    /// durablen Schreiben wird ein redigiertes [`JobLifecycleEvent`]
    /// veröffentlicht. `not_before`, Versuche, Lease und Fencing-Epoch bleiben
    /// unverändert.
    ///
    /// Idempotent: ein bereits `Ready` stehender Job bleibt unverändert
    /// (keine Revision, kein Event); zurückgegeben wird dann sein aktueller
    /// Stand.
    ///
    /// # Argumente
    /// - `work_id` (`&WorkId`): der freizugebende Job.
    /// - `now` (`Timestamp`): Serverzeit des Übergangs (injiziert).
    ///
    /// # Rückgabe
    /// Das [`JobLifecycleEvent`] mit `state == Ready` und der aktuellen Revision.
    ///
    /// # Fehler
    /// - [`SessionStoreError::JobRuntime`]: der Job ist weder `Pending` noch
    ///   `Ready` (abgelehnt von der Zustandsmaschine, `InvalidState`); nichts
    ///   wird geschrieben.
    /// - [`SessionStoreError::JobNotFound`], [`SessionStoreError::CorruptJob`]
    ///   (der Datensatz wird in Quarantäne verschoben),
    ///   [`SessionStoreError::JobLockContended`],
    ///   [`SessionStoreError::UnsafeJobPath`], [`SessionStoreError::Io`],
    ///   [`SessionStoreError::Serde`].
    ///
    /// # Nebenläufigkeit
    /// Nimmt die exklusive Try-Sperre des Jobs; blockiert nie.
    pub fn mark_ready(
        &self,
        work_id: &WorkId,
        now: Timestamp,
    ) -> SessionStoreResult<JobLifecycleEvent> {
        let (event, changed) = self.with_locked(work_id, |record| {
            if record.job.state == JobState::Ready {
                return Ok((
                    JobLifecycleEvent {
                        work_id: work_id.clone(),
                        state: JobState::Ready,
                        revision: record.revision,
                    },
                    false,
                ));
            }
            record
                .job
                .mark_ready(now)
                .map_err(|error| map_job_error(work_id, error))?;
            record.revision = record.revision.saturating_add(1);
            tracing::info!(
                work_id = %work_id,
                revision = record.revision,
                "job marked ready"
            );
            Ok((
                JobLifecycleEvent {
                    work_id: work_id.clone(),
                    state: JobState::Ready,
                    revision: record.revision,
                },
                true,
            ))
        })?;
        if changed {
            self.publish(event.clone());
        }
        Ok(event)
    }

    /// Holt einen einzelnen `Running`-Job von seinem Halter zurück
    /// (`Running → Ready`, bzw. `Failed` bei erschöpfter Retry-Politik).
    ///
    /// # Beschreibung
    /// Einzel-Gegenstück zu [`JobStore::reconcile_expired`] mit denselben
    /// Schritten je Job: die Lease wird entfernt, die Fencing-Epoch
    /// weitergeschaltet, und [`harw_job_core::Job::record_failure`]
    /// (Zustandsmaschine aus `harw-job-core`) zählt einen Versuch. Bleibt
    /// Budget, wird der Job `Ready` und `not_before` auf `now + Backoff`
    /// gesetzt; ist die Retry-Politik erschöpft, wird er terminal `Failed`
    /// mit einer `JobOutcome::Failed`-Completion — genau wie beim
    /// Massen-Reclaim. Anders als dieser verlangt `reclaim` **keine**
    /// abgelaufene Lease: es ist ein ausdrücklicher, vertrauenswürdiger
    /// Übergang (z. B. ein Operator zieht eine Karte zurück). Die
    /// Fencing-Epoch sorgt dafür, dass der alte Halter danach weder
    /// verlängern noch abschließen kann.
    ///
    /// `reclaimed_by` hat im [`StoredJob`] keinen durablen Platz (gleiche
    /// Einschränkung wie bei [`JobStore::retry`]) und wird deshalb als
    /// Audit-Spur geloggt.
    ///
    /// # Argumente
    /// - `work_id` (`&WorkId`): der laufende Job.
    /// - `now` (`Timestamp`): Serverzeit des Übergangs (injiziert).
    /// - `reclaimed_by` (`ApprovalActor`): die vertrauenswürdige Identität,
    ///   die den Reclaim auslöst.
    ///
    /// # Rückgabe
    /// Ein [`ExpiredJob`] mit der entzogenen Lease; `retry_scheduled_for` ist
    /// `None`, wenn der Job wegen erschöpfter Retry-Politik `Failed` wurde.
    ///
    /// # Fehler
    /// - [`SessionStoreError::JobRuntime`]: der Job ist nicht `Running`
    ///   (`InvalidState` der Zustandsmaschine), trägt trotz `Running` keine
    ///   Lease, oder die Backoff-Zeit ist nicht darstellbar; nichts wird
    ///   geschrieben.
    /// - [`SessionStoreError::JobLeaseEpochExhausted`], plus dieselben
    ///   Datensatz-Zugriffsfehler wie [`JobStore::mark_ready`].
    ///
    /// # Nebenläufigkeit
    /// Nimmt die exklusive Try-Sperre des Jobs; blockiert nie. Der Aufrufer
    /// ist die vertrauenswürdige Autoritätsgrenze — Modell-Eingaben sind
    /// keine zulässige Quelle.
    pub fn reclaim(
        &self,
        work_id: &WorkId,
        now: Timestamp,
        reclaimed_by: ApprovalActor,
    ) -> SessionStoreResult<ExpiredJob> {
        let (reclaimed, state, revision) = self.with_locked(work_id, |record| {
            // Fehler im Closure werden nicht persistiert; die Reihenfolge der
            // Mutationen in `mechanics::reclaim` ist deshalb unkritisch.
            let reclaimed = mechanics::reclaim(record, now, RECLAIM_EXHAUSTED_REASON)?;
            tracing::info!(
                work_id = %work_id,
                reclaimed_by = ?reclaimed_by,
                holder = %reclaimed.expired_lease.holder,
                attempts = record.job.attempts,
                max_attempts = record.job.retry.max_attempts,
                state = ?record.job.state,
                "job reclaimed from its lease holder"
            );
            Ok((
                ExpiredJob {
                    work_id: work_id.clone(),
                    expired_lease: reclaimed.expired_lease,
                    reclaimed_at: now,
                    retry_scheduled_for: reclaimed.retry_scheduled_for,
                },
                record.job.state,
                record.revision,
            ))
        })?;
        self.publish(JobLifecycleEvent {
            work_id: reclaimed.work_id.clone(),
            state,
            revision,
        });
        Ok(reclaimed)
    }

    /// Revokes expired leases once, schedules retry eligibility, and returns
    /// the exact zombie lease the supervisor must cancel/observe.
    ///
    /// # Description
    /// A-STORE (G-020): paginated. One call scans at most `limit` Running jobs
    /// (clamped to `1..=100`, like [`JobStore::list`]) after `cursor`. A job
    /// that is lock-contended, vanished, corrupt (quarantined) or whose retry
    /// computation fails is skipped with a `warn!` instead of aborting the
    /// whole page. Loop until `next_cursor` is `None` to cover every job.
    ///
    /// # Errors
    /// [`SessionStoreError::Io`]/[`SessionStoreError::Serde`] on directory or
    /// persist failures.
    pub fn reconcile_expired(
        &self,
        now: Timestamp,
        limit: usize,
        cursor: Option<&WorkId>,
    ) -> SessionStoreResult<ReconcilePage> {
        let candidates = self.list(&JobListQuery {
            states: Some(vec![JobState::Running]),
            limit,
            cursor: cursor.cloned(),
            ..JobListQuery::default()
        })?;
        let mut expired = Vec::new();
        for record in candidates.jobs {
            let work_id = record.job.id.clone();
            let transition = match self.reconcile_one(&work_id, now) {
                Ok(transition) => transition,
                Err(
                    error @ (SessionStoreError::JobLockContended { .. }
                    | SessionStoreError::JobNotFound { .. }
                    | SessionStoreError::CorruptJob { .. }
                    | SessionStoreError::JobRuntime { .. }),
                ) => {
                    tracing::warn!(
                        work_id = %work_id,
                        error = %error,
                        "expired-lease reconciliation skipped a job"
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some((transition, state, revision)) = transition {
                self.publish(JobLifecycleEvent {
                    work_id: transition.work_id.clone(),
                    state,
                    revision,
                });
                expired.push(transition);
            }
        }
        Ok(ReconcilePage {
            expired,
            next_cursor: candidates.next_cursor,
        })
    }

    // Revokes one expired lease under the record lock (body of the former loop).
    fn reconcile_one(
        &self,
        work_id: &WorkId,
        now: Timestamp,
    ) -> SessionStoreResult<Option<(ExpiredJob, JobState, u64)>> {
        self.with_locked(work_id, |record| {
            let Some(reclaimed) =
                mechanics::expire_if_due(record, now, LEASE_EXPIRED_EXHAUSTED_REASON)?
            else {
                return Ok(None);
            };
            Ok(Some((
                ExpiredJob {
                    work_id: work_id.clone(),
                    expired_lease: reclaimed.expired_lease,
                    reclaimed_at: now,
                    retry_scheduled_for: reclaimed.retry_scheduled_for,
                },
                record.job.state,
                record.revision,
            )))
        })
    }

    /// Expire only this exact profile reservation. The profile consumer
    /// has already matched its immutable scope and holder. Recheck the
    /// entire observation, including the latest heartbeat and nonce, under
    /// the job lock. A stale scan can neither revoke nor rewrite a newer row.
    ///
    /// # Errors
    /// Store failures. Contention or a changed, renewed or unexpired
    /// attempt returns false and keeps the slot charged for this pass.
    pub fn reconcile_expired_exact(&self, observed: &StoredJob) -> SessionStoreResult<bool> {
        let id = &observed.job.id;
        let changed = || SessionStoreError::JobClaimChanged {
            work_id: id.clone(),
        };
        let expired = || {
            observed.job.state == JobState::Running
                && observed.lease.as_ref().is_some_and(|lease| {
                    lease.work_id == *id
                        && lease.epoch == observed.lease_epoch
                        && lease.is_expired(Timestamp::now())
                })
        };
        if !expired() {
            return Ok(false);
        }
        let transition = self.store()?.update_locked_checked(
            id.as_str(),
            |record| -> SessionStoreResult<JobLifecycleEvent> {
                if record != observed || !expired() {
                    return Err(changed());
                }
                mechanics::expire_if_due(record, Timestamp::now(), LEASE_EXPIRED_EXHAUSTED_REASON)?
                    .ok_or_else(changed)?;
                Ok(JobLifecycleEvent {
                    work_id: id.clone(),
                    state: record.job.state,
                    revision: record.revision,
                })
            },
            || expired().then_some(()).ok_or_else(changed),
        );
        match transition {
            Ok(event) => {
                self.publish(event);
                Ok(true)
            }
            Err(
                SessionStoreError::JobClaimChanged { .. }
                | SessionStoreError::JobLockContended { .. },
            ) => Ok(false),
            Err(error) => Err(error),
        }
    }

    // Lock → load → mutate → persist → fsync → unlock, delegated to
    // `harw-job-store`. A corrupt record is quarantined under the lock and
    // reported as `CorruptJob` (G-020).
    fn with_locked<T>(
        &self,
        work_id: &WorkId,
        operation: impl FnOnce(&mut StoredJob) -> SessionStoreResult<T>,
    ) -> SessionStoreResult<T> {
        self.store()?.update_locked(work_id.as_str(), operation)
    }

    fn publish(&self, event: JobLifecycleEvent) {
        self.event_sink.publish(event);
    }

    // Opens (creating if needed) the job root with its `records/` and
    // `locks/` layout. The root is re-opened per operation, exactly like the
    // former path-based code re-resolved it.
    fn store(&self) -> SessionStoreResult<RecordStore<StoredJob>> {
        RecordStore::create_ambient(&self.root).map_err(SessionStoreError::from)
    }

    // Opens the job root for reading; `None` if it was never created.
    fn existing_store(&self) -> SessionStoreResult<Option<RecordStore<StoredJob>>> {
        RecordStore::open_existing_ambient(&self.root).map_err(SessionStoreError::from)
    }

    /// Atomically store an ordinary approval after its durable Ready transition.
    fn persist_approval(&self, approval: &JobApproval) -> SessionStoreResult<()> {
        let bytes = serde_json::to_vec(approval)?;
        self.store()?
            .write_sidecar(APPROVALS_KIND, approval.work_id.as_str(), &bytes)
            .map_err(SessionStoreError::from)
    }

    #[cfg(test)]
    fn ensure_root(&self) -> SessionStoreResult<()> {
        self.store().map(|_| ())
    }

    #[cfg(test)]
    fn records_dir(&self) -> PathBuf {
        self.root.join(harw_job_store::RECORDS_DIR)
    }

    #[cfg(test)]
    fn locks_dir(&self) -> PathBuf {
        self.root.join(harw_job_store::LOCKS_DIR)
    }

    #[cfg(test)]
    fn record_path(&self, work_id: &WorkId) -> SessionStoreResult<PathBuf> {
        let id = validate_id(work_id.as_str())?;
        Ok(self.records_dir().join(id).with_extension("json"))
    }
}

// Only interpret the fence fields at this boundary. The reviewed selector
// also binds the entire checkpoint, including every worker question.
fn parked_checkpoint(
    record: &StoredJob,
    store: &RecordStore<StoredJob>,
) -> SessionStoreResult<(Vec<u8>, Option<String>)> {
    #[derive(Deserialize)]
    struct Parked {
        schema_version: u32,
        work_id: WorkId,
        paused_lease_epoch: u64,
        paused_question: Option<String>,
        updated_at: Timestamp,
    }

    let mismatch = || SessionStoreError::JobApprovalMismatch {
        work_id: record.job.id.clone(),
    };
    let checkpoint = store
        .read_sidecar("work_driver", record.job.id.as_str())?
        .ok_or_else(mismatch)?;
    let parked: Parked = serde_json::from_slice(&checkpoint).map_err(|_| mismatch())?;
    if parked.schema_version != 1
        || parked.work_id != record.job.id
        || parked.paused_lease_epoch == 0
        || parked.paused_lease_epoch != record.lease_epoch
        || parked.updated_at < record.submitted_at
        || parked.updated_at > record.job.updated_at
    {
        return Err(mismatch());
    }
    Ok((checkpoint, parked.paused_question))
}

enum DriverLaunch {
    Direct,
    Local([u8; 32]),
    Personal {
        workspace: [u8; 32],
        binding: ContentDigest,
    },
}

// A Goal with an expected revision and a standalone Plan can both have
// proposal IDs without a host launch. Keep profile visibility conservative,
// and make the same narrower distinction for unblock, serve and claim.
// The immutable launch binding also scopes observations. Reading those
// cannot depend on a later pause state or a completed checkpoint.
fn driver_launch_origin(
    record: &StoredJob,
    store: &RecordStore<StoredJob>,
) -> SessionStoreResult<DriverLaunch> {
    let mismatch = || SessionStoreError::JobApprovalMismatch {
        work_id: record.job.id.clone(),
    };
    let id = record.job.id.as_str();
    let launch = store.read_sidecar(WORK_DRIVER_LAUNCHES, id)?;
    let route = store.read_sidecar(WORK_DRIVER_PERSONAL_ROUTES, id)?;
    let pin = record.input.get("admitted_launch_digest");
    if pin.is_some_and(|value| {
        launch.as_deref().is_none_or(|bytes| {
            serde_json::from_value::<ContentDigest>(value.clone()).ok()
                != Some(ContentDigest::of(bytes))
        })
    }) {
        return Err(mismatch());
    }
    if let Some(route) = route {
        let launch = launch.ok_or_else(mismatch)?;
        if launch.len() != 64 || launch[32..] != ContentDigest::of(&route).as_bytes()[..] {
            return Err(mismatch());
        }
        return Ok(DriverLaunch::Personal {
            workspace: launch[..32].try_into().map_err(|_| mismatch())?,
            binding: ContentDigest::of(&launch),
        });
    }
    if let Some(launch) = launch {
        return Ok(DriverLaunch::Local(
            launch.as_slice().try_into().map_err(|_| mismatch())?,
        ));
    }
    Ok(DriverLaunch::Direct)
}

fn driver_launch(
    record: &StoredJob,
    store: &RecordStore<StoredJob>,
) -> SessionStoreResult<DriverLaunch> {
    let origin = driver_launch_origin(record, store)?;
    if matches!(&origin, DriverLaunch::Personal { .. }) { return Ok(origin); }
    let id = record.job.id.as_str();
    let mismatch = || SessionStoreError::JobApprovalMismatch {
        work_id: record.job.id.clone(),
    };
    if !record.input.is_object()
        || record.input.get("personal_execution").is_some()
        || !ordinary_driver_checkpoint(record, store)?
        || driver_approval::personal_release(store, &record.job.id)?
    {
        return Err(mismatch());
    }
    if matches!(&origin, DriverLaunch::Local(_)) { return Ok(origin); }
    let proposal = id
        .strip_prefix("work-driver-")
        .is_some_and(|suffix| suffix.parse::<ContentDigest>().is_ok());
    if proposal
        && (record.job.state == JobState::Blocked || record.lease_epoch != 0)
        && !direct_driver_resume(record)
    {
        return Err(mismatch());
    }
    Ok(DriverLaunch::Direct)
}

// The caller has already ruled out both launch sidecars. No marker, even a
// null or malformed one, may be reinterpreted as a direct admission.
fn direct_driver_resume(record: &StoredJob) -> bool {
    let Some(input) = record.input.as_object() else {
        return false;
    };
    let target = match (input.get("goal_id"), input.get("target")) {
        (Some(goal), None) => goal.as_str().is_some_and(|id| !id.trim().is_empty()),
        (None, Some(plan)) => {
            plan.get("plan_id")
                .and_then(|id| id.as_str())
                .is_some_and(|id| !id.trim().is_empty())
                && plan
                    .get("plan_revision")
                    .is_some_and(serde_json::Value::is_u64)
        }
        _ => false,
    };
    if !target
        || input.contains_key("personal_execution")
        || input.contains_key("admitted_launch_digest")
        || input.get("schema_version").and_then(|v| v.as_u64()) != Some(1)
        || !input.get("spec").is_some_and(serde_json::Value::is_object)
        || !input
            .get("orchestrator_role")
            .is_some_and(serde_json::Value::is_string)
        || !matches!(record.scope.submitter(), ApprovalActor::Operator { id }
            if input.get("requested_by").and_then(|v| v.as_str()) == Some(id.as_str()))
        || record.lease_epoch == 0
        || record.lease.is_some()
        || record.cancellation.is_some()
    {
        return false;
    }
    match record.job.state {
        JobState::Blocked => matches!(
            &record.completion,
            Some(JobCompletion { completed_at, outcome: JobOutcome::Blocked { .. } })
                if *completed_at == record.job.updated_at
        ),
        JobState::Ready => record.completion.is_none(),
        _ => false,
    }
}

// Older jobs have no immutable launch pin. The presence of either personal
// field (even null) must still prevent a fallback to the profile worker.
fn ordinary_driver_checkpoint(
    record: &StoredJob,
    store: &RecordStore<StoredJob>,
) -> SessionStoreResult<bool> {
    // Setup can block before the first round has written a checkpoint.
    let Some(bytes) = store.read_sidecar("work_driver", record.job.id.as_str())? else {
        return Ok(true);
    };
    let state: serde_json::Value = serde_json::from_slice(&bytes)?;
    Ok(
        state.get("schema_version").and_then(|v| v.as_u64()) == Some(1)
            && state.get("work_id").and_then(|v| v.as_str()) == Some(record.job.id.as_str())
            && state
                .get("iteration")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| u32::try_from(n).is_ok())
            && state.get("workers").is_none_or(serde_json::Value::is_array)
            && state.get("paused_lease_epoch").is_none()
            && state.get("paused_question").is_none()
            && state.get("updated_at").is_some_and(|value| {
                serde_json::from_value::<Timestamp>(value.clone())
                    .is_ok_and(|at| record.submitted_at <= at && at <= record.job.updated_at)
            }),
    )
}

fn work_driver_decline_scope(
    principal: &Principal,
    tenant: &TenantId,
    workspace: &WorkspaceId,
) -> SessionStoreResult<String> {
    if principal.kind() != PrincipalKind::Human
        || principal.surface() != IngressSurface::Tui
        || principal.tier() < PermissionTier::Operator
    {
        return Err(SessionStoreError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "WorkDriver prompt suppression requires a local TUI operator",
        )));
    }
    let mut bytes = b"harw/work-driver/decline-scope/v1\0".to_vec();
    serde_json::to_writer(&mut bytes, &(principal.id(), tenant, workspace))?;
    Ok(format!(
        "work-driver-declines-{}",
        ContentDigest::of(&bytes)
    ))
}

fn load_work_driver_declines(
    store: &RecordStore<StoredJob>,
    scope: &str,
) -> SessionStoreResult<Vec<WorkId>> {
    let Some(bytes) = store.read_sidecar(WORK_DRIVER_DECLINES_KIND, scope)? else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_slice(&bytes)?)
}

fn map_job_error(work_id: &WorkId, error: JobRuntimeError) -> SessionStoreError {
    SessionStoreError::from(mechanics::job_error(work_id.as_str(), error))
}

/// Maps the generic store error onto the job variants of
/// [`SessionStoreError`]. `harw-job-store` is only used by this module, so
/// every record id is a job [`WorkId`]; the mapping reproduces exactly the
/// variants the former in-crate implementation returned.
impl From<StoreError> for SessionStoreError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound { id } => Self::JobNotFound {
                work_id: WorkId::from_str(id),
            },
            StoreError::AlreadyExists { id } => Self::JobAlreadyExists {
                work_id: WorkId::from_str(id),
            },
            StoreError::Contended { id } => Self::JobLockContended {
                work_id: WorkId::from_str(id),
            },
            StoreError::InvalidId { id } => Self::UnsafeJobPath(id),
            StoreError::Corrupt { id, detail } => Self::CorruptJob {
                work_id: WorkId::from_str(id),
                detail,
            },
            StoreError::Conflict { id, conflict } => conflict_error(WorkId::from_str(id), conflict),
            StoreError::StaleLease { id, reason } => {
                let work_id = WorkId::from_str(id);
                match reason {
                    StaleLease::Missing | StaleLease::TokenMismatch => {
                        Self::LeaseTokenMismatch { work_id }
                    }
                    StaleLease::Expired { expired_at } => Self::JobLeaseExpired {
                        work_id,
                        expired_at,
                    },
                }
            }
            StoreError::Encode { source, .. } => Self::Serde(source),
            StoreError::Io(error) => Self::Io(error),
            StoreError::Unsupported { operation, detail } => Self::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("{operation}: {detail}"),
            )),
        }
    }
}

fn conflict_error(work_id: WorkId, conflict: Conflict) -> SessionStoreError {
    match conflict {
        Conflict::NotClaimable { state } => SessionStoreError::JobNotClaimable { work_id, state },
        Conflict::NotEligible { not_before } => SessionStoreError::JobNotEligible {
            work_id,
            not_before,
        },
        Conflict::AlreadyTerminal { state } => {
            SessionStoreError::JobAlreadyTerminal { work_id, state }
        }
        Conflict::NotCancellable { state } => {
            SessionStoreError::JobNotCancellable { work_id, state }
        }
        Conflict::InvalidLeaseTtl => SessionStoreError::InvalidJobLeaseTtl,
        Conflict::EmptyReason => SessionStoreError::InvalidJobCancellationReason,
        Conflict::EpochExhausted => SessionStoreError::JobLeaseEpochExhausted { work_id },
        Conflict::Rejected { detail } => SessionStoreError::JobRuntime { work_id, detail },
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    mod interruption;

    use super::*;
    use crate::durability::sync_parent_directory;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_job_core::{Budget, Job, JobKind, RetryPolicy};
    use harw_observe::TraceContext;
    use std::sync::{Arc, Mutex, PoisonError};

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<JobLifecycleEvent>>);

    impl JobEventSink for RecordingSink {
        fn publish(&self, event: JobLifecycleEvent) {
            // Trait-Signatur liefert `()`; ein vergifteter Mutex darf in
            // Tests trotzdem nicht paniken, deshalb wird der Guard aus dem
            // `PoisonError` zurückgewonnen statt `.unwrap()` aufzurufen.
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event);
        }
    }

    fn record(id: &str) -> TestResult<StoredJob> {
        let now = Timestamp::now();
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
            scope: harw_job_core::JobScope::new(
                harw_types::TenantId::from_str("test-tenant"),
                harw_types::WorkspaceId::from_str("test-workspace"),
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

    #[test]
    fn ordinary_profile_job_rejects_partial_or_ambiguous_launches() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let mut direct = record("direct")?;
        direct.job.kind = JobKind::Custom("work_driver".into());
        jobs.admit(&direct)?;
        let metadata = jobs.store()?;
        let ordinary = [11_u8; 32];
        let pin = ContentDigest::of(&ordinary);
        let mut pinned = direct.clone();
        pinned.input["admitted_launch_digest"] = serde_json::json!(pin);
        assert!(jobs.is_ordinary_profile_job(&direct)?);
        assert!(!jobs.is_ordinary_profile_job(&pinned)?);
        let mut proposal = direct.clone();
        proposal.job.id = WorkId::from_str(format!("work-driver-{pin}"));
        assert!(!jobs.is_ordinary_profile_job(&proposal)?);

        let write = |kind, bytes: &[u8]| {
            metadata
                .write_sidecar(kind, direct.job.id.as_str(), bytes)
                .map_err(ctx("fixture sidecar"))
        };
        write(WORK_DRIVER_LAUNCHES, &ordinary)?;
        assert!(jobs.is_ordinary_profile_job(&direct)?);
        assert!(jobs.is_ordinary_profile_job(&pinned)?);
        write(WORK_DRIVER_LAUNCHES, &[12; 32])?;
        assert!(!jobs.is_ordinary_profile_job(&pinned)?);
        for bytes in [&[1_u8; 31][..], &[2_u8; 64][..]] {
            write(WORK_DRIVER_LAUNCHES, bytes)?;
            assert!(!jobs.is_ordinary_profile_job(&direct)?);
            let mut matching = direct.clone();
            matching.input["admitted_launch_digest"] = serde_json::json!(ContentDigest::of(bytes));
            assert!(!jobs.is_ordinary_profile_job(&matching)?);
        }
        write(WORK_DRIVER_LAUNCHES, &ordinary)?;
        write(WORK_DRIVER_PERSONAL_ROUTES, b"private origin")?;
        assert!(!jobs.is_ordinary_profile_job(&pinned)?);

        for kind in ["personal-intent-cycles", "personal-cycle-launches"] {
            let mut cycle = record(kind)?;
            cycle.job.kind = JobKind::Custom("intent_cycle".into());
            jobs.admit(&cycle)?;
            assert!(jobs.is_ordinary_profile_job(&cycle)?);
            metadata
                .write_sidecar(kind, cycle.job.id.as_str(), b"partial")
                .map_err(ctx("cycle sidecar"))?;
            assert!(!jobs.is_ordinary_profile_job(&cycle)?);
            let request = ClaimRequest {
                worker_id: "serve".into(),
                lease_ttl: SignedDuration::from_secs(60),
                now: Timestamp::now(),
            };
            assert!(matches!(
                jobs.claim_worker_exact(&cycle, &request, || true),
                Err(SessionStoreError::JobClaimChanged { .. })
            ));
            assert_eq!(jobs.get(&cycle.job.id)?, cycle);
        }
        Ok(())
    }

    #[test]
    fn stale_expiry_scan_cannot_revoke_a_renewal_or_another_scope() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let now = Timestamp::now();
        let admitted = now
            .checked_sub(SignedDuration::from_secs(90))
            .map_err(ctx("admitted"))?;
        let heartbeat = now
            .checked_sub(SignedDuration::from_secs(45))
            .map_err(ctx("heartbeat"))?;
        let mut job = record("stale-expiry")?;
        job.job.created_at = admitted;
        job.job.updated_at = admitted;
        job.submitted_at = admitted;
        job.not_before = admitted;
        store.admit(&job)?;
        let id = &job.job.id;
        let claimed = claim_for(&store, id, admitted)?;
        let expired = store.get(id)?;
        let mut foreign = expired.clone();
        foreign.scope = harw_job_core::JobScope::new(
            harw_types::TenantId::from_str("another-tenant"),
            job.scope.workspace().clone(),
            job.scope.submitter().clone(),
        );
        assert!(!store.reconcile_expired_exact(&foreign)?);
        assert_eq!(store.get(id)?, expired);
        // A scanner holding the old row wakes late. The durable heartbeat
        // happened within the first lease and extended the same token.
        store.renew(&RenewalRequest {
            token: claimed.token,
            now: heartbeat,
        })?;
        let renewed = store.get(id)?;
        assert_eq!(renewed.lease_epoch, expired.lease_epoch);
        assert!(!store.reconcile_expired_exact(&expired)?);
        assert!(!store.reconcile_expired_exact(&renewed)?);
        assert_eq!(store.get(id)?, renewed);
        let mut other = job.clone();
        other.job.id = WorkId::from_str("abandoned");
        store.admit(&other)?;
        let _claim = claim_for(&store, &other.job.id, admitted)?;
        let abandoned = store.get(&other.job.id)?;
        assert!(store.reconcile_expired_exact(&abandoned)?);
        assert!(!store.reconcile_expired_exact(&abandoned)?);
        assert_eq!(store.get(id)?, renewed);
        Ok(())
    }

    #[test]
    fn exact_claim_refuses_changed_ready_input_without_acquiring_a_lease() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let reviewed = record("targeted-claim")?;
        let mut current = reviewed.clone();
        current.input = serde_json::json!({"task": "different"});
        store.admit(&current)?;
        let request = ClaimRequest {
            worker_id: "targeted-worker".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        };
        assert!(matches!(
            store.claim_exact(&reviewed, &request),
            Err(SessionStoreError::JobClaimChanged { .. })
        ));
        assert_eq!(store.get(&reviewed.job.id)?, current);
        assert!(matches!(
            store.claim_worker_exact(&current, &request, || false),
            Err(SessionStoreError::JobClaimChanged { .. })
        ));
        assert_eq!(store.get(&reviewed.job.id)?, current);
        let acquired = store.claim_exact(&current, &request)?;
        assert_eq!(acquired.job.id, current.job.id);
        assert_eq!(acquired.token.epoch, 1);
        assert!(matches!(
            store.claim_exact(&current, &request),
            Err(SessionStoreError::JobClaimChanged { .. })
        ));
        Ok(())
    }

    #[test]
    fn issued_worker_claim_is_bound_to_original_store_and_real_publication() -> TestResult {
        let temp=tempfile::tempdir()?;
        let original=Arc::new(JobStore::new(temp.path()));
        let row=record("issued-worker-proof")?;
        original.admit(&row)?;
        let request=ClaimRequest {
            worker_id:"fixture-worker".into(),lease_ttl:SignedDuration::from_secs(60),
            now:Timestamp::now(),
        };
        assert!(matches!(original.claim_worker_exact_issued(&row,&request,||false),
            Err(SessionStoreError::JobClaimChanged {..})));
        assert_eq!(original.get(&row.job.id)?,row);
        let issued=original.claim_worker_exact_issued(&row,&request,||true)?;
        let shared=Arc::clone(&original);
        let claim=issued.claim_for(&shared).ok_or(TestError::Missing("issued claim"))?;
        assert_eq!(claim.job.id,row.job.id);
        assert_eq!(claim.token.epoch,1);
        let current=original.get(&row.job.id)?;
        assert_eq!(current.lease.as_ref(),Some(&claim.lease));
        let reopened=Arc::new(JobStore::new(temp.path()));
        assert_eq!(reopened.get(&row.job.id)?,current);
        assert!(issued.claim_for(&reopened).is_none());
        assert!(original.claim_worker_exact_issued(&row,&request,||true).is_err());
        assert_eq!(original.get(&row.job.id)?,current);
        drop(original);
        drop(shared);
        // The provenance object does not keep a retired store alive.
        assert!(issued.claim_for(&reopened).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn issued_worker_source_refuses_same_path_replacement_and_never_renews_it() -> TestResult {
        use std::fs;
        let temp=tempfile::tempdir()?;
        let jobs=Arc::new(JobStore::new(temp.path()));
        let mut row=record("physical-claim")?;
        row.job.kind=JobKind::Custom("work_driver".into());
        jobs.admit(&row)?;
        let replacement=JobStore::new(&temp.path().join("replacement"));
        replacement.admit(&row)?;
        let moved=temp.path().join("moved");
        let request=ClaimRequest{
            worker_id:"fixture".into(),lease_ttl:SignedDuration::from_secs(60),now:Timestamp::now(),
        };
        // At the actual post-sync claim gate, replace the pathname with an
        // independently created store containing byte-equivalent Ready data.
        let result=jobs.claim_worker_exact_issued(&row,&request,||{
            fs::rename(jobs.root(),&moved).is_ok()
                && fs::rename(replacement.root(),jobs.root()).is_ok()
        });
        assert!(matches!(result,Err(SessionStoreError::JobClaimChanged{..})));
        let old=RecordStore::<StoredJob>::open_existing_ambient(&moved).map_err(ctx("old source"))?
            .ok_or(TestError::Missing("original physical source"))?;
        assert_eq!(old.load(row.job.id.as_str()).map_err(ctx("original row"))?,row);
        assert_eq!(jobs.get(&row.job.id)?,row);
        fs::rename(jobs.root(),replacement.root())?;
        fs::rename(&moved,jobs.root())?;
        let watch=jobs.watch_driver_start(&row).ok_or(TestError::Missing("watch"))?;
        let issued=jobs.claim_worker_exact_issued(&row,&ClaimRequest{now:Timestamp::now(),..request.clone()},||true)?;
        let (first,_)=watch.observed(&jobs,&issued).ok_or(TestError::Missing("original publisher"))?;
        let current=jobs.get(&row.job.id)?;
        assert_eq!(*first,current);
        let prepared=issued.prepare_worker_start(&jobs).ok_or(TestError::Missing("prepared"))?;
        fs::rename(jobs.root(),&moved)?;
        let copied=RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(ctx("copied source"))?;
        copied.create(&current).map_err(ctx("copy row"))?;
        assert!(same_source_root(&issued.source,&old));
        assert!(!same_source_root(&issued.source,&copied));
        // A copy of the exact active row including bearer lease is not the
        // issuer's physical store. Prepared startup independently refuses it
        // before any renewal, even without calling claim_for on the copy.
        assert!(jobs.hold_prepared_worker_start(prepared,request.lease_ttl).is_err());
        assert_eq!(copied.load(row.job.id.as_str()).map_err(ctx("copied row"))?,current);
        assert_eq!(old.load(row.job.id.as_str()).map_err(ctx("original row"))?,current);
        assert!(issued.claim_for(&jobs).is_none());
        assert!(watch.observed(&jobs,&issued).is_none());
        // Restoring the physical root does not revive an observed failure.
        fs::rename(jobs.root(),temp.path().join("discarded"))?;
        fs::rename(&moved,jobs.root())?;
        assert!(issued.claim_for(&jobs).is_none());
        assert_eq!(jobs.get(&row.job.id)?,current);
        Ok(())
    }

    #[test]
    fn checked_direct_driver_admission_refuses_without_publishing_or_reusing_metadata() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let mut row = record("direct-checked")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        let checked = std::cell::Cell::new(false);
        assert!(matches!(jobs.admit_direct_work_driver_checked(&row, || {
            checked.set(true);
            false
        }), Err(SessionStoreError::JobClaimChanged { .. })));
        assert!(checked.get());
        assert!(matches!(jobs.get(&row.job.id), Err(SessionStoreError::JobNotFound { .. })));
        let mut wrong = row.clone();
        wrong.input["admitted_launch_digest"] = serde_json::Value::Null;
        checked.set(false);
        assert!(jobs.admit_direct_work_driver_checked(&wrong, || {
            checked.set(true); true
        }).is_err());
        assert!(!checked.get());
        jobs.store()?.write_sidecar(WORK_DRIVER_LAUNCHES, row.job.id.as_str(), &[1;32]).map_err(ctx("launch metadata"))?;
        assert!(jobs.admit_direct_work_driver_checked(&row, || {
            checked.set(true); true
        }).is_err());
        assert!(!checked.get());
        assert!(matches!(jobs.get(&row.job.id), Err(SessionStoreError::JobNotFound { .. })));
        for (id, kind) in [("direct-checked-checkpoint", "work_driver"),
            ("direct-checked-approval", APPROVALS_KIND),
            ("direct-checked-personal", WORK_DRIVER_PERSONAL_ROUTES)] {
            let mut prior = row.clone();
            prior.job.id = WorkId::from_str(id);
            jobs.store()?.write_sidecar(kind, id, b"prior binding").map_err(ctx("prior binding"))?;
            assert!(jobs.admit_direct_work_driver_checked(&prior, || {
                checked.set(true); true
            }).is_err());
            assert!(!checked.get());
            assert!(matches!(jobs.get(&prior.job.id), Err(SessionStoreError::JobNotFound { .. })));
        }
        let mut fresh = row.clone();
        fresh.job.id = WorkId::from_str("direct-checked-fresh");
        jobs.admit_direct_work_driver_checked(&fresh, || true)?;
        assert_eq!(jobs.get(&fresh.job.id)?, fresh);
        assert!(matches!(jobs.admit_direct_work_driver_checked(&fresh, || {
            checked.set(true); true
        }), Err(SessionStoreError::JobAlreadyExists { .. })));
        assert!(!checked.get());
        Ok(())
    }

    #[test]
    fn checked_direct_driver_report_preserves_pre_link_refusal_and_collision() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let mut row = record("direct-report")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        let result = jobs.admit_direct_work_driver_checked_report(&row, || false);
        assert!(matches!(result, Err(error) if error.stage == CheckedCreateStage::PredicateRefused));
        assert!(matches!(jobs.get(&row.job.id), Err(SessionStoreError::JobNotFound { .. })));
        jobs.admit_direct_work_driver_checked_report(&row, || true).map_err(|failure| failure.error)?;
        let checked = std::cell::Cell::new(false);
        let result = jobs.admit_direct_work_driver_checked_report(&row, || {
            checked.set(true);
            true
        });
        assert!(matches!(result, Err(error) if error.stage == CheckedCreateStage::BeforeLink &&
            matches!(&error.error, SessionStoreError::JobAlreadyExists { .. })));
        assert!(!checked.get());
        assert_eq!(jobs.get(&row.job.id)?, row);
        Ok(())
    }

    #[test]
    fn driver_start_watch_requires_its_original_issued_claim_and_store() -> TestResult {
        let temp = tempfile::tempdir()?;
        let original = Arc::new(JobStore::new(temp.path()));
        let reopened = Arc::new(JobStore::new(temp.path()));
        let mut row = record("start-watch")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        original.admit(&row)?;
        let watch = original.watch_driver_start(&row).ok_or(TestError::Missing("watch"))?;
        // Both stores may see Ready, but only the claiming store publishes.
        let foreign_watch = reopened.watch_driver_start(&row).ok_or(TestError::Missing("foreign watch"))?;
        let request = ClaimRequest {
            worker_id: "fixture-worker".into(), lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        };
        let issued = original.claim_worker_exact_issued(&row, &request, || true)?;
        let (seen, pin) = watch.observed(&original, &issued).ok_or(TestError::Missing("observed"))?;
        assert_eq!(seen, &original.get(&row.job.id)?);
        assert!(watch.observed(&reopened, &issued).is_none());
        assert!(foreign_watch.observed(&original, &issued).is_none());
        assert!(original.watch_driver_start(&row).is_none());
        let mut other = record("other-start-watch")?;
        other.job.kind = JobKind::Custom("work_driver".into());
        reopened.admit(&other)?;
        let other_issued = reopened.claim_worker_exact_issued(&other, &request, || true)?;
        assert!(watch.observed(&original, &other_issued).is_none());
        assert!(watch.observed(&reopened, &other_issued).is_none());
        // The actual DurableJobRunner::run_existing_claim startup uses
        // hold_live_lease, not a read-only replay. That standalone renewal
        // must not be reclassified as a journal observation.
        let claim = issued.claim_for(&original).ok_or(TestError::Missing("claim"))?;
        let held = original.hold_live_lease(&claim.token)?;
        held.still_live()?;
        drop(held);
        let renewed = original.get(&row.job.id)?;
        assert_eq!(renewed.revision, seen.revision + 1);
        assert!(original.driver_observations(&renewed)?.is_empty());
        assert!(original.pin_driver_first_claim(&renewed).is_none());
        original.append_driver_observation(&claim.token, b"after startup", |_| Ok(()))?;
        let after = original.get(&row.job.id)?;
        let journal = original.driver_observations(&after)?;
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].revision, renewed.revision + 1);
        assert!(original.continued_driver_row(&row.job.id, pin, &journal).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn issued_driver_source_counts_rows_and_journal_under_existing_lock() -> TestResult {
        use harw_job_store::bounded_source::SourceReadBudget;
        use std::fs;
        let temp=tempfile::tempdir()?;
        let jobs=Arc::new(JobStore::new(temp.path()));
        let mut row=record("issued-bounded")?;
        row.job.kind=JobKind::Custom("work_driver".into());
        jobs.admit(&row)?;
        let issued=jobs.claim_worker_exact_issued(&row,&ClaimRequest {
            worker_id:"fixture".into(),lease_ttl:SignedDuration::from_secs(60),now:Timestamp::now(),
        },||true)?;
        let token=&issued.claim_for(&jobs).ok_or(TestError::Missing("issued"))?.token;
        jobs.append_driver_observation(token,b"actual source",|_|Ok(()))?;
        let current=jobs.get(&row.job.id)?;
        let root=jobs.root();
        let row_bytes=fs::metadata(root.join("records").join("issued-bounded.json"))?.len();
        let journal=root.join("work-driver-observations-v1");
        let entry_bytes=fs::metadata(journal.join("item-000-issued-bounded.json"))?.len();
        let tip_bytes=fs::metadata(journal.join("tip-issued-bounded.json"))?.len();
        let bytes=2*row_bytes+entry_bytes+tip_bytes;
        let new=|n|SourceReadBudget::new(n).ok_or(TestError::Missing("source budget"));
        let budget=new(2*bytes+1)?;
        let first=jobs.bounded_issued_driver_source(&issued,&current,1,&budget,||true)?;
        assert_eq!(first.len(),1);
        assert!(first==jobs.driver_observations(&current)?);
        assert_eq!(budget.used_bytes(),bytes);
        let again=jobs.bounded_issued_driver_source(&issued,&current,1,&budget,||true)?;
        assert!(first==again);
        assert_eq!(budget.used_bytes(),2*bytes);
        assert_eq!(jobs.get(&row.job.id)?,current);
        for (limit,max_records) in [(bytes,1),(1024*1024,0)]{
            let short=new(limit)?;
            assert!(jobs.bounded_issued_driver_source(&issued,&current,max_records,&short,||true).is_err());
            assert!(!short.available());
            assert!(short.used_bytes()<=limit);
        }
        let canceled=new(1024*1024)?;
        assert!(jobs.bounded_issued_driver_source(&issued,&current,1,&canceled,||false).is_err());
        assert_eq!(canceled.used_bytes(),0);
        let reopened=Arc::new(JobStore::new(temp.path()));
        let foreign=new(1024*1024)?;
        assert!(reopened.bounded_issued_driver_source(&issued,&current,1,&foreign,||true).is_err());
        assert_eq!(foreign.used_bytes(),0);

        // A real exclusive lock blocks the bounded shared reader, with
        // neither a retry nor a payload read. A missing lock stays missing.
        let exclusive=issued.source.lock(row.job.id.as_str()).map_err(ctx("exclusive"))?;
        let busy=new(1024*1024)?;
        assert!(jobs.bounded_issued_driver_source(&issued,&current,1,&busy,||true).is_err());
        assert_eq!(busy.used_bytes(),0);
        assert!(!busy.available());
        drop(exclusive);
        let lock=root.join("locks").join("issued-bounded.lock");
        fs::remove_file(&lock)?;
        let missing=new(1024*1024)?;
        assert!(jobs.bounded_issued_driver_source(&issued,&current,1,&missing,||true).is_err());
        assert_eq!(missing.used_bytes(),0);
        assert!(!lock.exists());
        assert_eq!(jobs.get(&row.job.id)?,current);
        Ok(())
    }

    #[test]
    fn bounded_direct_journal_counts_repeated_reads_and_refuses_partial_history() -> TestResult {
        let temp=tempfile::tempdir()?;
        let jobs=JobStore::new(temp.path());
        let mut row=record("bounded-driver")?;
        row.job.kind=harw_job_core::JobKind::Custom("work_driver".into());
        jobs.admit(&row)?;
        let claim=claim_for(&jobs,&row.job.id,Timestamp::now())?;
        jobs.append_driver_observation(&claim.token,b"one evidence",|_|Ok(()))?;
        let current=jobs.get(&row.job.id)?;
        let mut budget=DriverJournalReadBudget::new(1_000_000,1).ok_or(TestError::Missing("budget"))?;
        let first=jobs.bounded_direct_driver_observations(&current,&claim.token,&mut budget,||true)?;
        let cost=budget.used_bytes();
        assert_eq!(first.len(),1);
        assert!(cost>0);
        let again=jobs.bounded_direct_driver_observations(&current,&claim.token,&mut budget,||true)?;
        assert!(again==first);
        assert_eq!(budget.used_bytes(),2*cost);
        assert_eq!(jobs.get(&row.job.id)?,current);
        for (bytes,records) in [(cost.saturating_sub(1),1),(1_000_000,0)] {
            let mut short=DriverJournalReadBudget::new(bytes,records).ok_or(TestError::Missing("short"))?;
            assert!(jobs.bounded_direct_driver_observations(&current,&claim.token,&mut short,||true).is_err());
            assert!(!short.available());
        }
        let mut stopped=DriverJournalReadBudget::new(1_000_000,1).ok_or(TestError::Missing("stopped"))?;
        let mut checks=0;
        assert!(jobs.bounded_direct_driver_observations(&current,&claim.token,&mut stopped,||{
            checks+=1; checks<4
        }).is_err());
        assert!(!stopped.available());
        assert!(jobs.bounded_direct_driver_observations(&current,&claim.token,&mut stopped,||true).is_err());
        assert_eq!(jobs.get(&row.job.id)?,current);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bounded_job_policy_owns_one_source_budget_across_selection_and_readback()->TestResult{
        use harw_job_store::bounded_source::SourceReadBudget;
        use harw_types::job_owned_review::{JobOwnedReviewPolicy,JobOwnedReviewPurpose,JobOwnedReviewSource};
        use harw_types::ReviewDecision;
        use job_owned_policy::{JobOwnedPolicyRefusal as E,JobOwnedPolicyResponse};
        let human=Principal::trusted_ingress(PrincipalKind::Human,"test-operator",IngressSurface::Tui,PermissionTier::Operator);
        let tenant=TenantId::from_str("test-tenant");
        let workspace=WorkspaceId::from_str("test-workspace");
        let digest=ContentDigest::of(b"bounded fixture policy");
        for case in ["success","short","replacement","no-read","revoked","changed","cognition","cognition-revoked"]{
            let temp=tempfile::tempdir()?;
            let jobs=Arc::new(JobStore::new(temp.path()));
            let mut row=record(case)?;
            row.job.kind=JobKind::Custom("work_driver".into());
            row.input=serde_json::json!({"goal_id":"g","plan_id":"p","requested_by":"test-operator","tenant":"test-tenant"});
            jobs.admit(&row)?;
            let issued=jobs.claim_worker_exact_issued(&row,&ClaimRequest {
                worker_id:"fixture".into(),lease_ttl:SignedDuration::from_secs(60),now:Timestamp::now(),
            },||true)?;
            let token=issued.claim_for(&jobs).ok_or(TestError::Missing("issued"))?.token.clone();
            jobs.append_driver_observation(&token,b"fixture source",|_|Ok(()))?;
            let current=jobs.get(&row.job.id)?;
            let policy=JobOwnedReviewPolicy{
                purpose:JobOwnedReviewPurpose::EncodeCommandEvidenceV1,work:row.job.id.clone(),
                scope_commitment:jobs.job_owned_review_scope(&row)?,target_commitment:digest,
                epoch:token.epoch,attempt:1,from_goal_revision:2,through_goal_revision:5,plan_revision:3,
                asset:digest,release:digest,partition:digest,max_calls:2,max_millis_each:10_000,
                max_total_millis:15_000,max_observations:8,
                cognition_followup:case.starts_with("cognition").then(||harw_types::job_owned_review::JobOwnedCognitionFollowup{
                    asset:ContentDigest::of(b"cognitive owner"),release:ContentDigest::of(b"cognitive release"),
                    partition:ContentDigest::of(b"cognitive partition"),junction_spec:ContentDigest::of(b"junction"),
                    program:ContentDigest::of(b"program"),max_millis:10_000,max_rows:8}),
                max_source_bytes:if case=="short"{64}else{1024*1024},
                expires_at:Timestamp::now().checked_add(SignedDuration::from_secs(120)).map_err(ctx("expiry"))?,
            };
            let pending=jobs.prepare_job_owned_policy(&issued,policy.clone()).map_err(ctx("pending"))?;
            let request=pending.request().clone();
            let review_digest=pending.digest();
            let mut owner=pending.resolve(&jobs,JobOwnedPolicyResponse{
                request:&request,digest:review_digest,decision:ReviewDecision::ApprovedOnce,
                principal:&human,tenant:&tenant,workspace:&workspace,
            }).map_err(ctx("approved"))?;
            let stop=owner.revocation();
            if case=="short" {
                assert!(owner.reserve_bounded(&jobs,5000).is_err());
                // The actual row was too large; even reservation failure
                // has consumed the invocation and entire requested time.
                assert_eq!(owner.remaining(),(1,10_000));
                assert_eq!(jobs.get(&row.job.id)?,current);
                continue;
            }
            let mut first_stamp=None;
            {
                let mut held=owner.reserve_bounded(&jobs,5000).map_err(ctx("bounded reservation"))?;
                let initial=held.used_source_bytes();
                let row_len=std::fs::metadata(jobs.root().join("records").join(format!("{}.json",row.job.id)))?.len();
                assert_eq!(initial,2*row_len);
                if case=="revoked"{stop.revoke();}
                let observed=held.observe(&jobs,&issued,|current,max,budget,live|{
                    if case=="no-read"{return Some(Vec::new());}
                    if case=="replacement"{
                        // A trusted but mistaken host can attempt unrelated
                        // I/O; it cannot overwrite the approved borrowed
                        // allocation or return those bytes as its progress.
                        let other=SourceReadBudget::new(u64::from(policy.max_source_bytes))?;
                        return jobs.bounded_issued_driver_source(&issued,current,max,&other,live).ok();
                    }
                    jobs.bounded_issued_driver_source(&issued,current,max,budget,live).ok()
                });
                if matches!(case,"replacement"|"no-read"|"revoked"){
                    assert!(observed.is_err());
                    assert!(!held.live());
                }else{
                    let entries=observed.map_err(ctx("bounded source"))?;
                    assert_eq!(entries.len(),1);
                    assert!(held.used_source_bytes()>initial+4*row_len);
                    let source=JobOwnedReviewSource{
                        work:row.job.id.clone(),job_revision:current.revision,attempt:1,epoch:token.epoch,
                        lease_commitment:token.endpoint_commitment(),scope_commitment:policy.scope_commitment,
                        target_commitment:policy.target_commitment,goal_revision:4,plan_revision:3,
                        coverage_digest:digest,observations:1,
                    };
                    let selected=held.select_source(&jobs,&source).map_err(ctx("select measured source"))?;
                    let stamp=held.selected_stamp().ok_or(TestError::Missing("selected allocation"))?;
                    assert!(held.owns_stamp(&stamp));
                    first_stamp=Some(stamp);
                    let after_selection=held.used_source_bytes();
                    if case=="changed"{
                        drop(jobs.hold_live_lease(&token)?);
                        assert!(held.observe(&jobs,&issued,|current,max,budget,live|
                            jobs.bounded_issued_driver_source(&issued,current,max,budget,live).ok()).is_err());
                        assert!(!held.live());
                    }else{
                        assert!(matches!(held.select_source(&jobs,&source),Err(E::AlreadySelected)));
                        let again=held.observe(&jobs,&issued,|current,max,budget,live|
                            jobs.bounded_issued_driver_source(&issued,current,max,budget,live).ok())
                            .map_err(ctx("bounded readback"))?;
                        assert!(again==entries);
                        assert!(held.used_source_bytes()>after_selection);
                        let follow=policy.cognition_followup.clone().unwrap_or(harw_types::job_owned_review::JobOwnedCognitionFollowup{
                            asset:ContentDigest::of(b"cognitive owner"),release:ContentDigest::of(b"cognitive release"),
                            partition:ContentDigest::of(b"cognitive partition"),junction_spec:ContentDigest::of(b"junction"),
                            program:ContentDigest::of(b"program"),max_millis:10_000,max_rows:8});
                        let cognitive=harw_types::job_owned_review::JobOwnedCognitionRequest{
                            encoder_review:selected.clone(),encoder_approval:review_digest,
                            junction_spec:follow.junction_spec,program:follow.program,
                            encoder_payload:ContentDigest::of(b"bare"),paired_payload:ContentDigest::of(b"paired"),
                            asset:follow.asset,release:follow.release,partition:follow.partition,rows:1,max_millis:5000};
                        assert!(matches!(held.take_cognition_followup(&jobs,&issued,cognitive.clone(),||true),Err(E::InvalidSource)));
                        held.recheck_selected(&jobs,&selected,&source).map_err(ctx("final exact source"))?;
                        if case.starts_with("cognition"){
                            let prepared=held.take_cognition_followup(&jobs,&issued,cognitive.clone(),||true).map_err(ctx("cognitive custody"))?;
                            assert!(matches!(held.take_cognition_followup(&jobs,&issued,cognitive.clone(),||true),Err(E::Exhausted)));
                            let reservation=prepared.reserve(&jobs,&issued,&cognitive,||true).map_err(ctx("cognitive reservation"))?;
                            let abort=reservation.abort_probe();
                            assert!(!abort());
                            if case=="cognition-revoked"{
                                stop.revoke();
                                assert!(abort());
                                assert!(reservation.finish(&jobs,&issued,&cognitive,||true).is_err());
                            }else{
                                reservation.finish(&jobs,&issued,&cognitive,||true).map_err(ctx("cognitive finish"))?;
                            }
                            assert!(abort());
                        }else{
                            assert!(matches!(held.take_cognition_followup(&jobs,&issued,cognitive,||true),Err(E::Denied)));
                        }
                        assert!(!held.live());
                        assert!(matches!(held.recheck_selected(&jobs,&selected,&source),Err(E::AlreadySelected)));
                    }
                }
            }
            assert_eq!(owner.remaining(),(1,10_000));
            if case=="success"{
                let old_stamp=first_stamp.ok_or(TestError::Missing("first allocation"))?;
                let mut second=owner.reserve_bounded(&jobs,5000).map_err(ctx("second allocation"))?;
                let entries=second.observe(&jobs,&issued,|row,max,budget,live|
                    jobs.bounded_issued_driver_source(&issued,row,max,budget,live).ok()).map_err(ctx("second source"))?;
                let source=JobOwnedReviewSource{
                    work:row.job.id.clone(),job_revision:current.revision,attempt:1,epoch:token.epoch,
                    lease_commitment:token.endpoint_commitment(),scope_commitment:policy.scope_commitment,
                    target_commitment:policy.target_commitment,goal_revision:4,plan_revision:3,
                    coverage_digest:digest,observations:u16::try_from(entries.len()).map_err(ctx("count"))?,
                };
                let _selected=second.select_source(&jobs,&source).map_err(ctx("second selection"))?;
                assert!(!second.owns_stamp(&old_stamp));
                assert!(second.selected_stamp().is_some_and(|stamp|second.owns_stamp(&stamp)));
            }
            if case!="changed"{assert_eq!(jobs.get(&row.job.id)?,current);}
        }
        Ok(())
    }

    #[test]
    fn job_owned_policy_requires_exact_human_review_and_spends_before_source() -> TestResult {
        use harw_types::job_owned_review::{JobOwnedReviewPolicy,JobOwnedReviewPurpose,JobOwnedReviewSource};
        use harw_types::ReviewDecision;
        use job_owned_policy::{JobOwnedPolicyRefusal as E,JobOwnedPolicyResponse};
        let human=Principal::trusted_ingress(PrincipalKind::Human,"test-operator",IngressSurface::Tui,PermissionTier::Operator);
        let model=Principal::trusted_ingress(PrincipalKind::Model,"test-operator",IngressSurface::Tui,PermissionTier::Operator);
        let wrong=Principal::trusted_ingress(PrincipalKind::Human,"other",IngressSurface::Tui,PermissionTier::Operator);
        let tenant=TenantId::from_str("test-tenant");
        let workspace=WorkspaceId::from_str("test-workspace");
        let digest=ContentDigest::of(b"fixture policy");
        let other=ContentDigest::of(b"wrong");
        for case in ["model","wrong-human","wrong-workspace","wrong-digest","rejected","retired","approved","revoked","physical-replacement"] {
            let temp=tempfile::tempdir()?;
            let jobs=Arc::new(JobStore::new(temp.path()));
            let reopened=Arc::new(JobStore::new(temp.path()));
            let mut row=record(case)?;
            row.job.kind=JobKind::Custom("work_driver".into());
            row.input=serde_json::json!({"goal_id":"g","plan_id":"p","requested_by":"test-operator","tenant":"test-tenant"});
            jobs.admit(&row)?;
            let issued=jobs.claim_worker_exact_issued(&row,&ClaimRequest {
                worker_id:"fixture".into(),lease_ttl:SignedDuration::from_secs(60),now:Timestamp::now(),
            },||true)?;
            let token=issued.claim_for(&jobs).ok_or(TestError::Missing("issued"))?.token.clone();
            let policy=JobOwnedReviewPolicy {
                purpose:JobOwnedReviewPurpose::EncodeCommandEvidenceV1,work:row.job.id.clone(),
                scope_commitment:jobs.job_owned_review_scope(&row)?,target_commitment:digest,
                epoch:token.epoch,attempt:1,from_goal_revision:2,through_goal_revision:5,plan_revision:3,
                asset:digest,release:digest,partition:digest,max_calls:2,max_millis_each:10_000,
                max_total_millis:15_000,max_observations:8,cognition_followup:None,max_source_bytes:4096,
                expires_at:Timestamp::now().checked_add(SignedDuration::from_secs(120)).map_err(ctx("expiry"))?,
            };
            assert!(matches!(reopened.prepare_job_owned_policy(&issued,policy.clone()),Err(E::ForeignOwner)));
            let mut bad_scope=policy.clone();bad_scope.scope_commitment=other;
            assert!(matches!(jobs.prepare_job_owned_policy(&issued,bad_scope),Err(E::InvalidDeclaration)));
            let pending=jobs.prepare_job_owned_policy(&issued,policy.clone()).map_err(ctx("pending"))?;
            assert!(pending.notice().is_some());
            assert!(matches!(jobs.prepare_job_owned_policy(&issued,policy.clone()),Err(E::AlreadyPrepared)));
            let request=pending.request().clone();
            let expected_digest=pending.digest();
            let wrong_workspace=WorkspaceId::from_str("other-workspace");
            let response=JobOwnedPolicyResponse {
                request:&request,digest:if case=="wrong-digest"{other}else{expected_digest},
                decision:if case=="rejected"{ReviewDecision::Rejected}else{ReviewDecision::ApprovedOnce},
                principal:if case=="model"{&model}else if case=="wrong-human"{&wrong}else{&human},
                tenant:&tenant,workspace:if case=="wrong-workspace"{&wrong_workspace}else{&workspace},
            };
            if case=="retired" {
                let before=jobs.get(&row.job.id)?;
                drop(issued);
                assert!(matches!(pending.resolve(&jobs,response),Err(E::Revoked)));
                assert_eq!(jobs.get(&row.job.id)?,before);
                continue;
            }
            #[cfg(unix)]
            if case=="physical-replacement" {
                let current=jobs.get(&row.job.id)?;
                let moved=temp.path().join("old-jobs");
                std::fs::rename(jobs.root(),&moved)?;
                let copied=RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(ctx("copied source"))?;
                copied.create(&current).map_err(ctx("copy row"))?;
                assert!(matches!(pending.resolve(&jobs,response),Err(E::Revoked)));
                assert_eq!(copied.load(row.job.id.as_str()).map_err(ctx("copied row"))?,current);
                assert_eq!(issued.source.load(row.job.id.as_str()).map_err(ctx("issued row"))?,current);
                assert!(issued.claim_for(&jobs).is_none());
                continue;
            }
            #[cfg(not(unix))]
            if case=="physical-replacement" {continue;}
            if case=="approved" {
                // Honest intervening renewal changes the job revision, not
                // the reviewed immutable policy. Later selection is exact.
                drop(jobs.hold_live_lease(&token)?);
            }
            let before=jobs.get(&row.job.id)?;
            let approved=pending.resolve(&jobs,response);
            if !matches!(case,"approved"|"revoked") {
                assert!(approved.is_err());
                assert_eq!(jobs.get(&row.job.id)?,before);
                continue;
            }
            let mut owner=approved.map_err(ctx("approved policy"))?;
            assert_eq!(owner.review_digest(),expected_digest);
            let stop=owner.revocation();
            let mut source=JobOwnedReviewSource {
                work:row.job.id.clone(),job_revision:before.revision,attempt:1,epoch:token.epoch,
                lease_commitment:token.endpoint_commitment(),scope_commitment:policy.scope_commitment,
                target_commitment:policy.target_commitment,goal_revision:4,plan_revision:3,
                coverage_digest:digest,observations:2,
            };
            {
                let mut held=owner.reserve(&jobs,5000).map_err(ctx("reserve"))?;
                assert_eq!(held.source_limits(),(8,4096));
                if case=="revoked" {
                    stop.revoke();
                    assert!(!held.live());
                    assert!(matches!(held.select(&jobs,&source,512),Err(E::Revoked)));
                } else {
                    let review=held.select(&jobs,&source,512).map_err(ctx("select"))?;
                    assert!(held.recheck_selected(&jobs,&review,&source).is_ok());
                    assert!(matches!(held.select(&jobs,&source,512),Err(E::AlreadySelected)));
                    source.coverage_digest=other;
                    assert!(held.recheck_selected(&jobs,&review,&source).is_err());
                    source.coverage_digest=digest;
                    // Current exact-source decision is never valid after
                    // a separate job revision even under the same policy.
                    drop(jobs.hold_live_lease(&token)?);
                    assert!(held.recheck_selected(&jobs,&review,&source).is_err());
                }
            }
            assert_eq!(owner.remaining(),(1,10000));
            if case=="revoked" {
                assert!(matches!(owner.reserve(&jobs,1000),Err(E::Revoked)));
                assert_eq!(jobs.get(&row.job.id)?,before);
            } else {
                let current=jobs.get(&row.job.id)?;
                source.job_revision=current.revision;
                {
                    let mut held=owner.reserve(&jobs,3000).map_err(ctx("second reservation"))?;
                    assert!(matches!(held.select(&jobs,&source,4097),Err(E::InvalidSource)));
                    assert!(matches!(held.select(&jobs,&source,512),Err(E::AlreadySelected)));
                }
                assert_eq!(owner.remaining(),(0,7000));
                assert!(matches!(owner.reserve(&jobs,1000),Err(E::Exhausted)));
                assert_eq!(jobs.get(&row.job.id)?,current);
            }
        }
        Ok(())
    }

    #[test]
    fn issued_worker_start_preserves_only_the_exact_published_first_renewal() -> TestResult {
        let temp = tempfile::tempdir()?;
        let original = Arc::new(JobStore::new(temp.path()));
        let reopened = Arc::new(JobStore::new(temp.path()));
        let request = ClaimRequest {
            worker_id: "fixture-worker".into(), lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        };
        for (id, prior_heartbeat, foreign_consumer) in [
            ("exact-start", false, false), ("prior-heartbeat", true, false),
            ("foreign-start", false, true),
        ] {
            let mut row = record(id)?;
            row.job.kind = JobKind::Custom("work_driver".into());
            original.admit(&row)?;
            let watch = original.watch_driver_start(&row).ok_or(TestError::Missing("watch"))?;
            let request = ClaimRequest { now: Timestamp::now(), ..request.clone() };
            let issued = original.claim_worker_exact_issued(&row, &request, || true)?;
            let (first, pin) = watch.observed(&original, &issued).ok_or(TestError::Missing("first"))?;
            let token = &issued.claim_for(&original).ok_or(TestError::Missing("claim"))?.token;
            assert!(issued.prepare_worker_start(&reopened).is_none());
            let prepared = issued.prepare_worker_start(&original).ok_or(TestError::Missing("prepared"))?;
            assert!(issued.prepare_worker_start(&original).is_none());
            if foreign_consumer {
                assert!(reopened.hold_prepared_worker_start(prepared, request.lease_ttl).is_err());
                assert_eq!(original.get(&row.job.id)?, *first);
                continue;
            }
            if prior_heartbeat {
                drop(original.hold_live_lease(token)?);
            }
            let (held, renewed) = original.hold_prepared_worker_start(prepared, request.lease_ttl)?;
            held.still_live()?;
            assert_eq!(renewed.token, *token);
            drop(held);
            let startup = original.get(&row.job.id)?;
            assert_eq!(startup.revision, if prior_heartbeat { 3 } else { 2 });
            assert!(original.driver_observations(&startup)?.is_empty());
            assert!(original.continued_driver_row(&row.job.id, pin, &[]).is_none());
            // The real WorkDriver begins by reading its checkpoint even
            // when absent; this read must not create another renewal gap.
            assert_eq!(original.read_claimed_work_driver_state(token)?, None);
            assert_eq!(original.get(&row.job.id)?, startup);
            original.append_driver_observation(token, b"actual observation", |_| Ok(()))?;
            let after = original.get(&row.job.id)?;
            let journal = original.driver_observations(&after)?;
            assert_eq!(journal.len(), 1);
            assert_eq!(journal[0].revision, startup.revision + 1);
            let continued = original.continued_driver_row_and_first_revision(&row.job.id, pin, &journal);
            if prior_heartbeat {
                assert!(continued.is_none());
            } else {
                assert_eq!(continued, Some((after.clone(), 3)));
                // The startup renewal was not a journal entry and cannot be
                // repeated as an excuse to accept later ordinary heartbeats.
                drop(original.hold_live_lease(token)?);
                original.append_driver_observation(token, b"after unrelated heartbeat", |_| Ok(()))?;
                let later = original.get(&row.job.id)?;
                let entries = original.driver_observations(&later)?;
                assert!(original.continued_driver_row(&row.job.id, pin, &entries).is_none());
            }
        }
        let mut row = record("retired-start")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        original.admit(&row)?;
        let request = ClaimRequest { now: Timestamp::now(), ..request.clone() };
        let issued = original.claim_worker_exact_issued(&row, &request, || true)?;
        let prepared = issued.prepare_worker_start(&original).ok_or(TestError::Missing("prepared retire"))?;
        let before = original.get(&row.job.id)?;
        drop(issued);
        assert!(original.hold_prepared_worker_start(prepared, request.lease_ttl).is_err());
        assert_eq!(original.get(&row.job.id)?, before);
        Ok(())
    }

    fn sample_trace() -> TraceContext {
        TraceContext {
            trace_id: "a".repeat(32),
            span_id: "b".repeat(16),
            parent_span_id: None,
        }
    }

    #[test]
    fn admitted_job_with_trace_context_roundtrips_through_the_real_store_path() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let admitted = StoredJob {
            trace: Some(sample_trace()),
            ..record("work-traced")?
        };

        store.admit(&admitted)?;

        let persisted = store.get(&WorkId::from_str("work-traced"))?;
        assert_eq!(persisted, admitted);
        assert_eq!(persisted.trace, Some(sample_trace()));
        Ok(())
    }

    #[test]
    fn admitted_job_without_trace_context_roundtrips_through_the_real_store_path() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let admitted = record("work-untraced")?;
        assert_eq!(admitted.trace, None);

        store.admit(&admitted)?;

        let persisted = store.get(&WorkId::from_str("work-untraced"))?;
        assert_eq!(persisted, admitted);
        assert_eq!(persisted.trace, None);
        Ok(())
    }

    #[test]
    fn a_stale_worker_cannot_complete_after_reconciliation_and_reclaim() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        store.admit(&record("work-1")?)?;
        let now = Timestamp::now();
        let first = store.claim(
            &WorkId::from_str("work-1"),
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(1),
                now,
            },
        )?;
        let after_expiry = now
            .checked_add(SignedDuration::from_secs(2))
            .map_err(ctx("now + 2s"))?;
        assert_eq!(
            store
                .reconcile_expired(after_expiry, 100, None)?
                .expired
                .len(),
            1
        );
        let second = store.claim(
            &WorkId::from_str("work-1"),
            &ClaimRequest {
                worker_id: "worker-b".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now: after_expiry
                    .checked_add(SignedDuration::from_secs(2))
                    .map_err(ctx("after_expiry + 2s"))?,
            },
        )?;
        assert!(second.token.epoch > first.token.epoch);
        assert!(matches!(
            store.complete(
                &WorkId::from_str("work-1"),
                &CompleteRequest {
                    token: first.token,
                    completed_at: after_expiry,
                    outcome: JobOutcome::Succeeded {
                        result: serde_json::json!({})
                    },
                },
            ),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        Ok(())
    }

    #[test]
    fn exact_checked_cancel_refuses_stale_or_revoked_then_fences() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let ready = record("work-audio-cancel")?;
        store.admit(&ready)?;
        let id = &ready.job.id;
        let stale = store.get(id)?;
        let now = Timestamp::now();
        let claim = claim_for(&store, id, now)?;
        let request = CancelRequest {
            cancelled_at: now.checked_add(SignedDuration::from_secs(1))
                .map_err(ctx("now + 1s"))?,
            cancelled_by: operator(),
            reason: "owner cancelled dictation".into(),
        };
        let mut called = false;
        let stale_result = store.cancel_exact_checked(&stale, &request, || {
            called = true;
            true
        });
        assert!(matches!(stale_result, Err(SessionStoreError::JobClaimChanged { .. })));
        assert!(!called);
        let current = store.get(id)?;
        assert_eq!(current.job.state, JobState::Running);
        let denied = store.cancel_exact_checked(&current, &request, || false);
        assert!(matches!(denied, Err(SessionStoreError::JobClaimChanged { .. })));
        assert_eq!(store.get(id)?, current);
        let stopped = store.cancel_exact_checked(&current, &request, || true)?;
        assert_eq!(stopped.previous_state, JobState::Running);
        let row = store.get(id)?;
        assert_eq!(row.job.state, JobState::Cancelled);
        assert!(row.lease_epoch > claim.token.epoch);
        assert!(row.lease.is_none());
        Ok(())
    }

    #[test]
    fn cancellation_fences_a_running_lease_and_keeps_scope_immutable() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let admitted = record("work-cancel")?;
        let scope = admitted.scope.clone();
        store.admit(&admitted)?;
        let now = Timestamp::now();
        let claim = store.claim(
            &WorkId::from_str("work-cancel"),
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now,
            },
        )?;
        let cancelled_at = now
            .checked_add(SignedDuration::from_secs(1))
            .map_err(ctx("now + 1s"))?;
        let transition = store.cancel(
            &WorkId::from_str("work-cancel"),
            &CancelRequest {
                cancelled_at,
                cancelled_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
                reason: "operator stopped the task".to_owned(),
            },
        )?;
        assert_eq!(transition.previous_state, JobState::Running);
        assert_eq!(transition.prior_lease, Some(claim.lease.clone()));
        assert_eq!(claim.scope, scope);
        assert!(matches!(
            transition.completion.outcome,
            JobOutcome::Cancelled { .. }
        ));

        let persisted = store.get(&WorkId::from_str("work-cancel"))?;
        assert_eq!(persisted.scope, scope);
        assert_eq!(persisted.job.state, JobState::Cancelled);
        assert!(persisted.lease.is_none());
        assert!(persisted.lease_epoch > claim.token.epoch);
        assert_eq!(persisted.revision, transition.revision);
        assert!(matches!(
            persisted.cancellation,
            Some(JobCancellation {
                cancelled_by: ApprovalActor::Operator { ref id },
                ..
            }) if id == "operator-a"
        ));
        assert!(matches!(
            store.renew(&RenewalRequest {
                token: claim.token,
                now: cancelled_at,
            }),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        Ok(())
    }

    #[test]
    fn cancellation_accepts_pending_and_ready_jobs_without_a_lease() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let now = Timestamp::now();
        let mut pending = record("work-pending")?;
        pending.job.state = JobState::Pending;
        store.admit(&pending)?;
        store.admit(&record("work-ready")?)?;

        for work_id in ["work-pending", "work-ready"] {
            let transition = store.cancel(
                &WorkId::from_str(work_id),
                &CancelRequest {
                    cancelled_at: now,
                    cancelled_by: ApprovalActor::Operator {
                        id: "operator-a".to_owned(),
                    },
                    reason: "superseded".to_owned(),
                },
            )?;
            assert!(matches!(
                transition.previous_state,
                JobState::Pending | JobState::Ready
            ));
            assert!(transition.prior_lease.is_none());
            let persisted = store.get(&WorkId::from_str(work_id))?;
            assert_eq!(persisted.job.state, JobState::Cancelled);
            assert_eq!(persisted.lease_epoch, 0);
        }
        Ok(())
    }

    #[test]
    fn durable_transitions_publish_only_redacted_state_and_revision() -> TestResult {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let store = JobStore::new_with_event_sink(temp.path(), sink.clone());
        let work_id = WorkId::from_str("work-events");
        store.admit(&record(work_id.as_str())?)?;
        let now = Timestamp::now();

        let claim = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now,
            },
        )?;
        let completed_at = now
            .checked_add(SignedDuration::from_secs(1))
            .map_err(ctx("now + 1s"))?;
        store.complete(
            &work_id,
            &CompleteRequest {
                token: claim.token,
                completed_at,
                outcome: JobOutcome::Succeeded {
                    result: serde_json::json!({"secret": "must-not-publish"}),
                },
            },
        )?;

        let events = sink
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            events,
            vec![
                JobLifecycleEvent {
                    work_id: work_id.clone(),
                    state: JobState::Running,
                    revision: 1,
                },
                JobLifecycleEvent {
                    work_id,
                    state: JobState::Completed,
                    revision: 2,
                },
            ]
        );
        let encoded = serde_json::to_string(&events)?;
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("worker-a"));
        Ok(())
    }

    #[test]
    fn cancellation_and_reconciliation_publish_terminal_and_retry_states() -> TestResult {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let store = JobStore::new_with_event_sink(temp.path(), sink.clone());
        let cancelled_id = WorkId::from_str("work-cancel-event");
        store.admit(&record(cancelled_id.as_str())?)?;
        store.cancel(
            &cancelled_id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
                reason: "stop".to_owned(),
            },
        )?;

        let expired_id = WorkId::from_str("work-reconcile-event");
        store.admit(&record(expired_id.as_str())?)?;
        let started = Timestamp::now();
        store.claim(
            &expired_id,
            &ClaimRequest {
                worker_id: "worker-b".to_owned(),
                lease_ttl: SignedDuration::from_secs(1),
                now: started,
            },
        )?;
        let after_expiry = started
            .checked_add(SignedDuration::from_secs(2))
            .map_err(ctx("started + 2s"))?;
        let expired = store.reconcile_expired(after_expiry, 100, None)?;
        assert_eq!(expired.expired.len(), 1);

        let events = sink
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(events[0].state, JobState::Cancelled);
        assert_eq!(events[0].revision, 1);
        assert_eq!(events[1].state, JobState::Running);
        assert_eq!(events[1].revision, 1);
        assert_eq!(events[2].state, JobState::Ready);
        assert_eq!(events[2].revision, 2);
        assert!(events.windows(2).skip(1).all(|pair| pair[1].revision > 0));
        Ok(())
    }

    #[test]
    fn sync_parent_directory_reports_a_missing_directory_without_panicking() -> TestResult {
        let temp = tempfile::tempdir()?;
        let missing = temp.path().join("does-not-exist");

        assert!(matches!(
            sync_parent_directory(&missing),
            Err(SessionStoreError::Io(_))
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn list_skips_symlinked_json_records() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        store.admit(&record("work-regular")?)?;

        let external = temp.path().join("external.json");
        std::fs::write(&external, b"not a durable job")?;
        symlink(&external, store.records_dir().join("work-linked.json"))?;

        let page = store.list(&JobListQuery::default())?;

        assert_eq!(page.jobs.len(), 1);
        assert_eq!(page.jobs[0].job.id, WorkId::from_str("work-regular"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn get_rejects_a_symlinked_job_record_without_reading_its_target() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-linked-read");
        store.admit(&record(work_id.as_str())?)?;

        let path = store.record_path(&work_id)?;
        std::fs::remove_file(&path)?;
        let external = temp.path().join("external-record.json");
        let external_record = record("work-linked-read")?;
        let external_bytes = serde_json::to_vec(&external_record)?;
        std::fs::write(&external, &external_bytes)?;
        symlink(&external, &path)?;

        assert!(matches!(store.get(&work_id), Err(SessionStoreError::Io(_))));
        assert_eq!(std::fs::read(&external)?, external_bytes);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn mutation_rejects_a_symlinked_job_record_without_overwriting_its_target() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-linked-mutate");
        store.admit(&record(work_id.as_str())?)?;

        let path = store.record_path(&work_id)?;
        std::fs::remove_file(&path)?;
        let external = temp.path().join("external-record.json");
        let external_bytes = b"untrusted record target".to_vec();
        std::fs::write(&external, &external_bytes)?;
        symlink(&external, &path)?;

        assert!(matches!(
            store.cancel(
                &work_id,
                &CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by: ApprovalActor::Operator {
                        id: "operator-a".to_owned(),
                    },
                    reason: "stop".to_owned(),
                },
            ),
            Err(SessionStoreError::Io(_))
        ));
        assert_eq!(std::fs::read(&external)?, external_bytes);
        Ok(())
    }

    #[test]
    fn reviewed_routes_cannot_recreate_a_quarantined_attempt() -> TestResult {
        for kind in [JobKind::PYTHON_REVIEWED, JobKind::FRONTEND_PROJECTION] {
            let temp = tempfile::tempdir()?;
            let store = JobStore::new(temp.path());
            let mut row = record("reviewed-once")?;
            row.job.kind = JobKind::Custom(kind.into());
            row.job.retry.max_attempts = 1;
            row.lease_epoch = 1;
            assert!(store.admit(&row).is_err());
            row.lease_epoch = 0;
            store.admit(&row)?;
            let path = store.record_path(&row.job.id)?;
            std::fs::write(&path, b"{")?;
            assert!(store.list(&JobListQuery::default())?.jobs.is_empty());
            assert!(!path.exists());
            let reopened = JobStore::new(temp.path());
            assert!(reopened.admit(&row).is_err());
            assert!(!path.exists());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn admit_rejects_a_symlinked_lock_sidecar_without_following_its_target() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        store.ensure_root()?;
        let work_id = WorkId::from_str("work-linked-lock");
        let lock_path = store.locks_dir().join("work-linked-lock.lock");
        let external = temp.path().join("external.lock");
        let external_bytes = b"untrusted lock target".to_vec();
        std::fs::write(&external, &external_bytes)?;
        symlink(&external, &lock_path)?;

        assert!(matches!(
            store.admit(&record(work_id.as_str())?),
            Err(SessionStoreError::Io(_))
        ));
        assert_eq!(std::fs::read(&external)?, external_bytes);
        assert!(!store.record_path(&work_id)?.exists());
        Ok(())
    }

    fn blocked_record(id: &str) -> TestResult<StoredJob> {
        let mut job = record(id)?;
        job.job.state = JobState::Blocked;
        Ok(job)
    }

    fn terminal_record(id: &str, state: JobState, attempts: u32) -> TestResult<StoredJob> {
        let mut job = record(id)?;
        job.job.state = state;
        job.job.attempts = attempts;
        Ok(job)
    }

    const DRIVER_ROUTE: &[u8] = b"fixture origin";

    fn admit_personal_driver(jobs: &JobStore, root: &Path) -> TestResult<StoredJob> {
        let mut job = record("personal-approval")?;
        job.job.kind = JobKind::Custom("work_driver".into());
        job.job.retry.max_attempts = 1;
        let mut launch = work_driver_workspace_digest(root).as_bytes().to_vec();
        launch.extend_from_slice(ContentDigest::of(DRIVER_ROUTE).as_bytes());
        job.input["admitted_launch_digest"] = serde_json::json!(ContentDigest::of(&launch));
        jobs.admit(&job)?;
        let metadata = jobs.store()?;
        for (kind, bytes) in [
            (WORK_DRIVER_LAUNCHES, launch.as_slice()),
            (WORK_DRIVER_PERSONAL_ROUTES, DRIVER_ROUTE),
        ] {
            metadata
                .write_sidecar(kind, job.job.id.as_str(), bytes)
                .map_err(ctx("fixture sidecar"))?;
        }
        Ok(job)
    }

    fn park_personal_driver(jobs: &JobStore, id: &WorkId, question: &str) -> TestResult<StoredJob> {
        let claim = claim_for(jobs, id, Timestamp::now())?;
        let checkpoint = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "work_id": id,
            "iteration": 1,
            "paused_lease_epoch": claim.token.epoch,
            "updated_at": Timestamp::now(),
            "paused_question": question,
        }))?;
        jobs.write_work_driver_state(&claim.token, &checkpoint)?;
        jobs.complete(
            id,
            &CompleteRequest {
                token: claim.token,
                completed_at: Timestamp::now(),
                outcome: JobOutcome::Blocked {
                    reason: WorkDriverPause::summary(question),
                },
            },
        )?;
        Ok(jobs.get(id)?)
    }

    #[test]
    fn personal_stop_follows_a_heartbeat_but_never_a_new_claim_or_grant() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let job = admit_personal_driver(&jobs, temp.path())?;
        let id = &job.job.id;
        let reviewed = |row: &StoredJob| -> TestResult<ContentDigest> {
            jobs.personal_driver_stop_review(row)?
                .ok_or(TestError::Missing("stop review"))
        };
        let ready = reviewed(&jobs.get(id)?)?;
        let claim = claim_for(&jobs, id, Timestamp::now())?;
        let running = reviewed(&jobs.get(id)?)?;
        assert_ne!(ready, running);
        jobs.renew(&RenewalRequest {
            token: claim.token.clone(),
            now: Timestamp::now(),
        })?;
        let current = jobs.get(id)?;
        assert_eq!(reviewed(&current)?, running);
        let cancel = |token, expires, actor| {
            jobs.stop_personal_driver(
                id,
                token,
                expires,
                &CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by: actor,
                    reason: "reviewed".into(),
                },
            )
        };
        let owner = job.scope.submitter();
        assert!(cancel(ready, Timestamp::MAX, owner.clone()).is_err());
        assert!(cancel(running, Timestamp::UNIX_EPOCH, owner.clone()).is_err());
        assert!(cancel(running, Timestamp::MAX, operator()).is_err());
        assert_eq!(jobs.get(id)?, current);
        let stopped = cancel(running, Timestamp::MAX, owner.clone())?;
        assert_eq!(stopped.previous_state, JobState::Running);
        assert!(cancel(running, Timestamp::MAX, owner.clone()).is_err());
        assert!(
            jobs.renew(&RenewalRequest {
                token: claim.token,
                now: Timestamp::now()
            })
            .is_err()
        );
        let terminal = jobs.get(id)?;
        assert_eq!(terminal.job.state, JobState::Cancelled);
        assert!(jobs.personal_driver_stop_review(&terminal)?.is_none());
        Ok(())
    }

    #[test]
    fn replacing_a_parked_question_invalidates_personal_stop_until_review() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let job = admit_personal_driver(&jobs, temp.path())?;
        let id = &job.job.id;
        let parked = park_personal_driver(&jobs, id, "Choose an input")?;
        let reviewed = jobs
            .personal_driver_stop_review(&parked)?
            .ok_or(TestError::Missing("stop review"))?;
        let pause = jobs
            .work_driver_pause(&parked)?
            .ok_or(TestError::Missing("pause"))?;
        let request = CancelRequest {
            cancelled_at: Timestamp::now(),
            cancelled_by: parked.scope.submitter().clone(),
            reason: "operator stopped this attempt".into(),
        };
        let metadata = jobs.store()?;
        let replace = |bytes: &[u8]| {
            metadata
                .write_sidecar("work_driver", id.as_str(), bytes)
                .map_err(ctx("fixture checkpoint"))
        };
        let mut changed: serde_json::Value = serde_json::from_slice(&pause.checkpoint)?;
        changed["paused_question"] = serde_json::json!("different question");
        replace(&serde_json::to_vec(&changed)?)?;
        assert!(
            jobs.stop_personal_driver(id, reviewed, Timestamp::MAX, &request)
                .is_err()
        );
        assert_eq!(jobs.get(id)?, parked);
        replace(&pause.checkpoint)?;
        let stopped = jobs.stop_personal_driver(id, reviewed, Timestamp::MAX, &request)?;
        assert_eq!(stopped.previous_state, JobState::Blocked);
        assert_eq!(jobs.get(id)?.job.state, JobState::Cancelled);
        Ok(())
    }

    #[test]
    fn personal_work_driver_approval_fences_the_question_and_repeated_pause() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let job = admit_personal_driver(&jobs, temp.path())?;
        let id = &job.job.id;
        let metadata = jobs.store()?;
        let write = |kind, bytes: &[u8]| {
            metadata
                .write_sidecar(kind, id.as_str(), bytes)
                .map_err(ctx("fixture sidecar"))
        };
        let park = |question: &str| park_personal_driver(&jobs, id, question);
        let review = |row: &StoredJob| -> TestResult<WorkDriverPause> {
            jobs.work_driver_pause(row)?
                .ok_or(TestError::Missing("parked personal step"))
        };
        let answer = |selector: Option<&str>, note: &str| {
            JobStore::new(temp.path()).unblock_reviewed(
                id,
                selector,
                Timestamp::now(),
                job.scope.submitter().clone(),
                Some(note.to_owned()),
            )
        };

        let prefix = "A".repeat(900);
        let first = park(&format!("{prefix} Choose an input"))?;
        let inspected = review(&first)?;
        assert!(inspected.in_workspace(temp.path()));
        assert!(!inspected.in_workspace(&temp.path().join("elsewhere")));
        let selected = Some(inspected.approval_id.as_str());
        assert!(answer(None, "bare").is_err());

        // Either changed text alone invalidates the displayed identifier,
        // even at the exact same lease epoch, revision and timestamp.
        let mut changed = first.clone();
        let completion = changed
            .completion
            .as_mut()
            .ok_or(TestError::Missing("pause"))?;
        completion.outcome = JobOutcome::Blocked {
            reason: "Changed input".into(),
        };
        assert!(jobs.work_driver_pause(&changed).is_err());
        let mut changed: serde_json::Value = serde_json::from_slice(&inspected.checkpoint)?;
        // This edit is beyond the summary limit. Both summaries still match.
        changed["paused_question"] = serde_json::json!(format!("{prefix} Choose an output"));
        write("work_driver", &serde_json::to_vec(&changed)?)?;
        assert_ne!(review(&first)?.approval_id, inspected.approval_id);
        assert!(answer(selected, "wrong checkpoint").is_err());
        write("work_driver", &inspected.checkpoint)?;
        assert_eq!(jobs.get(id)?, first);
        assert!(jobs.get_approval(id)?.is_none());
        answer(selected, "first")?;
        let release = jobs.get_approval(id)?;
        assert!(release.is_some());

        let second = park("Choose an output")?;
        let next = review(&second)?;
        assert_ne!(inspected.approval_id, next.approval_id);
        assert!(matches!(
            answer(selected, "late answer"),
            Err(SessionStoreError::JobApprovalMismatch { .. })
        ));
        assert_eq!(jobs.get(id)?, second);
        assert_eq!(jobs.get_approval(id)?, release);
        let current = Some(next.approval_id.as_str());
        answer(current, "second")?;
        assert!(answer(current, "duplicate").is_err());
        let latest = jobs
            .get_approval(id)?
            .ok_or(TestError::Missing("release"))?;
        assert_eq!(latest.note.as_deref(), Some("second"));
        assert_eq!(latest.unblocked_lease_epoch, Some(second.lease_epoch));
        Ok(())
    }

    #[test]
    fn interrupted_personal_release_reopens_exactly_once_and_rejects_stale_evidence() -> TestResult
    {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let reopen = || JobStore::new_with_event_sink(temp.path(), sink.clone());
        let jobs = reopen();
        let id = admit_personal_driver(&jobs, temp.path())?.job.id;
        let metadata = jobs.store()?;
        let read = || -> TestResult<Vec<u8>> {
            metadata
                .read_sidecar(APPROVALS_KIND, id.as_str())
                .map_err(ctx("read approval slot"))?
                .ok_or(TestError::Missing("approval slot"))
        };
        let write = |kind, bytes: &[u8]| {
            metadata
                .write_sidecar(kind, id.as_str(), bytes)
                .map_err(ctx("change fixture"))
        };
        let mut first_slot: Option<Vec<u8>> = None;
        for round in 1..=2 {
            let blocked = park_personal_driver(&jobs, &id, "Which version?")?;
            let selector = jobs
                .work_driver_pause(&blocked)?
                .ok_or(TestError::Missing("pause"))?;
            let prior = jobs.get_approval(&id)?;
            let before = recorded_events(&sink);
            let request = || ClaimRequest {
                worker_id: "resumed".into(),
                now: Timestamp::now(),
                lease_ttl: SignedDuration::from_secs(60),
            };
            // Refuse the record rename after the decision slot and Ready temp
            // have synced. No prospective answer may reach this blocked job.
            let interrupted = jobs.unblock_reviewed_checked(
                &id,
                Some(&selector.approval_id),
                Timestamp::now(),
                operator(),
                Some("uncommitted".into()),
                || {
                    let contender = reopen();
                    assert_eq!(contender.get_approval(&id)?, prior);
                    assert!(matches!(
                        contender.cancel_or_deny_blocked(
                            &id,
                            &CancelRequest {
                                cancelled_at: Timestamp::now(),
                                cancelled_by: operator(),
                                reason: "stop".into(),
                            },
                        ),
                        Err(SessionStoreError::JobLockContended { .. })
                    ));
                    Err(SessionStoreError::Io(std::io::Error::other("before Ready")))
                },
            );
            assert!(matches!(interrupted, Err(SessionStoreError::Io(_))));
            assert_eq!(reopen().get(&id)?, blocked);
            assert_eq!(reopen().get_approval(&id)?, prior);
            assert!(serde_json::from_slice::<JobApproval>(&read()?).is_err());
            assert!(reopen().claim(&id, &request()).is_err());
            assert_eq!(recorded_events(&sink), before);

            let note = format!("approved-{round}");
            let event = reopen().unblock_reviewed(
                &id,
                Some(&selector.approval_id),
                Timestamp::now(),
                operator(),
                Some(note.clone()),
            )?;
            let ready = reopen().get(&id)?;
            let stage = read()?;
            assert!(serde_json::from_slice::<JobApproval>(&stage).is_err());
            let approval = reopen()
                .get_approval(&id)?
                .ok_or(TestError::Missing("release"))?;
            assert_eq!(approval.note.as_ref(), Some(&note));
            assert_eq!(approval.revision, event.revision);
            assert_eq!(reopen().get_approval(&id)?.as_ref(), Some(&approval));
            assert_eq!(read()?, stage);

            let refused = || -> TestResult {
                assert!(reopen().get_approval(&id).is_err());
                assert!(reopen().claim_exact(&ready, &request()).is_err());
                assert!(reopen().claim(&id, &request()).is_err());
                assert_eq!(reopen().get(&id)?, ready);
                Ok(())
            };
            let mut unknown = serde_json::to_value(&approval)?;
            unknown["work_driver_approval_v2"] = serde_json::json!(true);
            write(APPROVALS_KIND, &serde_json::to_vec(&unknown)?)?;
            refused()?;
            let mut changed: serde_json::Value = serde_json::from_slice(&stage)?;
            changed["release"]["note"] = serde_json::json!("substituted");
            write(APPROVALS_KIND, &serde_json::to_vec(&changed)?)?;
            refused()?;
            if let Some(first) = first_slot.as_deref() {
                write(APPROVALS_KIND, first)?;
                refused()?;
            }
            write(APPROVALS_KIND, &stage)?;
            write(WORK_DRIVER_PERSONAL_ROUTES, b"revoked route")?;
            refused()?;
            write(WORK_DRIVER_PERSONAL_ROUTES, DRIVER_ROUTE)?;
            write("work_driver", b"{}")?;
            refused()?;
            write("work_driver", &selector.checkpoint)?;
            assert_eq!(recorded_events(&sink).len(), before.len() + 1);
            if round == 1 {
                // Normalization succeeded, but the live claim never committed.
                let failed = jobs.claim_select(&id, &request(), Some(&ready), || {
                    Err(SessionStoreError::Io(std::io::Error::other(
                        "before Running",
                    )))
                });
                assert!(matches!(failed, Err(SessionStoreError::Io(_))));
                assert_eq!(serde_json::from_slice::<JobApproval>(&read()?)?, approval);
                assert_eq!(reopen().get(&id)?, ready);
                assert_eq!(reopen().get_approval(&id)?.as_ref(), Some(&approval));
                assert_eq!(recorded_events(&sink).len(), before.len() + 1);
                write(WORK_DRIVER_PERSONAL_ROUTES, b"revoked route")?;
                assert!(jobs.claim_exact(&ready, &request()).is_err());
                assert_eq!(jobs.get(&id)?, ready);
                write(WORK_DRIVER_PERSONAL_ROUTES, DRIVER_ROUTE)?;
                // Keep the entire fence and timestamp, change only the
                // private question after normalization and a failed claim.
                let mut changed: serde_json::Value = serde_json::from_slice(&selector.checkpoint)?;
                changed["paused_question"] = serde_json::json!("Different question");
                write("work_driver", &serde_json::to_vec(&changed)?)?;
                refused()?;
                write("work_driver", &selector.checkpoint)?;
                first_slot = Some(stage);
                continue;
            }

            // Race the public claim paths. Only one may promote and run.
            let gate = std::sync::Barrier::new(2);
            let (left, right) = std::thread::scope(|scope| {
                let left = scope.spawn(|| {
                    gate.wait();
                    reopen().claim_exact(&ready, &request())
                });
                gate.wait();
                let right = reopen().claim(&id, &request());
                (left.join(), right)
            });
            let left = left.map_err(|_| TestError::Unexpected("claim thread".into()))?;
            assert_ne!(left.is_ok(), right.is_ok());
            let granted = left.or(right)?;
            assert_eq!(granted.token.epoch, ready.lease_epoch + 1);
            assert_eq!(serde_json::from_slice::<JobApproval>(&read()?)?, approval);
            assert_eq!(recorded_events(&sink).len(), before.len() + 2);
            assert!(jobs.claim_exact(&ready, &request()).is_err());
        }
        Ok(())
    }

    #[test]
    fn direct_goal_and_plan_claims_reject_unbound_personal_pauses() -> TestResult {
        for plan in [false, true] {
            for checkpoint in [false, true] {
                let temp = tempfile::tempdir()?;
                let jobs = JobStore::new(temp.path());
                let mut job = record(&format!("work-driver-{}", ContentDigest::of(b"direct")))?;
                job.job.kind = JobKind::Custom("work_driver".into());
                job.input = serde_json::json!({
                    "schema_version": 1,
                    "spec": {},
                    "orchestrator_role": "work-orchestrator",
                    "requested_by": "test-operator",
                });
                if plan {
                    job.input["target"] = serde_json::json!({"plan_id":"p", "plan_revision":1});
                } else {
                    job.input["goal_id"] = serde_json::json!("g");
                }
                jobs.admit(&job)?;
                let id = &job.job.id;
                let first = claim_for(&jobs, id, Timestamp::now())?;
                let state = serde_json::json!({
                    "schema_version": 1,
                    "work_id": id,
                    "iteration": 1,
                    "updated_at": Timestamp::now(),
                });
                if checkpoint {
                    jobs.write_work_driver_state(&first.token, &serde_json::to_vec(&state)?)?;
                }
                jobs.complete(
                    id,
                    &CompleteRequest {
                        token: first.token,
                        completed_at: Timestamp::now(),
                        outcome: JobOutcome::Blocked {
                            reason: "Which version?".into(),
                        },
                    },
                )?;
                jobs.unblock(id, Timestamp::now(), operator(), Some("15".into()))?;
                let reopened = JobStore::new(temp.path());
                let ready = reopened.get(id)?;
                let request = ClaimRequest {
                    worker_id: "serve".into(),
                    now: Timestamp::now(),
                    lease_ttl: SignedDuration::from_secs(60),
                };
                assert!(!reopened.is_ordinary_profile_job(&ready)?);
                assert!(reopened.work_driver_ready_for_serve(id, None)?);
                if checkpoint {
                    // Same ID, valid direct-shaped input, even a matching flat
                    // approval. A legacy personal checkpoint still rules out
                    // the profile worker if both launch sidecars were lost.
                    let metadata = jobs.store()?;
                    let write = |value: &serde_json::Value| -> TestResult {
                        metadata
                            .write_sidecar("work_driver", id.as_str(), &serde_json::to_vec(value)?)
                            .map_err(ctx("checkpoint fixture"))?;
                        Ok(())
                    };
                    for (field, value) in [
                        ("paused_lease_epoch", serde_json::json!(ready.lease_epoch)),
                        ("paused_question", serde_json::json!("Which version?")),
                        ("paused_lease_epoch", serde_json::Value::Null),
                        ("paused_question", serde_json::Value::Null),
                    ] {
                        let mut marked = state.clone();
                        marked[field] = value;
                        write(&marked)?;
                        assert!(matches!(
                            reopened.work_driver_ready_for_serve(id, None),
                            Err(SessionStoreError::JobApprovalMismatch { .. })
                        ));
                        assert!(reopened.claim_exact(&ready, &request).is_err());
                        assert!(reopened.claim(id, &request).is_err());
                        assert_eq!(reopened.get(id)?, ready);
                    }
                    write(&state)?;
                }
                assert!(reopened.work_driver_ready_for_serve(id, None)?);
                let resumed = reopened.claim_exact(&ready, &request)?;
                assert_eq!(resumed.token.epoch, ready.lease_epoch + 1);
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_ready_without_a_release_cannot_inherit_a_personal_decision() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let id = admit_personal_driver(&jobs, temp.path())?.job.id;
        let blocked = park_personal_driver(&jobs, &id, "Continue?")?;
        let pause = jobs
            .work_driver_pause(&blocked)?
            .ok_or(TestError::Missing("pause"))?;
        // Simulate the former write order and a stop before its first sidecar.
        jobs.with_locked(&id, |row| {
            row.job.state = JobState::Ready;
            row.job.updated_at = Timestamp::now();
            row.revision += 1;
            row.completion = None;
            Ok(())
        })?;
        let reopened = JobStore::new(temp.path());
        let ready = reopened.get(&id)?;
        let request = ClaimRequest {
            worker_id: "late".into(),
            now: Timestamp::now(),
            lease_ttl: SignedDuration::from_secs(60),
        };
        assert!(reopened.claim(&id, &request).is_err());
        assert!(reopened.claim_exact(&ready, &request).is_err());
        assert!(
            reopened
                .unblock_reviewed(
                    &id,
                    Some(&pause.approval_id),
                    Timestamp::now(),
                    operator(),
                    None,
                )
                .is_err()
        );
        assert_eq!(reopened.get(&id)?, ready);
        assert!(reopened.get_approval(&id)?.is_none());
        Ok(())
    }

    #[test]
    fn cancellation_fences_staged_personal_release_on_both_sides_of_ready() -> TestResult {
        for committed in [false, true] {
            let temp = tempfile::tempdir()?;
            let jobs = JobStore::new(temp.path());
            let id = admit_personal_driver(&jobs, temp.path())?.job.id;
            let blocked = park_personal_driver(&jobs, &id, "Continue?")?;
            let pause = jobs
                .work_driver_pause(&blocked)?
                .ok_or(TestError::Missing("pause"))?;
            let decision = jobs.unblock_reviewed_checked(
                &id,
                Some(&pause.approval_id),
                Timestamp::now(),
                operator(),
                Some("yes".into()),
                || {
                    if committed {
                        Ok(())
                    } else {
                        Err(SessionStoreError::Io(std::io::Error::other("interrupted")))
                    }
                },
            );
            assert_eq!(decision.is_ok(), committed);
            let prior = jobs.get(&id)?;
            let stop = CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: operator(),
                reason: "stop".into(),
            };
            jobs.cancel_or_deny_blocked(&id, &stop)?;
            let reopened = JobStore::new(temp.path());
            assert_eq!(reopened.get_approval(&id)?.is_some(), committed);
            let claim = ClaimRequest {
                worker_id: "late".into(),
                now: Timestamp::now(),
                lease_ttl: SignedDuration::from_secs(60),
            };
            assert!(reopened.claim_exact(&prior, &claim).is_err());
            assert!(reopened.claim(&id, &claim).is_err());
            reopened.retry(
                &id,
                &RetryRequest {
                    retried_at: Timestamp::now(),
                    retried_by: operator(),
                },
            )?;
            let retry = reopened.get(&id)?;
            assert!(reopened.get_approval(&id).is_err());
            assert!(reopened.claim_exact(&prior, &claim).is_err());
            assert!(reopened.claim_exact(&retry, &claim).is_err());
            assert!(reopened.claim(&id, &claim).is_err());
            assert_eq!(reopened.get(&id)?, retry);
            assert!(
                reopened
                    .unblock_reviewed(
                        &id,
                        Some(&pause.approval_id),
                        Timestamp::now(),
                        operator(),
                        None,
                    )
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn unblock_moves_a_blocked_job_to_ready_and_persists_the_approval_sidecar() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-approve");
        store.admit(&blocked_record(work_id.as_str())?)?;
        let now = Timestamp::now();

        let event = store.unblock(
            &work_id,
            now,
            ApprovalActor::Operator {
                id: "operator-a".to_owned(),
            },
            Some("looks fine".to_owned()),
        )?;

        assert_eq!(event.state, JobState::Ready);
        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Ready);
        assert!(persisted.lease.is_none());
        assert!(persisted.completion.is_none());

        let approval = store
            .get_approval(&work_id)?
            .ok_or(TestError::Missing("approval sidecar recorded"))?;
        assert_eq!(approval.work_id, work_id);
        assert_eq!(approval.note.as_deref(), Some("looks fine"));
        assert_eq!(approval.revision, event.revision);
        assert_eq!(approval.unblocked_lease_epoch, Some(persisted.lease_epoch));
        let mut legacy = serde_json::to_value(&approval)?;
        if let Some(fields) = legacy.as_object_mut() {
            fields.remove("unblocked_lease_epoch");
        }
        let prior: JobApproval = serde_json::from_value(legacy)?;
        assert_eq!(prior.unblocked_lease_epoch, None);
        assert_eq!(prior.work_id, approval.work_id);
        assert_eq!(prior.approved_by, approval.approved_by);
        assert!(matches!(
            approval.approved_by,
            ApprovalActor::Operator { ref id } if id == "operator-a"
        ));
        Ok(())
    }

    #[test]
    fn get_approval_returns_none_for_a_job_that_was_never_approved() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-never-approved");
        store.admit(&record(work_id.as_str())?)?;

        assert_eq!(store.get_approval(&work_id)?, None);
        Ok(())
    }

    #[test]
    fn unblock_fails_for_a_job_that_is_not_blocked_and_writes_no_sidecar() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-not-blocked");
        store.admit(&record(work_id.as_str())?)?;

        let result = store.unblock(
            &work_id,
            Timestamp::now(),
            ApprovalActor::Operator {
                id: "operator-a".to_owned(),
            },
            None,
        );

        assert!(matches!(
            result,
            Err(SessionStoreError::JobNotBlocked { .. })
        ));
        assert_eq!(store.get_approval(&work_id)?, None);
        Ok(())
    }

    #[test]
    fn deny_blocked_cancels_a_blocked_job_with_actor_and_reason() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-deny-blocked");
        store.admit(&blocked_record(work_id.as_str())?)?;

        let request = CancelRequest {
            cancelled_at: Timestamp::now(),
            cancelled_by: ApprovalActor::Operator {
                id: "operator-a".to_owned(),
            },
            reason: "not safe to proceed".to_owned(),
        };
        assert!(matches!(
            store.cancel(&work_id, &request),
            Err(SessionStoreError::JobNotCancellable {
                state: JobState::Blocked,
                ..
            })
        ));
        let transition = store.deny_blocked(&work_id, &request)?;

        assert_eq!(transition.previous_state, JobState::Blocked);
        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Cancelled);
        assert!(matches!(
            persisted.cancellation,
            Some(JobCancellation { ref reason, .. }) if reason == "not safe to proceed"
        ));
        Ok(())
    }

    #[test]
    fn deny_blocked_rejects_a_job_that_is_not_blocked() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-deny-not-blocked");
        store.admit(&record(work_id.as_str())?)?;

        let result = store.deny_blocked(
            &work_id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
                reason: "not safe to proceed".to_owned(),
            },
        );

        assert!(matches!(
            result,
            Err(SessionStoreError::JobNotDeniable { .. })
        ));
        Ok(())
    }

    #[test]
    fn deny_blocked_rejects_an_empty_reason_before_touching_the_store() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-deny-empty-reason");
        store.admit(&blocked_record(work_id.as_str())?)?;

        let result = store.deny_blocked(
            &work_id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
                reason: "   ".to_owned(),
            },
        );

        assert!(matches!(
            result,
            Err(SessionStoreError::InvalidJobCancellationReason)
        ));
        assert_eq!(store.get(&work_id)?.job.state, JobState::Blocked);
        Ok(())
    }

    #[test]
    fn observed_controls_cannot_follow_a_job_to_another_attempt() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let id = WorkId::from_str("observed-cancel");
        store.admit(&record(id.as_str())?)?;
        let first = store.get(&id)?;
        let cancel = CancelRequest {
            cancelled_at: Timestamp::now(),
            cancelled_by: operator(),
            reason: "stop".to_owned(),
        };
        store.cancel_observed(&first, &cancel)?;
        let terminal = store.get(&id)?;
        let retry = RetryRequest {
            retried_at: Timestamp::now(),
            retried_by: operator(),
        };
        let mut stale = terminal.clone();
        stale.lease_epoch = stale.lease_epoch.saturating_add(1);
        assert!(matches!(
            store.retry_observed(&stale, &retry),
            Err(SessionStoreError::JobClaimChanged { .. })
        ));
        assert_eq!(store.get(&id)?, terminal);
        store.retry_observed(&terminal, &retry)?;
        let repeated = store.get(&id)?;
        assert_eq!(repeated.job.state, JobState::Ready);
        assert!(repeated.job.attempts > first.job.attempts);
        assert!(matches!(
            store.cancel_observed(&first, &cancel),
            Err(SessionStoreError::JobClaimChanged { .. })
        ));
        assert!(store.retry_observed(&terminal, &retry).is_err());
        assert_eq!(store.get(&id)?, repeated);
        Ok(())
    }

    #[test]
    fn private_launch_cannot_be_cancelled_by_an_ordinary_observer() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let mut private = record("observed-private")?;
        private.job.kind = JobKind::Custom("intent_cycle".into());
        private.input["personal_execution"] = serde_json::Value::Null;
        store.admit(&private)?;
        let current = store.get(&private.job.id)?;
        assert!(matches!(
            store.cancel_observed(
                &current,
                &CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by: operator(),
                    reason: "stop".to_owned(),
                }
            ),
            Err(SessionStoreError::JobClaimChanged { .. })
        ));
        assert_eq!(store.get(&private.job.id)?, current);
        Ok(())
    }

    #[test]
    fn retry_requeues_a_failed_job_and_increments_attempts() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-retry-failed");
        store.admit(&terminal_record(work_id.as_str(), JobState::Failed, 1)?)?;

        let event = store.retry(
            &work_id,
            &RetryRequest {
                retried_at: Timestamp::now(),
                retried_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
            },
        )?;

        assert_eq!(event.state, JobState::Ready);
        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Ready);
        assert_eq!(persisted.job.attempts, 2);
        assert!(persisted.completion.is_none());
        assert!(persisted.cancellation.is_none());
        Ok(())
    }

    #[test]
    fn retry_requeues_a_cancelled_job() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-retry-cancelled");
        store.admit(&terminal_record(work_id.as_str(), JobState::Cancelled, 0)?)?;

        let event = store.retry(
            &work_id,
            &RetryRequest {
                retried_at: Timestamp::now(),
                retried_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
            },
        )?;

        assert_eq!(event.state, JobState::Ready);
        assert_eq!(store.get(&work_id)?.job.attempts, 1);
        Ok(())
    }

    #[test]
    fn retry_rejects_a_job_that_is_not_failed_or_cancelled() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-retry-ready");
        store.admit(&record(work_id.as_str())?)?;

        let result = store.retry(
            &work_id,
            &RetryRequest {
                retried_at: Timestamp::now(),
                retried_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
            },
        );

        assert!(matches!(
            result,
            Err(SessionStoreError::JobNotRetryable { .. })
        ));
        Ok(())
    }

    #[test]
    fn retry_returns_a_typed_error_and_does_not_requeue_once_the_limit_is_exhausted() -> TestResult
    {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-retry-exhausted");
        // `record()`'s fixture policy has max_attempts: 2.
        store.admit(&terminal_record(work_id.as_str(), JobState::Failed, 2)?)?;

        let result = store.retry(
            &work_id,
            &RetryRequest {
                retried_at: Timestamp::now(),
                retried_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
            },
        );

        assert!(matches!(
            result,
            Err(SessionStoreError::JobRetryLimitExhausted {
                attempts: 2,
                max_attempts: 2,
                ..
            })
        ));
        // The job must still be exactly as it was — no silent requeue.
        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Failed);
        assert_eq!(persisted.job.attempts, 2);
        Ok(())
    }

    #[test]
    fn retry_advances_the_fencing_epoch_so_a_stale_token_cannot_complete_the_new_attempt()
    -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-retry-fencing");
        let mut stale = terminal_record(work_id.as_str(), JobState::Failed, 1)?;
        // Simulate the epoch the job carried from its prior (now-stale) lease.
        stale.lease_epoch = 5;
        store.admit(&stale)?;

        store.retry(
            &work_id,
            &RetryRequest {
                retried_at: Timestamp::now(),
                retried_by: ApprovalActor::Operator {
                    id: "operator-a".to_owned(),
                },
            },
        )?;

        let after_retry = store.get(&work_id)?;
        assert!(after_retry.lease_epoch > 5);

        // A fresh claim must issue a token beyond the pre-retry epoch, so a
        // worker still holding a token minted under epoch 5 can never match.
        let claim = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now: Timestamp::now(),
            },
        )?;
        assert!(claim.token.epoch > 5);
        Ok(())
    }

    fn pending_record(id: &str) -> TestResult<StoredJob> {
        let mut job = record(id)?;
        job.job.state = JobState::Pending;
        Ok(job)
    }

    fn operator() -> ApprovalActor {
        ApprovalActor::Operator {
            id: "operator-a".to_owned(),
        }
    }

    fn claim_for(store: &JobStore, work_id: &WorkId, now: Timestamp) -> TestResult<JobClaim> {
        Ok(store.claim(
            work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now,
            },
        )?)
    }

    fn recorded_events(sink: &RecordingSink) -> Vec<JobLifecycleEvent> {
        sink.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[test]
    fn mark_ready_moves_a_pending_job_to_ready_and_is_idempotent() -> TestResult {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let store = JobStore::new_with_event_sink(temp.path(), sink.clone());
        let work_id = WorkId::from_str("work-mark-ready");
        store.admit(&pending_record(work_id.as_str())?)?;
        let now = Timestamp::now();

        let event = store.mark_ready(&work_id, now)?;
        assert_eq!(event.state, JobState::Ready);
        assert_eq!(event.revision, 1);
        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Ready);
        assert_eq!(persisted.job.updated_at, now);
        assert_eq!(persisted.revision, 1);
        assert!(persisted.lease.is_none());

        // Ein zweiter Aufruf ändert nichts und veröffentlicht nichts.
        let again = store.mark_ready(&work_id, now)?;
        assert_eq!(again, event);
        assert_eq!(store.get(&work_id)?.revision, 1);
        assert_eq!(recorded_events(&sink), vec![event]);

        // Der freigegebene Job ist beanspruchbar.
        claim_for(&store, &work_id, now)?;
        Ok(())
    }

    #[test]
    fn mark_ready_rejects_every_state_other_than_pending_or_ready() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let blocked = WorkId::from_str("work-mark-ready-blocked");
        store.admit(&blocked_record(blocked.as_str())?)?;
        let running = WorkId::from_str("work-mark-ready-running");
        store.admit(&record(running.as_str())?)?;
        claim_for(&store, &running, Timestamp::now())?;
        let failed = WorkId::from_str("work-mark-ready-failed");
        store.admit(&terminal_record(failed.as_str(), JobState::Failed, 1)?)?;

        for (work_id, state) in [
            (&blocked, JobState::Blocked),
            (&running, JobState::Running),
            (&failed, JobState::Failed),
        ] {
            let before = store.get(work_id)?;
            assert!(matches!(
                store.mark_ready(work_id, Timestamp::now()),
                Err(SessionStoreError::JobRuntime { .. })
            ));
            let after = store.get(work_id)?;
            assert_eq!(after.job.state, state);
            assert_eq!(after.revision, before.revision);
        }
        Ok(())
    }

    #[test]
    fn reclaim_returns_a_live_running_job_to_ready_and_fences_the_old_lease() -> TestResult {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let store = JobStore::new_with_event_sink(temp.path(), sink.clone());
        let work_id = WorkId::from_str("work-reclaim");
        store.admit(&record(work_id.as_str())?)?;
        let now = Timestamp::now();
        let claim = claim_for(&store, &work_id, now)?;

        // Die Lease läuft noch (60 s) — der Einzel-Reclaim verlangt keinen Ablauf.
        let reclaimed = store.reclaim(&work_id, now, operator())?;
        assert_eq!(reclaimed.work_id, work_id);
        assert_eq!(reclaimed.expired_lease, claim.lease);
        assert_eq!(reclaimed.reclaimed_at, now);
        let retry_at = now
            .checked_add(SignedDuration::from_secs(1))
            .map_err(ctx("now + 1s"))?;
        assert_eq!(reclaimed.retry_scheduled_for, Some(retry_at));

        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Ready);
        assert_eq!(persisted.job.attempts, 1);
        assert!(persisted.lease.is_none());
        assert!(persisted.completion.is_none());
        assert_eq!(persisted.not_before, retry_at);
        assert!(persisted.lease_epoch > claim.token.epoch);
        assert_eq!(
            recorded_events(&sink).last(),
            Some(&JobLifecycleEvent {
                work_id: work_id.clone(),
                state: JobState::Ready,
                revision: persisted.revision,
            })
        );

        // Der alte Halter kann weder abschließen noch verlängern.
        assert!(matches!(
            store.complete(
                &work_id,
                &CompleteRequest {
                    token: claim.token.clone(),
                    completed_at: now,
                    outcome: JobOutcome::Succeeded {
                        result: serde_json::json!({}),
                    },
                },
            ),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        assert!(matches!(
            store.renew(&RenewalRequest {
                token: claim.token,
                now,
            }),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        Ok(())
    }

    #[test]
    fn reclaim_fails_the_job_once_the_retry_budget_is_exhausted() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-reclaim-exhausted");
        let mut stored = record(work_id.as_str())?;
        stored.job.attempts = 1;
        store.admit(&stored)?;
        let now = Timestamp::now();
        claim_for(&store, &work_id, now)?;

        let reclaimed = store.reclaim(&work_id, now, operator())?;
        assert_eq!(reclaimed.retry_scheduled_for, None);
        let persisted = store.get(&work_id)?;
        assert_eq!(persisted.job.state, JobState::Failed);
        assert_eq!(persisted.job.attempts, 2);
        assert!(persisted.lease.is_none());
        assert!(matches!(
            persisted.completion.map(|done| done.outcome),
            Some(JobOutcome::Failed { .. })
        ));
        Ok(())
    }

    #[test]
    fn reclaim_rejects_a_job_that_is_not_running_and_writes_nothing() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-reclaim-ready");
        store.admit(&record(work_id.as_str())?)?;
        let before = store.get(&work_id)?;

        assert!(matches!(
            store.reclaim(&work_id, Timestamp::now(), operator()),
            Err(SessionStoreError::JobRuntime { .. })
        ));
        let after = store.get(&work_id)?;
        assert_eq!(after, before);
        Ok(())
    }

    #[test]
    fn record_usage_roundtrips_through_get() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-usage");
        store.admit(&record(work_id.as_str())?)?;
        let claim = claim_for(&store, &work_id, Timestamp::now())?;
        let usage = BudgetUsage {
            tokens: 1_200,
            wall: SignedDuration::from_secs(7),
            tool_calls: 3,
        };

        let stored = store.record_usage(&work_id, &claim.token, &usage)?;

        assert_eq!(stored, usage);
        assert_eq!(store.get(&work_id)?.job.usage, usage);
        Ok(())
    }

    #[test]
    fn record_usage_rejects_regression_with_job_runtime_error() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-usage-regress");
        store.admit(&record(work_id.as_str())?)?;
        let claim = claim_for(&store, &work_id, Timestamp::now())?;
        let usage = BudgetUsage {
            tokens: 500,
            wall: SignedDuration::from_secs(5),
            tool_calls: 2,
        };
        store.record_usage(&work_id, &claim.token, &usage)?;
        let before = store.get(&work_id)?;

        let regressed = BudgetUsage {
            tokens: 499,
            ..usage.clone()
        };
        assert!(matches!(
            store.record_usage(&work_id, &claim.token, &regressed),
            Err(SessionStoreError::JobRuntime { .. })
        ));
        let negative_wall = BudgetUsage {
            wall: SignedDuration::from_secs(-1),
            ..usage.clone()
        };
        assert!(matches!(
            store.record_usage(&work_id, &claim.token, &negative_wall),
            Err(SessionStoreError::JobRuntime { .. })
        ));
        assert_eq!(store.get(&work_id)?, before);
        Ok(())
    }

    #[test]
    fn a_stale_worker_cannot_record_usage_after_reclaim() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-usage-stale");
        store.admit(&record(work_id.as_str())?)?;
        let now = Timestamp::now();
        let first = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(1),
                now,
            },
        )?;
        let after_expiry = now
            .checked_add(SignedDuration::from_secs(2))
            .map_err(ctx("now + 2s"))?;
        assert_eq!(
            store
                .reconcile_expired(after_expiry, 100, None)?
                .expired
                .len(),
            1
        );
        let second = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-b".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now: after_expiry
                    .checked_add(SignedDuration::from_secs(2))
                    .map_err(ctx("after_expiry + 2s"))?,
            },
        )?;
        assert!(second.token.epoch > first.token.epoch);
        let before = store.get(&work_id)?;

        let usage = BudgetUsage {
            tokens: 10,
            wall: SignedDuration::from_secs(1),
            tool_calls: 1,
        };
        assert!(matches!(
            store.record_usage(&work_id, &first.token, &usage),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        assert_eq!(store.get(&work_id)?, before);
        Ok(())
    }

    fn released_driver_fixture() -> TestResult<StoredJob> {
        let mut row = record("driver-released")?;
        row.job.kind = JobKind::Custom("released_source_work".into());
        row.input = serde_json::json!({
            "schema_version": 1, "work_kind": "work_driver",
            "reader": "a".repeat(32),
            "sources": [{"project": "b".repeat(32), "part": "c".repeat(64), "epoch": 5}],
            "input": {
                "schema_version": 1, "goal_id": "original", "spec": {},
                "requested_by": "test-operator", "orchestrator_role": "reviewer",
                "tenant": "test-tenant"
            }
        });
        Ok(row)
    }

    // Intentionally permissive. A caller-supplied decoder alone must not
    // be able to relabel an unrelated job or substitute another assignment.
    fn project_fixture(row: &StoredJob) -> Option<StoredJob> {
        let mut inner = row.clone();
        inner.job.kind = JobKind::Custom("work_driver".into());
        inner.input = row.input.get("input")?.clone();
        Some(inner)
    }

    #[test]
    fn released_driver_observation_requires_exact_outer_and_inner_job() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let initial = released_driver_fixture()?;
        let id = &initial.job.id;
        jobs.admit(&initial)?;
        let token = claim_for(&jobs, id, Timestamp::now())?.token;
        assert!(jobs.append_driver_observation(&token, b"raw", |_| Ok(())).is_err());
        let mut stale = token.clone();
        stale.nonce.push('x');
        assert!(jobs.append_effective_driver_observation(&stale, b"stale",
            project_fixture, |_| Ok(())).is_err());
        let forged = |row: &StoredJob| {
            let mut projected = project_fixture(row)?;
            projected.input["goal_id"] = serde_json::json!("substituted");
            Some(projected)
        };
        assert!(jobs.append_effective_driver_observation(&token, b"forged",
            forged, |_| Ok(())).is_err());
        jobs.append_effective_driver_observation(&token, b"observed", project_fixture, |outer| {
            assert_eq!(outer.input, initial.input);
            assert_eq!(outer.job.kind, initial.job.kind);
            Ok(())
        })?;
        let current = jobs.get(id)?;
        assert!(jobs.driver_observations(&current).is_err());
        assert!(jobs.effective_driver_observations(&current, forged).is_err());
        let history = jobs.effective_driver_observations(&current, project_fixture)?;
        assert_eq!(history.len(), 1);
        assert!(history.first().is_some_and(|entry| entry.lease == token.endpoint_commitment()));
        let mut changed_source = current.input.clone();
        changed_source["sources"][0]["epoch"] = serde_json::json!(6);
        let mut changed_task = current.input.clone();
        changed_task["input"]["goal_id"] = serde_json::json!("other");
        for changed in [changed_source, changed_task] {
            jobs.with_locked(id, |stored| { stored.input = changed; Ok(()) })?;
            let actual = jobs.get(id)?;
            assert!(jobs.effective_driver_observations(&actual, project_fixture).is_err());
            assert!(jobs.append_effective_driver_observation(&token, b"other",
                project_fixture, |_| Ok(())).is_err());
        }
        let path = jobs.record_path(id)?;
        std::fs::write(&path, b"{")?;
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        assert!(!path.exists());
        assert!(JobStore::new(temp.path()).admit(&initial).is_err());
        Ok(())
    }

    #[test]
    fn released_driver_observation_rejects_spoofs_even_with_permissive_decoder() -> TestResult {
        let template = released_driver_fixture()?;
        let original = &template.input;
        let mut source = original["sources"][0].clone();
        source["project"] = original["reader"].clone();
        let mut nested = original["input"].clone();
        nested["work_kind"] = serde_json::json!("work_driver");
        let mut personal = original["input"].clone();
        personal["personal_execution"] = serde_json::Value::Null;
        let mut foreign_pin = original["input"].clone();
        foreign_pin["admitted_launch_digest"] = serde_json::json!(ContentDigest::of(b"foreign"));
        let mut wrong_owner = original["input"].clone();
        wrong_owner["requested_by"] = serde_json::json!("other");
        let mut wrong_tenant = original["input"].clone();
        wrong_tenant["tenant"] = serde_json::json!("other");
        for (field, value) in [
            ("work_kind", serde_json::json!("intent_cycle")),
            ("work_kind", serde_json::json!("released_source_work")),
            ("schema_version", serde_json::json!(2)),
            ("reader", serde_json::json!("invalid")),
            ("sources", serde_json::json!([])),
            ("sources", serde_json::json!([source])),
            ("sources", serde_json::json!([original["sources"][0], original["sources"][0]])),
            ("input", original.clone()), ("input", nested), ("input", personal),
            ("input", foreign_pin), ("input", wrong_owner), ("input", wrong_tenant),
            ("unknown", serde_json::Value::Null),
        ] {
            let temp = tempfile::tempdir()?;
            let jobs = JobStore::new(temp.path());
            let mut row = template.clone();
            row.input[field] = value;
            jobs.admit(&row)?;
            let token = claim_for(&jobs, &row.job.id, Timestamp::now())?.token;
            assert!(jobs.append_effective_driver_observation(&token, b"fake",
                project_fixture, |_| Ok(())).is_err(), "{field}");
            assert!(jobs.effective_driver_observations(&jobs.get(&row.job.id)?, project_fixture).is_err());
        }
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let mut other = template;
        other.job.kind = JobKind::Worker;
        jobs.admit(&other)?;
        let claim = claim_for(&jobs, &other.job.id, Timestamp::now())?;
        assert!(jobs.append_effective_driver_observation(&claim.token, b"wrong kind",
            project_fixture, |_| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn effective_driver_reads_the_existing_direct_chain_without_rekeying() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let mut row = record("direct-observation")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        jobs.admit(&row)?;
        let token = claim_for(&jobs, &row.job.id, Timestamp::now())?.token;
        jobs.append_driver_observation(&token, b"original", |_| Ok(()))?;
        let current = jobs.get(&row.job.id)?;
        let first = jobs.driver_observations(&current)?;
        let identity = |job: &StoredJob| Some(job.clone());
        assert!(jobs.effective_driver_observations(&current, identity)? == first);
        jobs.append_effective_driver_observation(&token, b"new", identity, |_| Ok(()))?;
        let both = jobs.driver_observations(&jobs.get(&row.job.id)?)?;
        assert_eq!(both.len(), 2);
        assert!(both.starts_with(&first));
        Ok(())
    }

    #[test]
    fn driver_continuation_rejects_nonjournal_revisions_and_reopened_publishers() -> TestResult {
        for gap in ["heartbeat", "denied", "reopened", "edited", "missing-tip"] {
            let temp = tempfile::tempdir()?;
            let store = JobStore::new(temp.path());
            let mut initial = record("driver-pin")?;
            initial.job.kind = JobKind::Custom("work_driver".into());
            store.admit(&initial)?;
            let id = &initial.job.id;
            let watch = store.watch_driver_start(&initial).ok_or(TestError::Missing("watch"))?;
            assert!(watch.get().is_none());
            assert!(store.watch_driver_start(&initial).is_none());
            let claim = claim_for(&store, id, Timestamp::now())?;
            let first = store.get(id)?;
            assert!(store.watch_driver_start(&initial).is_none());
            let (seen, active) = watch.get().ok_or(TestError::Missing("published claim"))?;
            assert_eq!(seen, &first);
            let pin = store.pin_driver_first_claim(&first).ok_or(TestError::Missing("pin"))?;
            assert!(Arc::ptr_eq(active, &pin));
            assert!(store.continued_driver_row(id, &pin, &[]).is_none());
            store.append_driver_observation(&claim.token, b"one", |_| Ok(()))?;
            let second = store.get(id)?;
            let observed = store.driver_observations(&second)?;
            assert_eq!(store.continued_driver_row(id, &pin, &observed), Some(second.clone()));
            assert!(store.pin_driver_first_claim(&first).is_none());
            assert!(store.pin_driver_first_claim(&second).is_none());
            let reopened = JobStore::new(temp.path());
            assert!(reopened.continued_driver_row(id, &pin, &observed).is_none());
            match gap {
                "heartbeat" => {
                    store.renew(&RenewalRequest { token: claim.token.clone(), now: Timestamp::now() })?;
                }
                "denied" => {
                    assert!(store.append_driver_observation(&claim.token, b"denied", |_| {
                        Err(SessionStoreError::JobClaimChanged { work_id: id.clone() })
                    }).is_err());
                }
                "edited" => {
                    store.with_locked(id, |row| {
                        row.job.usage.tool_calls = 1;
                        Ok(())
                    })?;
                }
                "missing-tip" => {
                    std::fs::remove_file(store.root().join("work-driver-observations-v1/tip-driver-pin.json"))?;
                    assert!(store.continued_driver_row(id, &pin, &observed).is_none());
                }
                _ => {}
            }
            let publisher = if gap == "reopened" { &reopened } else { &store };
            publisher.append_driver_observation(&claim.token, b"two", |_| Ok(()))?;
            let latest = store.driver_observations(&store.get(id)?)?;
            assert_eq!(latest.len(), 2);
            assert!(store.continued_driver_row(id, &pin, &latest).is_none(), "{gap}");
        }
        Ok(())
    }

    #[test]
    fn driver_observation_survives_stop_only_after_its_own_commit() -> TestResult {
        for committed in [false, true] {
            let temp = tempfile::tempdir()?;
            let store = JobStore::new(temp.path());
            let mut initial = record("observed-driver")?;
            initial.job.kind = JobKind::Custom("work_driver".into());
            store.admit(&initial)?;
            let id = &initial.job.id;
            let claim = claim_for(&store, id, Timestamp::now())?;
            let before = store.get(id)?;
            let stop = || store.cancel(id, &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: initial.scope.submitter().clone(),
                reason: "stop before summary".into(),
            });
            let written = store.append_driver_observation(&claim.token, b"negative:step-1", |row| {
                assert!(matches!(stop(), Err(SessionStoreError::JobLockContended { .. })));
                assert_eq!(row.lease_epoch, claim.token.epoch);
                if committed { Ok(()) } else {
                    Err(SessionStoreError::JobCompletionRefused { work_id: id.clone() })
                }
            });
            assert_eq!(written.is_ok(), committed);
            assert!(store.driver_observations(&before).is_err());
            stop()?;
            let reopened = JobStore::new(temp.path());
            let row = reopened.get(id)?;
            assert_eq!(row.job.state, JobState::Cancelled);
            assert!(reopened.read_work_driver_state(id)?.is_none());
            assert!(reopened.append_driver_observation(&claim.token, b"late", |_| Ok(())).is_err());
            let entries = reopened.driver_observations(&row)?;
            if committed {
                assert_eq!(entries.len(), 1);
                let entry = entries.first().ok_or(TestError::Missing("durable observation"))?;
                assert_eq!(entry.payload, b"negative:step-1");
                assert_eq!(entry.epoch, claim.token.epoch);
                assert_eq!(entry.attempt, 1);
                assert_eq!(entry.lease, claim.token.endpoint_commitment());
                assert!(before.revision < entry.revision && entry.revision < row.revision);
            } else {
                assert!(entries.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn driver_observation_chain_rejects_reuse_foreign_copy_and_truncated_tail() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let mut initial = record("driver-a")?;
        initial.job.kind = JobKind::Custom("work_driver".into());
        store.admit(&initial)?;
        let id = &initial.job.id;
        let token = claim_for(&store, id, Timestamp::now())?.token;
        let append = |bytes: &[u8]| store.append_driver_observation(&token, bytes, |_| Ok(()));
        assert!(append(&[]).is_err());
        assert!(append(&vec![0; 128 * 1024 + 1]).is_err());
        append(b"first")?;
        assert!(append(b"first").is_err());
        let root = store.root().join("work-driver-observations-v1");
        // Crash after committing the first slot and before syncing its tip.
        std::fs::remove_file(root.join("tip-driver-a.json"))?;
        assert_eq!(store.driver_observations(&store.get(id)?)?.len(), 1);
        append(b"second")?;
        let current = store.get(id)?;
        let entries = store.driver_observations(&current)?;
        assert_eq!(entries.len(), 2);
        let first = root.join("item-000-driver-a.json");
        let second = root.join("item-001-driver-a.json");
        let mut other = record("driver-b")?;
        other.job.kind = initial.job.kind.clone();
        store.admit(&other)?;
        let foreign = claim_for(&store, &other.job.id, Timestamp::now())?;
        store.hold_live_lease(&foreign.token).map(drop)?;
        std::fs::copy(&first, root.join("item-000-driver-b.json"))?;
        assert!(store.driver_observations(&store.get(&other.job.id)?).is_err());
        std::fs::remove_file(&second)?;
        assert!(store.driver_observations(&current).is_err());
        assert!(append(b"new tail").is_err());
        assert!(!second.exists());
        Ok(())
    }

    #[test]
    fn driver_observation_damaged_slot_and_quarantine_are_never_reset() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let mut initial = record("driver-corrupt")?;
        initial.job.kind = JobKind::Custom("work_driver".into());
        store.admit(&initial)?;
        let id = &initial.job.id;
        let token = claim_for(&store, id, Timestamp::now())?.token;
        store.append_driver_observation(&token, b"first", |_| Ok(()))?;
        let path = store.root().join("work-driver-observations-v1/item-000-driver-corrupt.json");
        let mut item: DriverObservation = serde_json::from_slice(&std::fs::read(&path)?)?;
        item.payload = b"changed".to_vec();
        let corrupt = serde_json::to_vec(&item)?;
        std::fs::write(&path, &corrupt)?;
        assert!(store.driver_observations(&store.get(id)?).is_err());
        assert!(store.append_driver_observation(&token, b"second", |_| Ok(())).is_err());
        assert_eq!(std::fs::read(&path)?, corrupt);
        std::fs::write(store.record_path(id)?, b"{")?;
        assert!(store.list(&JobListQuery::default())?.jobs.is_empty());
        assert!(JobStore::new(temp.path()).admit(&initial).is_err());
        Ok(())
    }

    #[test]
    fn work_driver_checkpoint_holds_job_lock_at_publication_boundary() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let id = WorkId::from_str("checkpoint-lock");
        store.admit(&record(id.as_str())?)?;
        let claim = claim_for(&store, &id, Timestamp::now())?;
        store.write_work_driver_state_checked(&claim.token, b"checkpoint", || {
            // A second thread attempts both mutations after the temp sync,
            // while the exact publication path still owns the job lock.
            let other = Arc::clone(&store);
            let other_id = id.clone();
            std::thread::spawn(move || {
                let actor = ApprovalActor::Operator {
                    id: "owner".to_owned(),
                };
                let cancelled = other.cancel(
                    &other_id,
                    &CancelRequest {
                        cancelled_at: Timestamp::now(),
                        cancelled_by: actor.clone(),
                        reason: "stop".to_owned(),
                    },
                );
                let reclaimed = other.reclaim(&other_id, Timestamp::now(), actor);
                assert!(matches!(
                    cancelled,
                    Err(SessionStoreError::JobLockContended { .. })
                ));
                assert!(matches!(
                    reclaimed,
                    Err(SessionStoreError::JobLockContended { .. })
                ));
            })
            .join()
            .map_err(|_| {
                SessionStoreError::Io(std::io::Error::other("concurrent lock test failed"))
            })?;
            Ok(())
        })?;
        assert_eq!(
            store.read_work_driver_state(&id)?,
            Some(b"checkpoint".to_vec())
        );
        // The completed publication releases the lock.
        store.cancel(
            &id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: ApprovalActor::Operator {
                    id: "owner".to_owned(),
                },
                reason: "stop".to_owned(),
            },
        )?;
        Ok(())
    }

    #[test]
    fn work_driver_checkpoint_rejects_old_claim_and_preserves_new_bytes() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let id = WorkId::from_str("checkpoint-fence");
        store.admit(&record(id.as_str())?)?;
        let now = Timestamp::now();
        let first = claim_for(&store, &id, now)?;
        store.write_work_driver_state(&first.token, b"old checkpoint")?;
        store.reclaim(
            &id,
            now,
            ApprovalActor::Operator {
                id: "owner".to_owned(),
            },
        )?;
        let second = claim_for(
            &store,
            &id,
            now.checked_add(SignedDuration::from_secs(20))
                .map_err(ctx("claim later"))?,
        )?;
        store.write_work_driver_state(&second.token, b"new checkpoint")?;
        assert!(matches!(
            store.write_work_driver_state(&first.token, b"stale overwrite"),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        assert!(store.read_claimed_work_driver_state(&first.token).is_err());
        assert_eq!(
            store.read_claimed_work_driver_state(&second.token)?,
            Some(b"new checkpoint".to_vec())
        );
        assert_eq!(
            store.read_work_driver_state(&id)?,
            Some(b"new checkpoint".to_vec())
        );
        Ok(())
    }

    #[test]
    fn live_claim_comparison_uses_the_locked_exact_row_without_renewal() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let mut row = record("compare-live")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        store.admit(&row)?;
        let claim = claim_for(&store, &row.job.id, Timestamp::now())?;
        let before = store.get(&row.job.id)?;
        let calls = std::cell::Cell::new(0);
        let records = store.store()?;
        assert!(store.check_live_claim_snapshot(&claim.token, |actual| {
            calls.set(calls.get() + 1);
            // The comparison has the existing per-ID lock, not a row read
            // followed by a later unrelated fence.
            assert!(matches!(records.lock(row.job.id.as_str()), Err(StoreError::Contended { .. })));
            actual == &before
        })?);
        assert_eq!(calls.get(), 1);
        assert_eq!(store.get(&row.job.id)?, before);
        assert!(!store.check_live_claim_snapshot(&claim.token, |_| false)?);
        assert_eq!(store.get(&row.job.id)?, before);
        let mut foreign = claim.token.clone();
        foreign.nonce.push('x');
        assert!(store.check_live_claim_snapshot(&foreign, |_| {
            panic!("foreign claim must not see the row")
        }).is_err());
        assert_eq!(store.get(&row.job.id)?, before);
        Ok(())
    }

    #[test]
    fn claimed_checkpoint_read_holds_fence_without_renewing_or_advancing_revision() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let mut row = record("read-only-checkpoint")?;
        row.job.kind = JobKind::Custom("work_driver".into());
        store.admit(&row)?;
        let claim = claim_for(&store, &row.job.id, Timestamp::now())?;
        let before = store.get(&row.job.id)?;
        assert_eq!(store.read_claimed_work_driver_state(&claim.token)?, None);
        assert_eq!(store.get(&row.job.id)?, before);
        store.write_work_driver_state(&claim.token, b"checkpoint")?;
        let after_write = store.get(&row.job.id)?;
        assert!(after_write.revision > before.revision);
        assert_eq!(store.read_claimed_work_driver_state(&claim.token)?, Some(b"checkpoint".to_vec()));
        assert_eq!(store.get(&row.job.id)?, after_write);
        let mut foreign = claim.token.clone();
        foreign.nonce.push('x');
        assert!(store.read_claimed_work_driver_state(&foreign).is_err());
        assert_eq!(store.get(&row.job.id)?, after_write);
        Ok(())
    }

    #[test]
    fn work_driver_checkpoint_rejects_expired_lease_without_reclaim() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let id = WorkId::from_str("checkpoint-expired");
        let past = Timestamp::now()
            .checked_sub(SignedDuration::from_secs(120))
            .map_err(ctx("past"))?;
        store.admit(&StoredJob {
            not_before: past,
            ..record(id.as_str())?
        })?;
        let claim = store.claim(
            &id,
            &ClaimRequest {
                worker_id: "worker".to_owned(),
                lease_ttl: SignedDuration::from_secs(1),
                now: past,
            },
        )?;
        assert!(matches!(
            store.write_work_driver_state(&claim.token, b"expired"),
            Err(SessionStoreError::JobLeaseExpired { .. })
        ));
        assert!(store.read_claimed_work_driver_state(&claim.token).is_err());
        assert_eq!(store.read_work_driver_state(&id)?, None);
        Ok(())
    }

    #[test]
    fn hold_live_lease_renews_the_lease_for_a_commit_window() -> TestResult {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let store = JobStore::new_with_event_sink(temp.path(), sink.clone());
        let work_id = WorkId::from_str("work-verify-live");
        store.admit(&StoredJob {
            not_before: Timestamp::now()
                .checked_sub(SignedDuration::from_secs(60))
                .map_err(ctx("now - 60s"))?,
            ..record(work_id.as_str())?
        })?;
        // Vor 30 s für 60 s beansprucht: noch 30 s übrig.
        let claimed_at = Timestamp::now()
            .checked_sub(SignedDuration::from_secs(30))
            .map_err(ctx("now - 30s"))?;
        let claim = claim_for(&store, &work_id, claimed_at)?;
        let before = store.get(&work_id)?;
        let before_expiry = before
            .lease
            .as_ref()
            .map(|lease| lease.expires_at)
            .ok_or(TestError::Missing("claimed lease"))?;
        let events_after_claim = recorded_events(&sink).len();

        let held = store.hold_live_lease(&claim.token)?;
        let after = store.get(&work_id)?;
        let renewed = after
            .lease
            .as_ref()
            .ok_or(TestError::Missing("held lease"))?;
        assert!(
            renewed.expires_at > before_expiry,
            "the hold starts a fresh window"
        );
        assert_eq!(held.deadline(), renewed.expires_at);
        assert_eq!(renewed.token(), claim.token, "same epoch and nonce");
        assert_eq!(after.revision, before.revision.saturating_add(1));
        assert_eq!(after.job.state, JobState::Running);
        held.still_live()?;
        drop(held);
        // Beim Drop freigegeben: der nächste Halter bekommt die Sperre sofort.
        let second = store.hold_live_lease(&claim.token)?;
        drop(second);
        assert_eq!(
            recorded_events(&sink).len(),
            events_after_claim,
            "a hold publishes no lifecycle event"
        );
        Ok(())
    }

    #[test]
    fn near_expiry_hold_lets_a_delayed_commit_pass_and_refuses_after_the_deadline() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-hold-near-expiry");
        store.admit(&StoredJob {
            not_before: Timestamp::now()
                .checked_sub(SignedDuration::from_secs(60))
                .map_err(ctx("now - 60s"))?,
            ..record(work_id.as_str())?
        })?;
        // 2 s TTL, vor 1,7 s beansprucht (erst unmittelbar vor dem Claim
        // berechnet): ohne Erneuerung blieben ~300 ms.
        let claimed_at = Timestamp::now()
            .checked_sub(SignedDuration::from_millis(1_700))
            .map_err(ctx("now - 1.7s"))?;
        let claim = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(2),
                now: claimed_at,
            },
        )?;
        let original_expiry = claim.lease.expires_at;

        let held = store.hold_live_lease(&claim.token)?;
        assert!(held.deadline() > original_expiry, "renewed under the hold");
        // Ein Commit 400 ms später — nach dem ursprünglichen Ablauf — ist
        // noch durch das erneuerte Fenster gedeckt.
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(Timestamp::now() > original_expiry);
        held.still_live()?;

        // Ist die Frist verstrichen, darf nichts mehr veröffentlicht werden.
        let past = Timestamp::now()
            .checked_sub(SignedDuration::from_millis(1))
            .map_err(ctx("now - 1ms"))?;
        let overdue = held.with_deadline(past);
        assert!(matches!(
            overdue.still_live(),
            Err(SessionStoreError::JobLeaseExpired { .. })
        ));
        Ok(())
    }

    #[test]
    fn held_lease_keeps_every_lease_mutation_out_until_dropped() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-hold-fence");
        store.admit(&record(work_id.as_str())?)?;
        let now = Timestamp::now();
        let claim = claim_for(&store, &work_id, now)?;
        let after_expiry = now
            .checked_add(SignedDuration::from_secs(120))
            .map_err(ctx("now + 120s"))?;

        fn contended<T>(result: &SessionStoreResult<T>) -> bool {
            matches!(result, Err(SessionStoreError::JobLockContended { .. }))
        }
        let held = store.hold_live_lease(&claim.token)?;
        // Stand nach der Erneuerung durch den Halter.
        let before = store.get(&work_id)?;
        let renewed = store.renew(&RenewalRequest {
            token: claim.token.clone(),
            now,
        });
        assert!(contended(&renewed), "{renewed:?}");
        let reclaimed = store.reclaim(&work_id, now, operator());
        assert!(contended(&reclaimed), "{reclaimed:?}");
        let cancelled = store.cancel(
            &work_id,
            &CancelRequest {
                cancelled_at: now,
                cancelled_by: operator(),
                reason: "stop".to_owned(),
            },
        );
        assert!(contended(&cancelled), "{cancelled:?}");
        let completed = store.complete(
            &work_id,
            &CompleteRequest {
                token: claim.token.clone(),
                completed_at: now,
                outcome: JobOutcome::Succeeded {
                    result: serde_json::json!({}),
                },
            },
        );
        assert!(contended(&completed), "{completed:?}");
        assert!(
            store
                .reconcile_expired(after_expiry, 100, None)?
                .expired
                .is_empty(),
            "the expiry scan skips a held job"
        );
        // Ein zweiter Halter wartet seine Wiederholungen ab und meldet dann
        // Konkurrenz — nie eine verlorene Lease.
        let second = store.hold_live_lease(&claim.token);
        assert!(
            matches!(second, Err(SessionStoreError::JobLockContended { .. })),
            "{second:?}"
        );
        assert_eq!(store.get(&work_id)?, before, "nothing slipped in");

        drop(held);
        store.renew(&RenewalRequest {
            token: claim.token.clone(),
            now,
        })?;
        assert_eq!(
            store
                .reconcile_expired(after_expiry, 100, None)?
                .expired
                .len(),
            1,
            "after the drop the expiry scan reclaims the job"
        );
        Ok(())
    }

    #[test]
    fn hold_live_lease_waits_out_a_brief_contention() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = Arc::new(JobStore::new(temp.path()));
        let work_id = WorkId::from_str("work-hold-brief");
        store.admit(&record(work_id.as_str())?)?;
        let claim = claim_for(&store, &work_id, Timestamp::now())?;

        // Steht für einen Heartbeat, der die Job-Sperre kurz hält.
        let first = store.hold_live_lease(&claim.token)?;
        let (started, started_seen) = std::sync::mpsc::channel();
        let second = {
            let store = Arc::clone(&store);
            let token = claim.token.clone();
            std::thread::spawn(move || {
                let _signalled = started.send(());
                store.hold_live_lease(&token).map(|_held| ())
            })
        };
        started_seen.recv().map_err(ctx("second holder started"))?;
        std::thread::sleep(std::time::Duration::from_millis(30));
        drop(first);

        second
            .join()
            .map_err(|_| TestError::Missing("second holder thread"))??;
        Ok(())
    }

    #[test]
    fn hold_live_lease_refuses_an_expired_claim_before_any_reclaim() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-verify-expired");
        let past = Timestamp::now()
            .checked_sub(SignedDuration::from_secs(120))
            .map_err(ctx("now - 120s"))?;
        store.admit(&StoredJob {
            not_before: past,
            ..record(work_id.as_str())?
        })?;
        // Zwei Minuten alter Claim mit 1 s TTL: jetzt abgelaufen, aber nie
        // reclaimed — Epoche und Nonce sind weiterhin die des Datensatzes.
        let claim = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(1),
                now: past,
            },
        )?;
        let before = store.get(&work_id)?;
        assert_eq!(before.job.state, JobState::Running);
        assert_eq!(before.lease_epoch, claim.token.epoch);
        assert_eq!(
            before.lease.as_ref().map(Lease::token),
            Some(claim.token.clone()),
            "the expired lease is still the recorded one"
        );

        assert!(matches!(
            store.hold_live_lease(&claim.token),
            Err(SessionStoreError::JobLeaseExpired { .. })
        ));
        assert_eq!(store.get(&work_id)?, before, "a refusal writes nothing");
        // Eine Ablehnung gibt die Sperre sofort frei: eine Lease-Mutation bekommt sie.
        let after_expiry = Timestamp::now();
        assert_eq!(
            store
                .reconcile_expired(after_expiry, 100, None)?
                .expired
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn hold_live_lease_refuses_foreign_tokens_and_finished_jobs() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-verify-foreign");
        store.admit(&record(work_id.as_str())?)?;
        let claim = claim_for(&store, &work_id, Timestamp::now())?;
        let before = store.get(&work_id)?;

        let wrong_nonce = LeaseToken {
            nonce: "forged-nonce".to_owned(),
            ..claim.token.clone()
        };
        assert!(matches!(
            store.hold_live_lease(&wrong_nonce),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        let older_epoch = LeaseToken {
            epoch: claim.token.epoch.saturating_sub(1),
            ..claim.token.clone()
        };
        assert!(matches!(
            store.hold_live_lease(&older_epoch),
            Err(SessionStoreError::LeaseTokenMismatch { .. })
        ));
        let unknown_job = LeaseToken {
            work_id: WorkId::from_str("work-verify-missing"),
            ..claim.token.clone()
        };
        assert!(matches!(
            store.hold_live_lease(&unknown_job),
            Err(SessionStoreError::JobNotFound { .. })
        ));
        assert_eq!(store.get(&work_id)?, before, "refusals write nothing");

        store.complete(
            &work_id,
            &CompleteRequest {
                token: claim.token.clone(),
                completed_at: Timestamp::now(),
                outcome: JobOutcome::Succeeded {
                    result: serde_json::json!({}),
                },
            },
        )?;
        assert!(matches!(
            store.hold_live_lease(&claim.token),
            Err(SessionStoreError::JobAlreadyTerminal { .. })
        ));
        Ok(())
    }

    #[test]
    fn record_usage_publishes_no_lifecycle_event() -> TestResult {
        let temp = tempfile::tempdir()?;
        let sink = Arc::new(RecordingSink::default());
        let store = JobStore::new_with_event_sink(temp.path(), sink.clone());
        let work_id = WorkId::from_str("work-usage-quiet");
        store.admit(&record(work_id.as_str())?)?;
        let claim = claim_for(&store, &work_id, Timestamp::now())?;
        let events_after_claim = recorded_events(&sink).len();

        store.record_usage(
            &work_id,
            &claim.token,
            &BudgetUsage {
                tokens: 42,
                wall: SignedDuration::from_secs(2),
                tool_calls: 1,
            },
        )?;

        assert_eq!(recorded_events(&sink).len(), events_after_claim);
        Ok(())
    }

    #[test]
    fn claim_after_reclaim_sees_the_recorded_usage() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = JobStore::new(temp.path());
        let work_id = WorkId::from_str("work-usage-carry");
        store.admit(&record(work_id.as_str())?)?;
        let now = Timestamp::now();
        let first = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-a".to_owned(),
                lease_ttl: SignedDuration::from_secs(1),
                now,
            },
        )?;
        let usage = BudgetUsage {
            tokens: 900,
            wall: SignedDuration::from_secs(4),
            tool_calls: 5,
        };
        store.record_usage(&work_id, &first.token, &usage)?;
        let after_expiry = now
            .checked_add(SignedDuration::from_secs(2))
            .map_err(ctx("now + 2s"))?;
        assert_eq!(
            store
                .reconcile_expired(after_expiry, 100, None)?
                .expired
                .len(),
            1
        );

        let second = store.claim(
            &work_id,
            &ClaimRequest {
                worker_id: "worker-b".to_owned(),
                lease_ttl: SignedDuration::from_secs(60),
                now: after_expiry
                    .checked_add(SignedDuration::from_secs(2))
                    .map_err(ctx("after_expiry + 2s"))?,
            },
        )?;

        assert_eq!(second.job.usage, usage);
        Ok(())
    }
}
