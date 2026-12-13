use super::*;

use std::{
    collections::{BTreeMap, VecDeque},
    fs, io,
    path::PathBuf,
    sync::Arc,
};

use harw_authority::{Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
use harw_core::cancel::CancelToken;
use harw_job_runtime::{JobOutcome, LeaseToken};
use harw_job_store::{RecordStore, StoreError};
use harw_plan_bridge::{
    CYCLE_STORE_DIR, CeilingReissuer, ContentCheck, CycleAdmission, CycleCheckpoint, CycleDriver,
    CycleProposal, CycleProposer, CycleRefusal, ExplorerCycleExecutor, LeaseHold,
    LeaseLivenessGuard, ReadOnlyCycleSpec, Segment, StepFailure,
    cycle_job::{INTENT_CYCLE_INPUT_SCHEMA_VERSION, build_ready_cycle_job},
};
use harw_session_store::{ClaimRequest, CompleteRequest, job_store::JobLeaseGuard};
use harw_types::{TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};

use crate::test_support::{TestError, TestResult, ctx, some_or};

struct Script(VecDeque<CycleProposal>);

impl CycleProposer for Script {
    async fn propose(
        &mut self,
        _: &CycleAdmission,
        _: &CycleCheckpoint,
        last_refusal: Option<CycleRefusal>,
        _: &CancelToken,
    ) -> Result<CycleProposal, StepFailure> {
        if last_refusal.is_some() {
            return Err(StepFailure::new("an expected fixture decision was refused"));
        }
        self.0
            .pop_front()
            .ok_or_else(|| StepFailure::new("fixture script exhausted"))
    }
}

struct LiveJobs(Arc<JobStore>);
struct Hold(JobLeaseGuard);

impl LeaseLivenessGuard for LiveJobs {
    fn hold(&self, token: &LeaseToken) -> Result<Box<dyn LeaseHold>, String> {
        let hold = self
            .0
            .hold_live_lease(token)
            .map_err(|error| error.to_string())?;
        Ok(Box::new(Hold(hold)))
    }
}

impl LeaseHold for Hold {
    fn still_live(&self) -> Result<(), String> {
        self.0.still_live().map_err(|error| error.to_string())
    }
}

struct CompletedCycle {
    directory: tempfile::TempDir,
    status: TriggerJobStatus,
}

impl CompletedCycle {
    fn jobs_root(&self) -> PathBuf {
        self.directory.path().join("jobs")
    }
}

async fn complete_real_read_only_cycle() -> TestResult<CompletedCycle> {
    let directory = tempfile::tempdir().map_err(ctx("fixture root"))?;
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).map_err(ctx("create workspace"))?;
    fs::write(workspace_root.join("marker.txt"), "accepted marker")
        .map_err(ctx("put fixture evidence"))?;
    let tenant = TenantId::from_str("uia-result-fixture");
    let workspace = WorkspaceId::from_str("result-workspace");
    let binding = WorkspaceRegistry::build(
        directory.path(),
        [WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: PathBuf::from("workspace"),
        }],
    )
    .map_err(ctx("workspace registry"))?
    .resolve(&tenant, &workspace)
    .map_err(ctx("workspace binding"))?;
    let authority = SandboxSpec::from_resolved(
        binding.clone(),
        PermissionSet::from_policy([Permission::ReadWorkspace]),
    )
    .authority()
    .clone();

    let work = WorkId::try_from_str("uia-result-fixture-work").map_err(ctx("work id"))?;
    let spec = ReadOnlyCycleSpec::new(
        "Check the fixture marker".to_owned(),
        BTreeMap::from([("marker".to_owned(), "marker.txt".to_owned())]),
        BTreeMap::from([(
            "marker-present".to_owned(),
            ContentCheck {
                target: "marker".to_owned(),
                must_contain: vec!["accepted marker".to_owned()],
                must_not_contain: Vec::new(),
            },
        )]),
        None,
    );
    let input = IntentCycleJobInput {
        schema_version: INTENT_CYCLE_INPUT_SCHEMA_VERSION,
        cycle_id: work.as_str().to_owned(),
        intent_id: format!("intent-{}", work.as_str()),
        spec,
        requested_by: "fixture-operator".to_owned(),
        tenant: Some(tenant),
        workspace_root: Some(binding.canonical_root().to_path_buf()),
        learning_root: None,
        personal_execution: None,
    };
    let plan = input
        .spec
        .plan(&input.intent_id)
        .map_err(ctx("read-only plan"))?;
    let now = Timestamp::now();
    let jobs = Arc::new(JobStore::new(&directory.path().join("jobs")));
    let ready = build_ready_cycle_job(&binding, work.clone(), &input, Some(1_000), now, now)
        .map_err(ctx("construct canonical ready job"))?;
    jobs.admit(&ready).map_err(ctx("admit fixture job"))?;
    let claim = jobs
        .claim(
            &work,
            &ClaimRequest {
                worker_id: "result-test-worker".into(),
                lease_ttl: SignedDuration::from_secs(60),
                now,
            },
        )
        .map_err(ctx("claim fixture job"))?;
    let store = Arc::new(
        CycleStore::open_in_job_root(jobs.root())
            .map_err(ctx("cycle store"))?
            .with_lease_liveness(Arc::new(LiveJobs(Arc::clone(&jobs)))),
    );
    let record = CycleRecord::new(
        input.cycle_id.clone(),
        work.clone(),
        CycleCheckpoint::initial(&plan.admission, &authority, 0),
    )
    .map_err(ctx("new cycle record"))?;
    store
        .create(&record)
        .map_err(ctx("persist initial record"))?;

    let script = Script(VecDeque::from([
        CycleProposal::Advance {
            segments: vec![Segment::Read {
                target: "marker".into(),
            }],
        },
        CycleProposal::Verify {
            evidence_id: format!("{}-0:marker", input.cycle_id),
        },
        CycleProposal::Complete {},
    ]));
    let executor = ExplorerCycleExecutor::new(authority.clone(), plan.targets, plan.checks);
    let mut driver = CycleDriver::new(
        store,
        script,
        executor,
        Arc::new(CeilingReissuer::new(authority)),
    );
    let outcome = driver
        .run(
            &input.cycle_id,
            &claim.token,
            &plan.admission,
            &CancelToken::new(),
        )
        .await
        .map_err(ctx("drive real read/verify/complete cycle"))?;
    assert!(matches!(
        &outcome,
        CycleRunOutcome::Terminal {
            terminal: CycleTerminal::CompletionProposed,
            ..
        }
    ));
    let terminal = CompleteRequest {
        token: claim.token,
        completed_at: Timestamp::now(),
        outcome: job_outcome(&input.cycle_id, Ok(outcome)),
    };
    jobs.complete(&work, &terminal)
        .map_err(ctx("complete through live job token"))?;
    assert!(jobs.complete(&work, &terminal).is_err());
    let completed = jobs.get(&work).map_err(ctx("read durable completion"))?;
    let status = TriggerJobStatus {
        work_id: work,
        revision: completed.revision,
        updated_at: completed.job.updated_at,
        state: completed.job.state.into(),
        disposition: completed.disposition(),
    };
    Ok(CompletedCycle { directory, status })
}

fn stored_bytes(root: &Path) -> io::Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    fn collect(
        root: &Path,
        dir: &Path,
        entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(io::Error::other)?
                .to_path_buf();
            if entry.file_type()?.is_dir() {
                entries.insert(relative, None);
                collect(root, &path, entries)?;
            } else {
                entries.insert(relative, Some(fs::read(path)?));
            }
        }
        Ok(())
    }
    let mut entries = BTreeMap::new();
    collect(root, root, &mut entries)?;
    Ok(entries)
}

#[tokio::test]
async fn verifies_fenced_read_only_result_after_reopen_without_writes() -> TestResult {
    let fixture = complete_real_read_only_cycle().await?;
    let root = fixture.jobs_root();
    let before = stored_bytes(&root).map_err(ctx("snapshot ledgers"))?;

    // No original JobStore, CycleStore or fixture worker is still alive.
    let jobs = JobStore::new(&root);
    let first = some_or(
        verified(&jobs, &fixture.status).map_err(ctx("verify result"))?,
        "verified result",
    )?;
    let cycles = some_or(
        CycleStore::open_existing_in_job_root(&root).map_err(ctx("reopen cycle store"))?,
        "reopened cycle store",
    )?;
    let checkpoint = cycles
        .load(fixture.status.work_id.as_str())
        .map_err(ctx("read committed checkpoint"))?
        .checkpoint;
    assert_eq!(first.attempt_epoch.get(), checkpoint.fence.epoch);
    assert_eq!(first.sequence.get(), checkpoint.fence.sequence);
    assert_eq!(first.verified_criteria.get(), 1);
    assert!(first.requires_owner_acceptance);
    assert_eq!(
        verified(&jobs, &fixture.status).map_err(ctx("re-read result"))?,
        Some(first)
    );
    assert_eq!(stored_bytes(&root).map_err(ctx("compare ledgers"))?, before);
    Ok(())
}

#[tokio::test]
async fn refuses_stale_status_substituted_checkpoint_and_substituted_outcome() -> TestResult {
    let fixture = complete_real_read_only_cycle().await?;
    let root = fixture.jobs_root();
    let jobs = JobStore::new(&root);
    let id = fixture.status.work_id.as_str();
    let mut stale = fixture.status.clone();
    stale.revision -= 1;
    assert!(verified(&jobs, &stale).is_err());

    let cycles = RecordStore::<CycleRecord>::open_existing_ambient(&root.join(CYCLE_STORE_DIR))
        .map_err(ctx("open fixture cycle records"))?;
    let cycles = some_or(cycles, "fixture cycle records")?;
    let original = cycles.load(id).map_err(ctx("read original cycle"))?;
    cycles
        .update_locked::<_, StoreError, _>(id, |cycle| {
            cycle.checkpoint.fence.epoch = original.checkpoint.fence.epoch - 1;
            Ok(())
        })
        .map_err(ctx("tamper with fixture cycle fence"))?;
    assert!(verified(&jobs, &fixture.status).is_err());

    cycles
        .update_locked::<_, StoreError, _>(id, |cycle| {
            *cycle = original.clone();
            cycle.checkpoint.intent_digest = ContentDigest::of(b"substituted intent");
            Ok(())
        })
        .map_err(ctx("substitute fixture checkpoint"))?;
    assert!(verified(&jobs, &fixture.status).is_err());

    cycles
        .update_locked::<_, StoreError, _>(id, |cycle| {
            *cycle = original.clone();
            cycle
                .checkpoint
                .claims
                .insert("substituted".into(), "not the completed checkpoint".into());
            Ok(())
        })
        .map_err(ctx("substitute projection-invisible checkpoint data"))?;
    assert!(verified(&jobs, &fixture.status).is_err());

    cycles
        .update_locked::<_, StoreError, _>(id, |cycle| {
            *cycle = original;
            Ok(())
        })
        .map_err(ctx("restore fixture checkpoint"))?;
    assert!(
        verified(&jobs, &fixture.status)
            .map_err(ctx("restored result"))?
            .is_some()
    );

    let records = some_or(
        RecordStore::<StoredJob>::open_existing_ambient(&root)
            .map_err(ctx("open fixture job records"))?,
        "fixture job records",
    )?;
    records
        .update_locked::<_, StoreError, _>(id, |job| {
            if let Some(JobOutcome::Succeeded { result }) =
                job.completion.as_mut().map(|done| &mut done.outcome)
                && let Some(result) = result.as_object_mut()
            {
                result.remove("checkpoint_digest");
            }
            Ok(())
        })
        .map_err(ctx(
            "simulate legacy completion without a checkpoint commitment",
        ))?;
    assert!(
        verified(&jobs, &fixture.status)
            .map_err(ctx("legacy lifecycle stays observable"))?
            .is_none()
    );

    records
        .update_locked::<_, StoreError, _>(id, |job| {
            if let Some(completion) = job.completion.as_mut() {
                completion.outcome = JobOutcome::Succeeded {
                    result: serde_json::json!({"substituted": true}),
                };
            }
            Ok(())
        })
        .map_err(ctx("substitute successful fixture outcome"))?;
    let replaced = jobs
        .get(&fixture.status.work_id)
        .map_err(ctx("inspect substituted outcome"))?;
    assert_eq!(replaced.disposition(), JobDisposition::Succeeded);
    assert_eq!(replaced.revision, fixture.status.revision);
    assert!(verified(&jobs, &fixture.status).is_err());
    Ok(())
}
