//! External consumer of the same claim host used by the embedded CLI.
#![cfg(feature = "native-work-advice")]
#![forbid(unsafe_code)]

use harw_cli::native_work_claim::{
    ClaimStatus, NativeWorkAdvice, NativeWorkClaim, NativeWorkFence, WorkRefusal,
};
use harw_cli::{CompiledWorkFactory, ErasedWorkEngine, HomeChoice};
use harw_native_model::{Cancellation, Engine, Error, NativeModel, PackagePin};
use harw_plan::goal::{Goal, GoalId, GoalReport, GoalStatus, evaluate_goal_with_evidence};
use harw_plan::testing::{base_node, base_plan};
use harw_plan::{Criterion, Plan, PlanNodeStatus, VerificationStep};
use harw_plan_bridge::native_work_state::{NativeWorkState, exact_work_source_receipt};
use harw_plan_bridge::work_driver::{
    BudgetUsageSnapshot, VerificationState, WorkDriveInput, WorkDriveLimits,
};
use harw_types::ContentDigest;
use time::OffsetDateTime;

struct Synthetic;

impl Engine for Synthetic {
    type Request = NativeWorkState;
    type Response = NativeWorkAdvice;

    fn infer(&self, state: NativeWorkState, cancel: &Cancellation) -> Result<NativeWorkAdvice, Error> {
        assert!(!cancel.requested());
        assert_eq!(state.present, [true, false, false, false, false, false]);
        Ok(NativeWorkAdvice::ReviewCompletion)
    }
}

fn factory(scope: ContentDigest) -> Result<NativeModel<ErasedWorkEngine>, Error> {
    let interface = b"fixture work advice";
    let weights = b"synthetic constant";
    let pin = PackagePin {
        interface: ContentDigest::of(interface),
        weights: ContentDigest::of(weights),
    };
    let model = NativeModel::default();
    model.start(pin, interface, weights, scope, |_| Ok(ErasedWorkEngine::new(Synthetic)))?;
    Ok(model)
}

struct Fixture {
    goal: Goal,
    plan: Plan,
    report: GoalReport,
    verification: VerificationState,
}

impl Fixture {
    fn new() -> Self {
        let mut plan = base_plan();
        let mut node = base_node("fixture");
        let criterion = Criterion {
            description: "Synthetic artifact".into(),
            verification: vec![VerificationStep::Artifact { path: "src/fixture.rs".into() }],
        };
        node.status = PlanNodeStatus::Ready;
        node.acceptance_criteria.push(criterion.clone());
        plan.nodes.push(node);
        let mut goal = Goal::draft(GoalId::new("goal-test"), plan.goal_statement.clone(), None);
        goal.revision = 1;
        goal.status = GoalStatus::Active;
        goal.plan_id = Some(plan.id.clone());
        goal.plan_revision = Some(plan.revision);
        goal.acceptance_criteria.push(criterion);
        plan.goal_id = Some(goal.id.as_str().to_owned());
        let report = evaluate_goal_with_evidence(&goal, Some(&plan));
        Self { goal, plan, report, verification: VerificationState::NotRun }
    }

    fn input(&self) -> WorkDriveInput<'_> {
        let now = OffsetDateTime::UNIX_EPOCH;
        WorkDriveInput {
            goal: &self.goal,
            report: &self.report,
            iteration: 0,
            workers: &[],
            scope_hints: &[],
            usage: BudgetUsageSnapshot {
                tokens_used: 0,
                started_at: now,
                iterations_without_progress: 0,
            },
            limits: WorkDriveLimits::default(),
            verification: &self.verification,
            judge: None,
            worker_role: None,
            effective_parallel: None,
            now,
        }
    }

    fn fence(&self, lease: &[u8]) -> Result<NativeWorkFence, &'static str> {
        Ok(NativeWorkFence {
            scope: ContentDigest::of(b"fixture owner"),
            lease: ContentDigest::of(lease),
            source: exact_work_source_receipt(&self.input(), &self.plan).map_err(|_| "source")?,
        })
    }
}

#[test]
fn linked_entry_and_separate_claims_use_the_same_factory_type() -> Result<(), &'static str> {
    let _: fn(&'static [u8], HomeChoice, CompiledWorkFactory) -> std::process::ExitCode =
        harw_cli::run_with_embedded_uia_and_work_model;
    let f = Fixture::new();
    let input = f.input();
    let a = NativeWorkClaim::new(factory);
    let b = NativeWorkClaim::new(factory);
    let first = f.fence(b"first lease")?;
    let second = f.fence(b"second lease")?;
    assert_eq!(a.status(), ClaimStatus::Idle);
    assert_eq!(a.review(&input, &f.plan, || Ok(first)), Ok(NativeWorkAdvice::ReviewCompletion));
    assert_eq!(a.status(), ClaimStatus::Ready);
    assert_eq!(a.review(&input, &f.plan, || Ok(second)), Err(WorkRefusal::Stale));
    assert_eq!(a.status(), ClaimStatus::Stopped);
    assert_eq!(b.review(&input, &f.plan, || Ok(second)), Ok(NativeWorkAdvice::ReviewCompletion));
    assert_eq!(b.stop(), Ok(()));
    assert_eq!(b.stop(), Ok(()));
    assert_eq!(b.status(), ClaimStatus::Stopped);
    assert_eq!(f.fence(b"first lease")?, first);
    assert_eq!(f.goal.status, GoalStatus::Active);
    Ok(())
}

#[test]
fn denied_before_loading_and_closed_before_reuse() {
    let f = Fixture::new();
    let claim = NativeWorkClaim::new(|_| unreachable!("denied factory"));
    assert_eq!(claim.review(&f.input(), &f.plan, || Err(WorkRefusal::Denied)),
        Err(WorkRefusal::Denied));
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    assert_eq!(claim.review(&f.input(), &f.plan, || unreachable!("closed admission")),
        Err(WorkRefusal::Model(Error::Cancelled)));
}

#[test]
fn interrupt_during_live_readback_discards_result_and_rejects_overlap() -> Result<(), &'static str> {
    let f = Fixture::new();
    let input = f.input();
    let claim = NativeWorkClaim::new(factory);
    let fence = f.fence(b"lease")?;
    let result = claim.review(&input, &f.plan, || {
        if claim.status() == ClaimStatus::Reviewing {
            assert_eq!(claim.review(&input, &f.plan, || Ok(fence)),
                Err(WorkRefusal::Model(Error::Busy)));
            claim.stop().map_err(WorkRefusal::Model)?;
            assert_eq!(claim.status(), ClaimStatus::Draining);
        }
        Ok(fence)
    });
    assert_eq!(result, Err(WorkRefusal::Model(Error::Cancelled)));
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    Ok(())
}

mod turn {
    use super::*;
    use harw_cli::native_work_claim::turn::{NativeTurnClaim, TurnBinding, TurnOwner};
    use harw_context_ledger::{FileLedger, LedgerEntry, LedgerKind, LedgerSink};
    use harw_core::session::{AgentSession, TurnHandle};
    use harw_extension_api::ExtensionRegistryBuilder;
    use harw_job_runtime::{Budget, Job, JobKind, JobScope, LeaseToken, RetryPolicy, StoredJob};
    use harw_native_model_bridge::session_context::ContextAdmission;
    use harw_ops::work_driver::{
        AdmittedPlanBaseline, UIA_WORK_DRIVER_ROLE, WORK_DRIVER_INPUT_SCHEMA_VERSION,
        WORK_DRIVER_JOB_KIND, WorkDriverCaller, WorkDriverJobInput,
    };
    use harw_plan_bridge::work_driver::WorkDriver;
    use harw_session_store::{JobStore, job_store::{CancelRequest, ClaimRequest, RenewalRequest}};
    use harw_types::{AgentRole, ApprovalActor, TenantId, WorkId, WorkspaceId};
    use jiff::{SignedDuration, Timestamp};
    use std::num::{NonZeroU32, NonZeroU64};
    use std::sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering}};

    type ResultOf<T> = Result<T, Box<dyn std::error::Error>>;

    struct Owner {
        grant: TurnBinding,
        generation: AtomicU64,
        rotate_on_read: AtomicBool,
        revised: AtomicBool,
        fixture: Fixture,
    }

    impl TurnOwner for Owner {
        fn current(&self) -> Option<TurnBinding> {
            let mut grant = self.grant.clone();
            grant.owner_generation = NonZeroU64::new(self.generation.load(Ordering::Acquire))?;
            if self.revised.load(Ordering::Acquire) {
                grant.turn_revision = ContentDigest::of(b"new ledger revision");
            }
            Some(grant)
        }

        fn latest(&self) -> Option<(Goal, Plan)> {
            if self.rotate_on_read.swap(false, Ordering::AcqRel) {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            Some((self.fixture.goal.clone(), self.fixture.plan.clone()))
        }
    }

    struct Live {
        owner: Owner,
        jobs: JobStore,
        token: LeaseToken,
        issued: harw_job_runtime::JobClaim,
        session: AgentSession,
        turn: TurnHandle,
        _dir: tempfile::TempDir,
    }

    impl Live {
        fn new() -> ResultOf<Self> {
            Self::admit("goal-test")
        }

        fn admit(stored_goal: &str) -> ResultOf<Self> {
            Self::admit_at(stored_goal, Timestamp::now())
        }

        fn admit_at(stored_goal: &str, now: Timestamp) -> ResultOf<Self> {
            let dir = tempfile::tempdir()?;
            let jobs = JobStore::new(dir.path());
            let ledger = Arc::new(FileLedger::open(dir.path(), 4096).map_err(|_| "ledger")?);
            let (events, _) = tokio::sync::mpsc::unbounded_channel();
            let mut session = AgentSession::new(
                AgentRole::Assistant, None, ExtensionRegistryBuilder::default().build(), events,
            ).with_context_ledger(Some(ledger.clone()));
            let turn = session.try_start_turn().map_err(|_| "turn")?;
            ledger.record(&[LedgerEntry::new(
                session.id().as_str(), turn.turn_id.as_str(), LedgerKind::Offered, "fixture",
            )]);

            let tenant = TenantId::from_str("tenant-fixture");
            let scope = JobScope::new(
                tenant.clone(),
                WorkspaceId::from_str("workspace-fixture"),
                ApprovalActor::Operator { id: "fixture-owner".into() },
            );
            let mut fixture = Fixture::new();
            fixture.goal.tenant = Some(tenant.clone());
            fixture.plan.tenant = Some(tenant.clone());
            fixture.report = evaluate_goal_with_evidence(&fixture.goal, Some(&fixture.plan));
            let input = WorkDriverJobInput {
                schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
                goal_id: stored_goal.into(),
                plan_id: Some(fixture.plan.id.as_str().into()),
                plan_revision: Some(fixture.plan.revision.value()),
                admitted_plan: Some(AdmittedPlanBaseline::capture(&fixture.plan)?),
                prerequisites: None,
                orchestrator_role: UIA_WORK_DRIVER_ROLE.into(),
                requested_by: "fixture-owner".into(),
                spec: WorkDriverCaller::uia_default_spec(),
                frozen_scope: None,
                tenant: Some(tenant),
            };
            let work_id = WorkId::new();
            let mut job = Job::new(
                work_id.clone(),
                JobKind::Custom(WORK_DRIVER_JOB_KIND.into()),
                Budget::unbounded(),
                RetryPolicy {
                    max_attempts: 2,
                    base_delay: SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            );
            job.mark_ready(now).map_err(|_| "ready")?;
            jobs.admit(&StoredJob {
                job,
                scope: scope.clone(),
                input: serde_json::to_value(input)?,
                submitted_at: now,
                not_before: now,
                lease: None,
                lease_epoch: 0,
                completion: None,
                cancellation: None,
                revision: 0,
                trace: None,
            })
            .map_err(|_| "admit")?;
            let issued = jobs
                .claim(
                    &work_id,
                    &ClaimRequest {
                        worker_id: "fixture-worker".into(),
                        lease_ttl: SignedDuration::from_secs(60),
                        now,
                    },
                )
                .map_err(|_| "claim")?;
            let token = issued.token.clone();
            let admission =
                ContextAdmission::new(ContentDigest::of(b"fixture session scope"), &session, &turn)
                    .ok_or("admission")?;
            let owner = Owner {
                grant: TurnBinding {
                    admission,
                    work_id,
                    scope,
                    lease: token.endpoint_commitment(),
                    attempt: NonZeroU32::MIN,
                    job_revision: NonZeroU64::new(jobs.get(&token.work_id)?.revision).ok_or("revision")?,
                    goal_id: fixture.goal.id.clone(),
                    goal_revision: NonZeroU64::new(fixture.goal.revision).ok_or("goal revision")?,
                    plan: AdmittedPlanBaseline::capture(&fixture.plan)?,
                    expires_at: Timestamp::now().checked_add(SignedDuration::from_secs(60))?,
                    owner_generation: NonZeroU64::MIN,
                    turn_revision: ContentDigest::of(b"fixture turn revision"),
                },
                generation: AtomicU64::new(1),
                rotate_on_read: AtomicBool::new(false),
                revised: AtomicBool::new(false),
                fixture,
            };
            Ok(Self {
                owner,
                jobs,
                token,
                issued,
                session,
                turn,
                _dir: dir,
            })
        }

        fn bind(&self, load: CompiledWorkFactory) -> ResultOf<NativeTurnClaim<'_>> {
            NativeTurnClaim::bind(&self.owner, &self.jobs, &self.token, Some(load))
                .map_err(|_| "bind".into())
        }
    }

    #[test]
    fn hosted_claim_cannot_be_reconstructed_by_a_restarted_driver() -> ResultOf<()> {
        use harw_cli::native_work_claim::turn::HostedTurnOwner;
        use harw_session_driver::{CoreDriverConfig, CoreTurnDriver};
        let live = Live::new()?;
        let driver = CoreTurnDriver::new(CoreDriverConfig::new(live._dir.path().to_owned()))?;
        let before = live.jobs.get(&live.token.work_id)?;
        let f = &live.owner.fixture;
        let expected = WorkDriver::decide_with_plan(&f.input(), &f.plan);
        assert!(
            HostedTurnOwner::from_claim(
                &driver,
                &live.session,
                &live.turn,
                &live.jobs,
                &live.issued,
            )
            .is_none()
        );
        assert_eq!(live.jobs.get(&live.token.work_id)?, before);
        assert_eq!(WorkDriver::decide_with_plan(&f.input(), &f.plan), expected);
        Ok(())
    }

    #[test]
    fn current_turn_returns_the_original_decision_without_completing_work() -> ResultOf<()> {
        let live = Live::new()?;
        let f = &live.owner.fixture;
        let input = f.input();
        let claim = live.bind(factory)?;
        let row = || live.jobs.get(&live.token.work_id).map_err(|_| "read");
        let before = serde_json::to_value(row()?)?;
        let expected = WorkDriver::decide_with_plan(&input, &f.plan);
        assert_eq!(
            claim.step(&live.session, &live.turn, &input, &f.plan),
            Ok((expected, Some(NativeWorkAdvice::ReviewCompletion)))
        );
        assert_eq!(claim.status(), ClaimStatus::Ready);
        assert_eq!(serde_json::to_value(row()?)?, before);
        assert_eq!(f.goal.status, GoalStatus::Active);
        assert_eq!(f.plan.nodes[0].status, PlanNodeStatus::Ready);

        live.owner.generation.store(2, Ordering::Release);
        assert_eq!(claim.step(&live.session, &live.turn, &input, &f.plan), Err(WorkRefusal::Stale));
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        Ok(())
    }

    #[test]
    fn missing_owner_or_different_lease_cannot_bind() -> ResultOf<()> {
        let live = Live::new()?;
        let mut other = live.token.clone();
        other.epoch += 1;
        let bind = |token| NativeTurnClaim::bind(&live.owner, &live.jobs, token, Some(factory));
        assert!(matches!(bind(&other), Err(WorkRefusal::Denied)));
        live.owner.generation.store(0, Ordering::Release);
        assert!(matches!(bind(&live.token), Err(WorkRefusal::Denied)));
        Ok(())
    }

    #[test]
    fn a_valid_lease_for_an_unrelated_goal_cannot_load_the_model() -> ResultOf<()> {
        let live = Live::admit("unrelated")?;
        let f = &live.owner.fixture;
        let claim = live.bind(|_| unreachable!("different durable target"))?;
        assert!(claim.step(&live.session, &live.turn, &f.input(), &f.plan).is_err());
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        Ok(())
    }

    #[test]
    fn foreign_turn_and_rotation_during_readback_retire_before_loading() -> ResultOf<()> {
        let live = Live::new()?;
        let other = Live::new()?;
        let f = &live.owner.fixture;
        let claim = live.bind(|_| unreachable!("foreign session"))?;
        assert_eq!(
            claim.step(&other.session, &other.turn, &f.input(), &f.plan),
            Err(WorkRefusal::Stale)
        );
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        let claim = live.bind(|_| unreachable!("owner rotated during readback"))?;
        live.owner.rotate_on_read.store(true, Ordering::Release);
        assert!(claim.step(&live.session, &live.turn, &f.input(), &f.plan).is_err());
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        Ok(())
    }

    #[test]
    fn embedded_entry_never_installs_an_ambient_factory() -> ResultOf<()> {
        // Isolate the CLI's process-wide home override from the other fixtures.
        const CHILD: &str = "HARW_NATIVE_WORK_ENTRY_CHILD";
        const CHECKED: &str = "embedded entry checked";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--nocapture",
                    "--exact",
                    "turn::embedded_entry_never_installs_an_ambient_factory",
                ])
                .env(CHILD, "1")
                .output()?;
            assert!(child.status.success(), "{child:?}");
            assert!(String::from_utf8_lossy(&child.stdout).contains(CHECKED));
            return Ok(());
        }
        let live = Live::new()?;
        let mut ir =
            harw_registry_defaults::embedded_agents::builtin_agent_irs(OffsetDateTime::UNIX_EPOCH)?
                .remove("explorer")
                .ok_or("builtin agent")?;
        ir.role = harw_agent_dsl::roles::AgentRoleId::UserInterface;
        let artifact = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id: ir.id.to_string(),
            name: "work-round-fixture".into(),
            ir: serde_json::to_value(ir.with_snapshot())?,
            files: vec![],
            children: vec![],
        })
        .build()?;
        let bytes: &'static [u8] = artifact.to_bytes().leak();
        harw_cli::embedded_uia::verify_embedded(bytes)?;
        // Force a normal startup refusal after verification, before dispatch.
        // Previously the loader leaked into bind(None) even on this error.
        harw_home::set_home_override(live._dir.path().to_owned())?;
        let code = harw_cli::run_with_embedded_uia_and_work_model(
            bytes,
            HomeChoice::Named("work-round-fixture"),
            |_| unreachable!("no turn grant"),
        );
        assert_eq!(code, std::process::ExitCode::from(2));
        assert!(matches!(
            NativeTurnClaim::bind(&live.owner, &live.jobs, &live.token, None),
            Err(WorkRefusal::Denied)
        ));
        println!("{CHECKED}");
        Ok(())
    }

    #[test]
    fn wrong_workspace_attempt_expiry_or_goal_revision_cannot_load() -> ResultOf<()> {
        let mut live = Live::new()?;
        let original = live.owner.grant.clone();
        let denied: CompiledWorkFactory = |_| unreachable!("invalid grant");
        live.owner.grant.scope = JobScope::new(
            original.scope.tenant().clone(),
            WorkspaceId::from_str("foreign"),
            original.scope.submitter().clone(),
        );
        assert!(live.bind(denied).is_err());
        live.owner.grant.scope = JobScope::new(
            TenantId::from_str("foreign"),
            original.scope.workspace().clone(),
            original.scope.submitter().clone(),
        );
        assert!(live.bind(denied).is_err());
        live.owner.grant.scope = JobScope::new(
            original.scope.tenant().clone(),
            original.scope.workspace().clone(),
            ApprovalActor::Operator {
                id: "another-operator".into(),
            },
        );
        assert!(live.bind(denied).is_err());
        live.owner.grant = original.clone();
        live.owner.grant.attempt = NonZeroU32::new(2).ok_or("attempt")?;
        assert!(live.bind(denied).is_err());
        live.owner.grant = original.clone();
        live.owner.grant.expires_at = Timestamp::UNIX_EPOCH;
        assert!(live.bind(denied).is_err());
        live.owner.grant = original.clone();
        live.owner.grant.plan.snapshot_digest = ContentDigest::of(b"foreign plan");
        {
            let claim = live.bind(denied)?;
            let f = &live.owner.fixture;
            assert!(
                claim
                    .step(&live.session, &live.turn, &f.input(), &f.plan)
                    .is_err()
            );
        }
        live.owner.grant = original;
        live.owner.grant.goal_revision = NonZeroU64::new(2).ok_or("goal revision")?;
        let claim = live.bind(denied)?;
        let f = &live.owner.fixture;
        assert!(
            claim
                .step(&live.session, &live.turn, &f.input(), &f.plan)
                .is_err()
        );
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        Ok(())
    }

    #[tokio::test]
    async fn readback_discards_advice_after_owner_change_stop_or_cancellation() -> ResultOf<()> {
        for change in ["current", "round", "revision", "revocation", "stop", "cancel", "renew"] {
            let live = Live::new()?;
            let claim = live.bind(factory)?;
            let f = &live.owner.fixture;
            let mut input = f.input();
            let pending = claim
                .step_pending(&live.session, &live.turn, &input, &f.plan)
                .map_err(|_| "admitted round")?;
            tokio::task::yield_now().await;
            match change {
                "current" => {
                    let expected = WorkDriver::decide_with_plan(&input, &f.plan);
                    assert_eq!(
                        pending.readback(&live.session, &live.turn, &input, &f.plan),
                        Ok((expected, Some(NativeWorkAdvice::ReviewCompletion)))
                    );
                    assert_eq!(claim.status(), ClaimStatus::Ready);
                    continue;
                }
                "round" => input.iteration += 1,
                "revision" => live.owner.revised.store(true, Ordering::Release),
                "revocation" => live.owner.generation.store(0, Ordering::Release),
                "stop" => claim.stop()?,
                "cancel" => {
                    live.jobs.cancel(
                        &live.token.work_id,
                        &CancelRequest {
                            cancelled_at: Timestamp::now(),
                            cancelled_by: live.owner.grant.scope.submitter().clone(),
                            reason: "fixture stopped".into(),
                        },
                    )?;
                }
                "renew" => {
                    live.jobs.renew(&RenewalRequest {
                        token: live.token.clone(),
                        now: Timestamp::now(),
                    })?;
                }
                _ => unreachable!(),
            }
            assert!(
                pending
                    .readback(&live.session, &live.turn, &input, &f.plan)
                    .is_err(),
                "{change}"
            );
            assert_eq!(claim.status(), ClaimStatus::Stopped, "{change}");
        }
        Ok(())
    }

    #[test]
    fn expired_lease_is_denied_even_with_a_current_owner() -> ResultOf<()> {
        let live = Live::admit_at(
            "goal-test",
            Timestamp::now().checked_sub(SignedDuration::from_secs(90))?,
        )?;
        assert!(live.bind(factory).is_err());
        Ok(())
    }

    #[test]
    fn reclaim_with_the_same_worker_cannot_reattach_the_original_turn() -> ResultOf<()> {
        let start = Timestamp::now().checked_sub(SignedDuration::from_secs(5))?;
        let live = Live::admit_at("goal-test", start)?;
        let f = &live.owner.fixture;
        let input = f.input();
        let claim = live.bind(factory)?;
        let pending = claim
            .step_pending(&live.session, &live.turn, &input, &f.plan)
            .map_err(|_| "admitted round")?;
        let reopened = JobStore::new(live._dir.path());
        let retry = reopened.reclaim(
            &live.token.work_id,
            start.checked_add(SignedDuration::from_secs(1))?,
            live.owner.grant.scope.submitter().clone(),
        )?;
        let replacement = reopened.claim(
            &live.token.work_id,
            &ClaimRequest {
                worker_id: "fixture-worker".into(),
                lease_ttl: SignedDuration::from_secs(60),
                now: retry.retry_scheduled_for.ok_or("no retry")?,
            },
        )?;
        assert!(replacement.token.epoch > live.token.epoch);
        let row = reopened.get(&live.token.work_id)?;
        assert!(row.admits_endpoint_attempt(
            2,
            replacement.token.epoch,
            replacement.token.endpoint_commitment(),
            Timestamp::now(),
        ));
        assert!(
            pending
                .readback(&live.session, &live.turn, &input, &f.plan)
                .is_err()
        );
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        assert!(live.bind(factory).is_err());
        assert!(
            NativeTurnClaim::bind(&live.owner, &reopened, &replacement.token, Some(factory))
                .is_err()
        );
        assert_eq!(
            reopened.get(&live.token.work_id)?.lease,
            Some(replacement.lease)
        );
        Ok(())
    }
}
