//! Job-owner half of a single-use native worker. The ordinary prompt path
//! never executes this input. A durable usage reservation precedes the
//! externally observable start slot and survives an uncertain handoff.
use std::{
    fs::File,
    io::Read as _,
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harw_job_runtime::{JobClaim, JobOutcome, StoredJob};
use harw_job_store::{RecordStore, StoreError};
use harw_protocol::internal_probe::runtime::{Permit, WorkerOperation};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, NodeId, SessionId, TokenUsage, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::{
    PromptTokenLedger, effective_prompt_budget, prompt_wall_allowance, settle_claim_usage,
};

#[path = "native_worker/exchange.rs"]
mod exchange;
#[cfg(feature = "eop-dual-plane")]
pub(crate) use exchange::body;
pub(crate) use exchange::{ChildMailbox, message, open_inbox};

const REFUSED: &str = "native worker owner policy, budget or handoff unavailable";
const OPEN: &str = "worker_reserved";
const CLOSED: &str = "worker_result";
const MAX_POLICY: u64 = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    version: u8,
    tenant: String,
    workspace: String,
    submitter: String,
    work_id: WorkId,
    attempt: NonZeroU32,
    valid_until_ms: NonZeroU64,
    permit: Permit,
    lineage: Option<WorkerLineage>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerLineage {
    pub root: SessionId,
    pub parent: SessionId,
    pub child: SessionId,
    pub runtime: NodeId,
    pub transport: ContentDigest,
}

type Revision = (u64, u64, u64, i64, i64);

struct Approval {
    selection: Selection,
    path: PathBuf,
    revision: Revision,
}

fn private(path: &Path) -> Option<(File, Revision)> {
    let parent = File::from(harw_fsutil::open_dir_nofollow(path.parent()?).ok()?);
    harw_fsutil::ensure_owned_directory(&parent).ok()?;
    if !path.is_absolute() || parent.metadata().ok()?.mode() & 0o077 != 0 {
        return None;
    }
    let file = harw_fsutil::open_beneath(
        parent.as_fd(),
        Path::new(path.file_name()?),
        harw_fsutil::OpenMode::read_only(),
    )
    .ok()?;
    harw_fsutil::ensure_private_regular(&file).ok()?;
    let metadata = file.metadata().ok()?;
    if metadata.nlink() != 1 || metadata.len() > MAX_POLICY {
        return None;
    }
    Some((
        file,
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    ))
}

impl Approval {
    fn open(claim: &JobClaim, input: &serde_json::Value, submitter: &str) -> Option<Self> {
        let root = PathBuf::from(std::env::var_os("HARW_EMBEDDED_OWNER_ATTEMPTS")?);
        let path = root.join(format!(
            "{}.json",
            ContentDigest::of(claim.job.id.as_str().as_bytes())
        ));
        let (file, revision) = private(&path)?;
        let mut bytes = Vec::new();
        file.take(MAX_POLICY + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 != revision.2 {
            return None;
        }
        let selection = serde_json::from_slice(&bytes).ok()?;
        let this = Self {
            selection,
            path,
            revision,
        };
        (this.current() && this.selection.matches(claim, input, submitter)).then_some(this)
    }

    fn current(&self) -> bool {
        private(&self.path).is_some_and(|(_, revision)| revision == self.revision)
            && now_ms().is_some_and(|now| now < self.selection.valid_until_ms.get())
    }
}

impl Selection {
    fn matches(&self, claim: &JobClaim, input: &serde_json::Value, submitter: &str) -> bool {
        self.version == 1
            && self.submitter == submitter
            && self.work_id == claim.job.id
            && self.tenant == claim.scope.tenant().as_str()
            && self.workspace == claim.scope.workspace().as_str()
            && claim.job.attempts.checked_add(1) == Some(self.attempt.get())
            && self.lineage.as_ref().is_some_and(|lineage| {
                lineage.child != lineage.root
                    && lineage.child != lineage.parent
                    && lineage.transport.as_bytes() != &[0; 32]
            })
            && matches!(&self.permit, Permit::StartWorker { agent, artifact, task, max_seconds, .. }
                if !agent.is_empty() && agent.len() <= 256 && agent.trim() == agent
                    && !agent.contains('\0') && max_seconds.get() <= 1800
                    && artifact.as_bytes() != &[0; 32] && task.as_bytes() != &[0; 32])
            && input.as_object().is_some_and(|map| map.len() == 1)
            && serde_json::to_value(&self.permit)
                .is_ok_and(|permit| input.get("embedded_worker") == Some(&permit))
    }
}

fn now_ms() -> Option<u64> {
    u64::try_from(Timestamp::now().as_millisecond()).ok()
}

pub(crate) fn slot(work: &WorkId, attempt: NonZeroU32) -> Option<String> {
    Some(
        ContentDigest::of(&serde_json::to_vec(&("harw.worker.boot.slot/v1", work, attempt)).ok()?)
            .to_string(),
    )
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    work_id: WorkId,
    attempt: NonZeroU32,
    epoch: u64,
    lineage: Option<WorkerLineage>,
    approval: PathBuf,
    revision: Revision,
    lease: ContentDigest,
    permit: ContentDigest,
    deadline: Timestamp,
}

impl Reservation {
    fn current(&self, lease: ContentDigest, permit: &Permit, now: Timestamp) -> bool {
        now < self.deadline
            && self.lease == lease
            && private(&self.approval).is_some_and(|(_, revision)| revision == self.revision)
            && serde_json::to_vec(permit)
                .is_ok_and(|grant| self.permit == ContentDigest::of(&grant))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    lease: ContentDigest,
    handoff: WorkerOperation,
    evidence: ContentDigest,
}

fn read<T: serde::de::DeserializeOwned>(
    store: &RecordStore<()>,
    kind: &str,
    key: &str,
) -> Option<Option<T>> {
    let Some(bytes) = store.read_sidecar(kind, key).ok()? else {
        return Some(None);
    };
    if bytes.len() > 4096 {
        return None;
    }
    Some(Some(serde_json::from_slice(&bytes).ok()?))
}

fn write(
    store: &RecordStore<()>,
    kind: &str,
    key: &str,
    value: &impl Serialize,
    current: &dyn Fn() -> bool,
) -> Option<()> {
    let bytes = serde_json::to_vec(value).ok()?;
    store
        .write_sidecar_checked(kind, key, &bytes, || {
            if current() {
                Ok(())
            } else {
                Err(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
            }
        })
        .ok()
}

/// Under the parent job lock. A stale reservation cannot outlive its
/// waiting owner, move to a new lease, or fund a second boot attempt.
pub(crate) fn held(
    store: &RecordStore<()>,
    key: &str,
    parent: &StoredJob,
    permit: &Permit,
    lineage: Option<&WorkerLineage>,
) -> Option<Timestamp> {
    let reservation: Reservation = read(store, OPEN, key)??;
    let lease = parent.lease.as_ref()?.token().endpoint_commitment();
    (reservation.work_id == parent.job.id
        && reservation.epoch == parent.lease_epoch
        && Some(reservation.attempt.get()) == parent.job.attempts.checked_add(1)
        && reservation
            .lineage
            .as_ref()
            .is_some_and(|expected| Some(expected) == lineage)
        && reservation.current(lease, permit, Timestamp::now())
        && matches!(store.lock(key), Err(StoreError::Contended { .. })))
    .then_some(reservation.deadline)
}

/// Called only after the owner's signed reply exists for a committed
/// worker handoff. The local waiter receives the same immutable evidence.
pub(crate) fn received(
    store: &RecordStore<()>,
    key: &str,
    lease: ContentDigest,
    handoff: WorkerOperation,
    current: &dyn Fn() -> bool,
) -> Option<()> {
    let evidence = handoff.commitment()?;
    if let Some(prior) = read::<Receipt>(store, CLOSED, key)? {
        return (prior.lease == lease && prior.handoff == handoff && prior.evidence == evidence)
            .then_some(());
    }
    write(
        store,
        CLOSED,
        key,
        &Receipt {
            lease,
            handoff,
            evidence,
        },
        current,
    )
}

pub(super) async fn execute(
    claim: JobClaim,
    input: &serde_json::Value,
    store: Arc<JobStore>,
    submitter: &str,
    cancellation: watch::Receiver<bool>,
) -> JobOutcome {
    let Some(approval) = Approval::open(&claim, input, submitter) else {
        return JobOutcome::Failed {
            reason: REFUSED.into(),
        };
    };
    execute_approved(claim, store, approval, cancellation, None).await
}

/// A gateway-created child uses the private, deployment-pinned selection.
/// The requester's task cannot supply a worker grant, path or identity.
#[cfg(feature = "eop-dual-plane")]
pub(crate) struct ChildApproval {
    pub path: PathBuf,
    pub digest: ContentDigest,
    pub valid_until_ms: NonZeroU64,
    pub permit: Permit,
    pub lineage: WorkerLineage,
}

#[cfg(feature = "eop-dual-plane")]
pub(crate) async fn execute_child(
    claim: JobClaim,
    input: &serde_json::Value,
    store: Arc<JobStore>,
    grant: ChildApproval,
    cancellation: watch::Receiver<bool>,
    mailbox: ChildMailbox<'_>,
) -> Option<JobOutcome> {
    let harw_types::ApprovalActor::Operator { id } = claim.scope.submitter() else {
        return None;
    };
    let (file, revision) = private(&grant.path)?;
    let mut bytes = Vec::new();
    file.take(MAX_POLICY + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != revision.2 || ContentDigest::of(&bytes) != grant.digest {
        return None;
    }
    let approval = Approval {
        selection: Selection {
            version: 1,
            tenant: claim.scope.tenant().as_str().to_owned(),
            workspace: claim.scope.workspace().as_str().to_owned(),
            submitter: id.clone(),
            work_id: claim.job.id.clone(),
            attempt: NonZeroU32::MIN,
            valid_until_ms: grant.valid_until_ms,
            permit: grant.permit,
            lineage: Some(grant.lineage),
        },
        path: grant.path,
        revision,
    };
    if !approval.current() || !approval.selection.matches(&claim, input, id) {
        return None;
    }
    Some(execute_approved(claim, store, approval, cancellation, Some(mailbox)).await)
}

async fn execute_approved(
    mut claim: JobClaim,
    store: Arc<JobStore>,
    approval: Approval,
    cancellation: watch::Receiver<bool>,
    mailbox: Option<ChildMailbox<'_>>,
) -> JobOutcome {
    let refused = || JobOutcome::Failed {
        reason: REFUSED.into(),
    };
    if settle_claim_usage(&store, &mut claim).await.is_err() {
        return refused();
    }
    let budget = effective_prompt_budget(&claim.job.budget);
    let Ok(wall) = prompt_wall_allowance(&budget, &claim.job.usage, &claim.lease, Timestamp::now())
    else {
        return refused();
    };
    let Permit::StartWorker {
        max_tokens,
        max_seconds,
        ..
    } = &approval.selection.permit
    else {
        return refused();
    };
    let remaining = budget
        .max_tokens
        .and_then(|limit| limit.checked_sub(claim.job.usage.tokens));
    if remaining.is_none_or(|left| left < max_tokens.get())
        || u64::from(max_seconds.get()) > wall.duration.as_secs()
        || claim.job.budget.max_tokens.is_none()
        || claim.job.budget.max_wall.is_none()
    {
        return refused();
    }
    let ledger = PromptTokenLedger::persisted(
        budget,
        claim.job.usage.clone(),
        store.clone(),
        claim.token.clone(),
    );
    let outcome = tokio::time::timeout(
        wall.duration,
        wait(
            &claim,
            &approval,
            &ledger,
            &store,
            wall.duration,
            cancellation,
            mailbox,
        ),
    )
    .await
    .ok()
    .flatten()
    .unwrap_or_else(refused);
    ledger.finish(outcome).await
}

async fn wait(
    claim: &JobClaim,
    approval: &Approval,
    ledger: &PromptTokenLedger,
    jobs: &JobStore,
    wall: Duration,
    mut cancellation: watch::Receiver<bool>,
    mailbox: Option<ChildMailbox<'_>>,
) -> Option<JobOutcome> {
    let policy = &approval.selection;
    let permit = &policy.permit;
    let Permit::StartWorker { max_tokens, .. } = permit else {
        return None;
    };
    let key = slot(&claim.job.id, policy.attempt)?;
    let store = RecordStore::<()>::create_ambient(jobs.root()).ok()?;
    let _owner = store.lock(&key).ok()?;
    if store.read_sidecar(OPEN, &key).ok()?.is_some()
        || store.read_sidecar(CLOSED, &key).ok()?.is_some()
        || store.read_sidecar("worker_boot", &key).ok()?.is_some()
    {
        return None;
    }
    let lease = claim.token.endpoint_commitment();
    let deadline = Timestamp::now()
        .checked_add(SignedDuration::try_from(wall).ok()?)
        .ok()?
        .min(Timestamp::from_millisecond(i64::try_from(policy.valid_until_ms.get()).ok()?).ok()?);
    let reservation = Reservation {
        work_id: claim.job.id.clone(),
        attempt: policy.attempt,
        epoch: claim.token.epoch,
        lineage: policy.lineage.clone(),
        approval: approval.path.clone(),
        revision: approval.revision,
        lease,
        permit: ContentDigest::of(&serde_json::to_vec(permit).ok()?),
        deadline,
    };
    let current = || {
        approval.current()
            && reservation.current(lease, permit, Timestamp::now())
            && jobs.get(&claim.job.id).is_ok_and(|job| {
                job.admits_endpoint_attempt(
                    policy.attempt.get(),
                    claim.token.epoch,
                    lease,
                    Timestamp::now(),
                )
            })
    };
    ledger.admit_round().ok()?;
    let mut budget = ledger.reserve_round().await.ok()?;
    if !current() || *cancellation.borrow() {
        return None;
    }
    budget.dispatched();
    write(&store, OPEN, &key, &reservation, &current)?;
    let mut relay = exchange::Relay::new(mailbox);
    loop {
        tokio::select! {
            biased;
            _ = cancellation.wait_for(|cancel| *cancel) => return Some(JobOutcome::Cancelled {
                reason: "native worker cancelled by supervisor".into(),
            }),
            () = relay.answered() => {}
            () = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        if !current() {
            return None;
        }
        relay.pump(&store, &key, lease, &current);
        let Some(receipt) = read::<Receipt>(&store, CLOSED, &key)? else {
            continue;
        };
        let WorkerOperation::Finish {
            tokens,
            completed,
            outcome,
            ..
        } = receipt.handoff
        else {
            return None;
        };
        if receipt.lease != lease
            || receipt.evidence != receipt.handoff.commitment()?
            || tokens == 0
            || tokens > max_tokens.get()
        {
            return None;
        }
        ledger
            .charge_round(&TokenUsage {
                input_tokens: tokens,
                ..TokenUsage::default()
            })
            .ok()?;
        budget.settle();
        return Some(if completed {
            JobOutcome::Succeeded {
                result: serde_json::json!({
                    "result_digest": outcome, "tokens": tokens, "receipt": receipt.evidence,
                }),
            }
        } else {
            JobOutcome::Failed {
                reason: "native worker did not complete".into(),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job_worker::prompt_claim_guard_tests::{
            admit, claim_as_worker, operator_scope, record, temp_dir,
        },
        test_support::{TestError, TestResult, ctx, some_or},
    };
    use harw_job_runtime::Budget;
    use harw_protocol::internal_probe::runtime::WorkerProfile;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    fn grant(permit: Permit) -> Selection {
        Selection {
            version: 1,
            tenant: "tenant".into(),
            workspace: "workspace".into(),
            submitter: "operator".into(),
            work_id: WorkId::from_str("native"),
            attempt: NonZeroU32::MIN,
            valid_until_ms: NonZeroU64::MAX,
            permit,
            lineage: Some(WorkerLineage {
                root: SessionId::new(),
                parent: SessionId::new(),
                child: SessionId::new(),
                runtime: NodeId::from_str("worker-node"),
                transport: ContentDigest::of(b"worker key"),
            }),
        }
    }

    fn permit() -> TestResult<Permit> {
        Ok(Permit::StartWorker {
            profile: WorkerProfile::AgentPeer,
            agent: "worker@1".into(),
            artifact: ContentDigest::of(b"worker"),
            task: ContentDigest::of(b"one prompt"),
            max_tokens: some_or(NonZeroU64::new(8), "tokens")?,
            max_seconds: some_or(NonZeroU32::new(3), "seconds")?,
        })
    }

    #[test]
    fn exact_owner_scope_and_live_process_are_both_required_after_restart() -> TestResult {
        let temp = temp_dir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))
            .map_err(ctx("private owner"))?;
        let approval = temp.path().join("approval");
        fs::write(&approval, b"private").map_err(ctx("owner approval"))?;
        fs::set_permissions(&approval, fs::Permissions::from_mode(0o600))
            .map_err(ctx("private approval"))?;
        let (_, revision) = some_or(private(&approval), "operator grant")?;
        let jobs = JobStore::new(temp.path());
        let approved = permit()?;
        let input = serde_json::json!({"embedded_worker": approved});
        let record = record(
            "native",
            input.clone(),
            Budget::unbounded(),
            operator_scope(),
        )?;
        admit(&jobs, &record)?;
        let claim = claim_as_worker(&jobs, "native")?;
        let mut policy = grant(approved);
        assert!(policy.matches(&claim, &input, "operator"));
        let lineage = some_or(policy.lineage.take(), "selected worker")?;
        assert!(!policy.matches(&claim, &input, "operator"));
        policy.lineage = Some(lineage.clone());
        assert!(!policy.matches(&claim, &input, "other"));
        let mut extra = input.clone();
        extra["prompt"] = serde_json::json!("ambiguous");
        assert!(!policy.matches(&claim, &extra, "operator"));
        policy.attempt = some_or(NonZeroU32::new(2), "attempt")?;
        assert!(!policy.matches(&claim, &input, "operator"));
        let record = jobs.get(&claim.job.id).map_err(ctx("job"))?;
        let key = some_or(slot(&claim.job.id, NonZeroU32::MIN), "slot")?;
        assert_ne!(Some(key.clone()), slot(&claim.job.id, policy.attempt));
        let store = RecordStore::create_ambient(jobs.root()).map_err(ctx("owner store"))?;
        let lock = store.lock(&key).map_err(ctx("owner lock"))?;
        let reservation = Reservation {
            work_id: claim.job.id.clone(),
            attempt: NonZeroU32::MIN,
            epoch: claim.token.epoch,
            lineage: None,
            approval: approval.clone(),
            revision,
            lease: claim.token.endpoint_commitment(),
            permit: ContentDigest::of(&serde_json::to_vec(&policy.permit).map_err(ctx("encode"))?),
            deadline: Timestamp::now()
                .checked_add(SignedDuration::from_secs(30))
                .map_err(ctx("deadline"))?,
        };
        some_or(write(&store, OPEN, &key, &reservation, &|| true), "reserve")?;
        let second = RecordStore::create_ambient(jobs.root()).map_err(ctx("second owner"))?;
        assert!(held(&second, &key, &record, &policy.permit, None).is_none());
        assert!(held(&second, &key, &record, &policy.permit, Some(&lineage)).is_none());
        assert!(held(&second, &key, &record, &Permit::InspectPeer, None).is_none());
        let bound = Reservation {
            lineage: Some(lineage.clone()),
            ..reservation
        };
        some_or(write(&store, OPEN, &key, &bound, &|| true), "bind lineage")?;
        assert!(held(&second, &key, &record, &policy.permit, None).is_none());
        assert!(held(&second, &key, &record, &policy.permit, Some(&lineage)).is_some());
        let other = WorkerLineage {
            child: SessionId::new(),
            ..lineage.clone()
        };
        assert!(held(&second, &key, &record, &policy.permit, Some(&other)).is_none());
        let moved = WorkerLineage {
            transport: ContentDigest::of(b"rotated"),
            ..lineage.clone()
        };
        assert!(held(&second, &key, &record, &policy.permit, Some(&moved)).is_none());
        let mut stale = record.clone();
        stale
            .lease
            .as_mut()
            .ok_or(TestError::Missing("lease"))?
            .epoch += 1;
        assert!(held(&second, &key, &stale, &policy.permit, Some(&lineage)).is_none());
        drop(lock);
        assert!(held(&second, &key, &record, &policy.permit, Some(&lineage)).is_none());
        let _lock = store.lock(&key).map_err(ctx("lock for policy check"))?;
        fs::write(&approval, b"withdrawn").map_err(ctx("withdraw operator approval"))?;
        assert!(held(&second, &key, &record, &policy.permit, Some(&lineage)).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn handoff_settles_once_and_a_conflicting_replay_cannot_replace_it() -> TestResult {
        let temp = temp_dir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))
            .map_err(ctx("private owner"))?;
        let path = temp.path().join("owner");
        fs::write(&path, b"private").map_err(ctx("owner"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("private policy"))?;
        let (_, revision) = some_or(private(&path), "owner pin")?;
        let mut selection = grant(permit()?);
        selection.valid_until_ms = some_or(
            now_ms()
                .and_then(|now| now.checked_add(30_000))
                .and_then(NonZeroU64::new),
            "expiry",
        )?;
        let approval = Approval {
            selection,
            path,
            revision,
        };
        let jobs = Arc::new(JobStore::new(temp.path()));
        let budget = Budget {
            max_tokens: Some(16),
            max_wall: Some(SignedDuration::from_secs(20)),
            max_tool_calls: Some(0),
        };
        let input = serde_json::json!({"embedded_worker": approval.selection.permit});
        let record = record("native", input, budget.clone(), operator_scope())?;
        admit(&jobs, &record)?;
        let claim = claim_as_worker(&jobs, "native")?;
        let key = some_or(slot(&claim.job.id, approval.selection.attempt), "slot")?;
        let store = RecordStore::create_ambient(jobs.root()).map_err(ctx("read reservation"))?;
        let ledger = PromptTokenLedger::persisted(
            budget,
            claim.job.usage.clone(),
            jobs.clone(),
            claim.token.clone(),
        );
        let (_cancel, cancellation) = watch::channel(false);
        let remote = async {
            while read::<Reservation>(&store, OPEN, &key).flatten().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let nonce = ContentDigest::of(b"nonce");
            let finish = |tokens| WorkerOperation::Finish {
                nonce,
                outcome: ContentDigest::of(b"approved result"),
                tokens,
                completed: true,
            };
            let lease = claim.token.endpoint_commitment();
            assert!(received(&store, &key, lease, finish(3), &|| false).is_none());
            assert!(received(&store, &key, lease, finish(3), &|| true).is_some());
            assert!(received(&store, &key, lease, finish(3), &|| true).is_some());
            assert!(received(&store, &key, lease, finish(4), &|| true).is_none());
        };
        let work = wait(
            &claim,
            &approval,
            &ledger,
            &jobs,
            Duration::from_secs(5),
            cancellation,
            None,
        );
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, remote) })
                .await
                .map_err(ctx("handoff deadline"))?;
        let outcome = ledger.finish(some_or(result, "handoff")?).await;
        assert!(matches!(outcome, JobOutcome::Succeeded { .. }));
        assert_eq!(
            jobs.get(&claim.job.id)
                .map_err(ctx("charged"))?
                .job
                .usage
                .tokens,
            3
        );
        let (_cancel, cancellation) = watch::channel(false);
        assert!(
            wait(
                &claim,
                &approval,
                &ledger,
                &jobs,
                Duration::from_secs(1),
                cancellation,
                None
            )
            .await
            .is_none()
        );
        Ok(())
    }
}
