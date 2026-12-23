use super::*;

use std::{
    collections::{BTreeMap, VecDeque},
    fs, io,
    path::PathBuf,
    sync::Arc,
};

use harw_authority::{
    Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
};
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
    let jobs = Arc::new(JobStore::new(directory.path()));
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
    let profile = fixture.directory.path();
    let before = stored_bytes(profile).map_err(ctx("snapshot ledgers"))?;

    // No original JobStore, CycleStore or fixture worker is still alive.
    let jobs = JobStore::new(profile);
    let first = some_or(
        verified(&jobs, &fixture.status).map_err(ctx("verify result"))?,
        "verified result",
    )?;
    let cycles = some_or(
        CycleStore::open_existing_in_job_root(jobs.root()).map_err(ctx("reopen cycle store"))?,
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
    assert_eq!(
        stored_bytes(profile).map_err(ctx("compare ledgers"))?,
        before
    );
    Ok(())
}

#[tokio::test]
async fn refuses_stale_status_substituted_checkpoint_and_substituted_outcome() -> TestResult {
    let fixture = complete_real_read_only_cycle().await?;
    let jobs = JobStore::new(fixture.directory.path());
    let root = jobs.root();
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
        RecordStore::<StoredJob>::open_existing_ambient(root)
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

/// Results from other servers, decided like those of this host.
#[cfg(feature = "onion-internal-probe")]
mod peers {
    use super::{
        super::{
            tests::{Fixture, fixture},
            *,
        },
        stored_bytes,
    };
    use crate::{
        personal_uia_team::peer::finished_fixture,
        test_support::{TestError, TestResult, ctx, some_or},
    };
    use std::{fs, path::PathBuf};

    const FINDING: &str = "One date differs";

    struct Peers {
        fixture: Fixture,
        remote: PathBuf,
        work: WorkId,
    }

    fn peers() -> TestResult<Peers> {
        let fixture = fixture()?;
        let remote = fixture.home.path().join("remote");
        let work = finished_fixture(&remote, &fixture.record.instance, FINDING)
            .map_err(ctx("finished peer work"))?;
        Ok(Peers {
            fixture,
            remote,
            work,
        })
    }

    impl Peers {
        fn open(&self) -> TestResult<Result<Decidable, Gap>> {
            peer_result(&self.remote, &self.fixture.record, &self.work).map_err(ctx("peer result"))
        }

        fn found(&self) -> TestResult<Decidable> {
            self.open()?
                .map_err(|gap| TestError::Unexpected(format!("{gap:?}")))
        }

        fn decide(
            &self,
            result: &AssistantResultReference,
            expected: u64,
            decision: AssistantResultDecision,
            note: Option<&str>,
        ) -> TestResult<Decided> {
            let change = AssistantResultDecisionChange {
                target: AssistantResultTarget::Peer {
                    work: self.work.clone(),
                },
                result: result.clone(),
                expected,
                decision,
                note: note.map(str::to_owned),
            };
            let instance_dir = self.fixture.home.path().join("instance");
            let (jobs, record) = (&self.fixture.jobs, &self.fixture.record);
            decide(&self.remote, &instance_dir, jobs, record, &change, &|| true)
                .map_err(ctx("decide"))
        }

        fn accepted(&self) -> TestResult<Vec<AcceptedPeer>> {
            let instance = &self.fixture.record.instance;
            accepted_peers(&self.remote, &self.fixture.jobs, instance).map_err(ctx("accepted"))
        }

        /// The stored text of the one result.
        fn text(&self) -> TestResult<PathBuf> {
            let stored = stored_bytes(&self.remote).map_err(ctx("stored files"))?;
            let text = stored.into_iter().find(|(path, bytes)| {
                bytes.is_some()
                    && path
                        .parent()
                        .is_some_and(|directory| directory.ends_with("results"))
            });
            Ok(self.remote.join(some_or(text, "stored text")?.0))
        }
    }

    #[test]
    fn a_result_of_another_server_is_opened_and_decided_without_touching_its_journal() -> TestResult
    {
        use AssistantResultDecision as D;
        let peers = peers()?;
        let before = stored_bytes(&peers.remote).map_err(ctx("snapshot"))?;
        let found = peers.found()?;
        let Some(AssistantResultContent::Peer {
            from,
            server,
            work_kind,
            state,
            untrusted_output,
            ..
        }) = found.content
        else {
            return Err(TestError::Unexpected("content".into()));
        };
        assert_eq!(
            (from.as_str(), server.as_str()),
            ("second", "server-second")
        );
        assert_eq!(work_kind, AssistantContributionKind::Analysis);
        assert_eq!(state, AssistantWorkState::Completed);
        assert_eq!(some_or(untrusted_output, "text")?.findings, [FINDING]);
        assert!(found.updated_at.is_some());
        let listed = received_peers(&peers.remote, &peers.fixture.record).map_err(ctx("list"))?;
        assert!(listed.results.len() == 1 && !listed.partial);

        assert!(peers.accepted()?.is_empty());
        for (expected, decision, note) in [
            (0, D::Accepted, None),
            (1, D::Rejected, None),
            (2, D::ClarificationRequested, Some("Which date?")),
            (3, D::Accepted, None),
        ] {
            let decided = peers.decide(&found.reference, expected, decision, note)?;
            assert!(matches!(
                decided,
                Decided::Applied {
                    current_revision,
                    replay: false,
                    ..
                } if current_revision.get() == expected + 1
            ));
            // The conversation gets it only while it is accepted.
            let accepted = peers.accepted()?;
            assert_eq!(accepted.len(), usize::from(decision == D::Accepted));
            for row in accepted {
                assert!(row.reference == found.reference && row.work == peers.work);
                assert_eq!(row.server.as_str(), "server-second");
                assert_eq!(row.tokens, Some(1200));
                assert_eq!(row.output.findings, [FINDING]);
            }
        }
        // Repeating a change returns its receipt.
        let again = peers.decide(&found.reference, 3, D::Accepted, None)?;
        assert!(matches!(again, Decided::Applied { replay: true, .. }));
        let after = stored_bytes(&peers.remote).map_err(ctx("compare"))?;
        assert!(before == after);
        assert!(!peers.fixture.home.path().join("instance").exists());
        Ok(())
    }

    #[test]
    fn a_changed_or_lost_text_is_named_and_no_longer_accepted() -> TestResult {
        use AssistantResultDecision as D;
        let peers = peers()?;
        let found = peers.found()?;
        peers.decide(&found.reference, 0, D::Accepted, None)?;
        assert_eq!(peers.accepted()?.len(), 1);
        let path = peers.text()?;
        let text = fs::read_to_string(&path).map_err(ctx("read text"))?;
        fs::write(&path, text.replace("One", "Two")).map_err(ctx("change text"))?;
        for gap in [Gap::Damaged, Gap::Missing] {
            assert!(peers.open()?.err() == Some(gap));
            assert!(matches!(
                peers.decide(&found.reference, 1, D::Rejected, None)?,
                Decided::Conflict {
                    result: None,
                    decision_revision: 1,
                }
            ));
            assert!(peers.accepted()?.is_empty());
            let listed =
                received_peers(&peers.remote, &peers.fixture.record).map_err(ctx("list"))?;
            assert!(listed.results.is_empty() && listed.partial);
            if gap == Gap::Damaged {
                fs::remove_file(&path).map_err(ctx("remove text"))?;
            }
        }
        // The same text is the same result, and its decision still holds.
        fs::write(&path, text).map_err(ctx("restore text"))?;
        assert!(peers.found()?.reference == found.reference);
        assert_eq!(peers.accepted()?.len(), 1);
        Ok(())
    }

    #[test]
    fn another_assistant_of_the_owner_sees_nothing() -> TestResult {
        let mut peers = peers()?;
        let found = peers.found()?;
        peers.decide(&found.reference, 0, AssistantResultDecision::Accepted, None)?;
        peers.fixture.record.instance.instance_id =
            AssistantInstanceId::parse("other").map_err(ctx("other assistant"))?;
        assert!(peers.open()?.err() == Some(Gap::Missing));
        let listed = received_peers(&peers.remote, &peers.fixture.record).map_err(ctx("list"))?;
        assert!(listed.results.is_empty() && !listed.partial);
        assert!(peers.accepted()?.is_empty());
        Ok(())
    }

    #[test]
    fn an_unreadable_decision_accepts_nothing() -> TestResult {
        let peers = peers()?;
        let found = peers.found()?;
        peers.decide(&found.reference, 0, AssistantResultDecision::Accepted, None)?;
        let directory = peers.fixture.jobs.root().join(DECISIONS);
        for entry in fs::read_dir(directory).map_err(ctx("decisions"))? {
            let path = entry.map_err(ctx("decision"))?.path();
            fs::write(path, b"{}").map_err(ctx("damage decision"))?;
        }
        assert!(peers.accepted()?.is_empty());
        assert!(peers.found()?.reference == found.reference);
        Ok(())
    }
}
