//! External consumer of the same claim host used by the embedded CLI.
#![cfg(feature = "native-work-advice")]
#![forbid(unsafe_code)]

use harw_cli::native_work_claim::{
    ClaimStatus, NativeWorkAdvice, NativeWorkClaim, NativeWorkFence, WorkRefusal,
};
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{
    Availability, Capability, Component, ModelAbi, ModelIr, ModelPack, ModelSchema, PackSchema,
    Requirement, Storage, Weights, WorkGuard,
};
use harw_cli::native_work_claim::{LinkedWorkProduct, WorkBuild, WORK_INTERFACE_V1};
use harw_native_model_bridge::registry::PackId;
use harw_cli::{CompiledWorkFactory, ErasedWorkEngine, HomeChoice};
use harw_native_model::{Cancellation, Engine, Error, PackagePin, VerifiedPackage};
use harw_plan::goal::{Goal, GoalId, GoalReport, GoalStatus, evaluate_goal_with_evidence};
use harw_plan::testing::{base_node, base_plan};
use harw_plan::{Criterion, Plan, PlanNodeStatus, VerificationStep};
use harw_plan_bridge::native_work_state::{NativeWorkState, exact_work_source_receipt};
use harw_plan_bridge::work_driver::{
    BudgetUsageSnapshot, VerificationState, WorkDriveInput, WorkDriveLimits,
};
use harw_types::ContentDigest;
use time::OffsetDateTime;

struct Synthetic(NativeWorkAdvice);

impl Engine for Synthetic {
    type Request = NativeWorkState;
    type Response = NativeWorkAdvice;

    fn infer(&self, state: NativeWorkState, cancel: &Cancellation) -> Result<NativeWorkAdvice, Error> {
        assert!(!cancel.requested());
        assert_eq!(state.present, [true, false, false, false, false, false]);
        Ok(self.0)
    }
}

fn factory(package: VerifiedPackage<'static>) -> Result<ErasedWorkEngine, Error> {
    with_advice(package, NativeWorkAdvice::ReviewCompletion)
}

fn with_advice(
    package: VerifiedPackage<'static>,
    advice: NativeWorkAdvice,
) -> Result<ErasedWorkEngine, Error> {
    if package.interface() != WORK_INTERFACE_V1 || package.weights() != b"synthetic constant"
        || package.pin().weights != ContentDigest::of(package.weights())
        || package.pin().interface != ContentDigest::of(package.interface())
    {
        return Err(Error::PackageMismatch);
    }
    Ok(ErasedWorkEngine::new(Synthetic(advice)))
}

fn artifact_id() -> ArtifactDigest {
    ArtifactDigest::of(b"fixture agent release")
}

fn release_for(owner: ArtifactDigest, guard: WorkGuard) -> (ModelIr, ModelPack) {
    let weights = b"synthetic constant";
    let implementation = ArtifactDigest::of(b"fixture implementation");
    let pack = ModelPack {
        schema: PackSchema::V1,
        product: harw_agent_dsl::ids::DefinitionId::parse("fixture.model.advice@1").unwrap(),
        version: serde_json::from_str(r#""1.2.3""#).unwrap(),
        target: "fixture-target".into(),
        components: vec![Component {
            capability: Capability::WorkAdvice,
            abi: ModelAbi::WorkStateV1,
            interface: ArtifactDigest::of(WORK_INTERFACE_V1),
            implementation,
        }],
        weights: Some(Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(weights) }),
    };
    let ir = ModelIr {
        schema: ModelSchema::V1,
        owner,
        pack: pack.digest().unwrap(),
        work_advice: Requirement::Required,
        work_guard: guard,
        memory_review: Requirement::Forbidden,
        context_review: Requirement::Forbidden,
        weights: Requirement::Required,
    };
    (ir, pack)
}

fn product_with(
    load: CompiledWorkFactory,
    availability: fn(PackId) -> Availability,
    guard: WorkGuard,
) -> LinkedWorkProduct {
    let (ir, pack) = release_for(artifact_id(), guard);
    let weights = b"synthetic constant";
    WorkBuild {
        release: ir.digest().unwrap(),
        target: "fixture-target",
        implementation: ArtifactDigest::of(b"fixture implementation"),
        factory: load,
        availability,
    }.compile(&ir, &pack, Storage::Embedded, weights).unwrap()
}

fn product(load: CompiledWorkFactory) -> LinkedWorkProduct {
    product_with(load, |_| Availability::Available, WorkGuard::HostedTurnV1)
}

fn diagnostic(load: CompiledWorkFactory) -> LinkedWorkProduct {
    product_with(load, |_| Availability::Available, WorkGuard::LiveClaimV1)
}

#[test]
fn passive_link_preserves_release_descriptor_without_probing_or_loading() {
    use harw_agent_compiler::model_pack::{CompiledComponent, LinkError};
    let (ir, mut pack) = release_for(artifact_id(), WorkGuard::HostedTurnV1);
    let build = WorkBuild {
        release: ir.digest().unwrap(),
        target: "fixture-target",
        implementation: ArtifactDigest::of(b"fixture implementation"),
        factory: |_| panic!("discovery must not construct an engine"),
        availability: |_| panic!("discovery must not probe a host"),
    };
    let weights = b"synthetic constant";
    let storage = Storage::Embedded;
    let entries = [CompiledComponent {
        abi: ModelAbi::WorkStateV1,
        interface: WORK_INTERFACE_V1,
        implementation: build.implementation,
        factory: build.factory,
    }];
    let compiled = ir.compile(
        build.release, &pack, build.target, &entries, Some((storage, weights)),
    ).unwrap();
    let linked = compiled.link();
    let descriptor = (pack.components[0], pack.weights);
    assert_eq!(linked.descriptor(Capability::MemoryReview), None);
    assert!(build.compile(&ir, &pack, storage, weights).is_ok());
    assert_eq!(build.compile(&ir, &pack, storage, b"other").err(), Some(LinkError::Weights));
    assert_eq!(build.compile(&ir, &pack, Storage::External, weights).err(), Some(LinkError::Weights));
    let other = WorkBuild { implementation: ArtifactDigest::of(b"replacement"), ..build };
    assert_eq!(other.compile(&ir, &pack, storage, weights).err(), Some(LinkError::Implementation));
    let changed = WorkBuild { release: ArtifactDigest::of(b"other release"), ..build };
    assert_eq!(changed.compile(&ir, &pack, storage, weights).err(), Some(LinkError::Contract));

    pack.components[0].interface = ArtifactDigest::of(b"other interface");
    let repinned = ModelIr { pack: pack.digest().unwrap(), ..ir };
    let other = WorkBuild { release: repinned.digest().unwrap(), ..build };
    assert_eq!(other.compile(&repinned, &pack, storage, weights).err(), Some(LinkError::Interface));
    pack.weights = None;
    assert_eq!(linked.descriptor(Capability::WorkAdvice), Some(descriptor));
    assert_eq!(build.compile(&ir, &pack, storage, weights).err(), Some(LinkError::Manifest));
}

struct Fixture {
    submitted: OffsetDateTime,
    goal: Goal,
    plan: Plan,
    report: GoalReport,
    verification: VerificationState,
}

impl Fixture {
    fn new() -> Self {
        let now = OffsetDateTime::UNIX_EPOCH;
        let mut plan = base_plan();
        let mut node = base_node("fixture");
        plan.created_at = now;
        plan.updated_at = now;
        node.created_at = now;
        node.updated_at = now;
        let criterion = Criterion {
            description: "Synthetic artifact".into(),
            verification: vec![VerificationStep::Artifact { path: "src/fixture.rs".into() }],
        };
        node.status = PlanNodeStatus::Ready;
        node.acceptance_criteria.push(criterion.clone());
        plan.nodes.push(node);
        let mut goal = Goal::draft(GoalId::new("goal-test"), plan.goal_statement.clone(), None);
        goal.created_at = now;
        goal.updated_at = now;
        goal.revision = 1;
        goal.status = GoalStatus::Active;
        goal.plan_id = Some(plan.id.clone());
        goal.plan_revision = Some(plan.revision);
        goal.acceptance_criteria.push(criterion);
        plan.goal_id = Some(goal.id.as_str().to_owned());
        let report = evaluate_goal_with_evidence(&goal, Some(&plan));
        Self { submitted: now, goal, plan, report, verification: VerificationState::NotRun }
    }

    fn input(&self) -> WorkDriveInput<'_> {
        let now = self.submitted;
        let spec = harw_ops::work_driver::WorkDriverCaller::uia_default_spec();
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
            limits: WorkDriveLimits {
                max_iterations: spec.max_iterations,
                max_attempts_per_worker: spec.max_attempts_per_worker,
                max_parallel_workers: spec.max_parallel_workers as usize,
                stall_iterations: spec.stall_iterations,
                ..WorkDriveLimits::default()
            },
            verification: &self.verification,
            judge: None,
            worker_role: None,
            effective_parallel: None,
            now,
        }
    }

    fn fence(&self, lease: &[u8]) -> Result<(ArtifactDigest, NativeWorkFence), &'static str> {
        Ok((artifact_id(), NativeWorkFence {
            scope: ContentDigest::of(b"fixture owner"),
            lease: ContentDigest::of(lease),
            source: exact_work_source_receipt(&self.input(), &self.plan).map_err(|_| "source")?,
        }))
    }
}

#[test]
fn linked_entry_and_separate_claims_use_the_same_factory_type() -> Result<(), &'static str> {
    let _: fn(&'static [u8], HomeChoice, CompiledWorkFactory) -> std::process::ExitCode =
        harw_cli::run_with_embedded_uia_and_work_model;
    let f = Fixture::new();
    let input = f.input();
    let a = NativeWorkClaim::new(diagnostic(factory));
    let b = NativeWorkClaim::new(diagnostic(factory));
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
    let claim = NativeWorkClaim::new(diagnostic(|_| unreachable!("denied factory")));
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
    let claim = NativeWorkClaim::new(diagnostic(factory));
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
        replaced: AtomicBool,
        fixture: Fixture,
    }

    impl TurnOwner for Owner {
        fn artifact(&self) -> Option<ArtifactDigest> {
            if self.replaced.load(Ordering::Acquire) {
                Some(ArtifactDigest::of(b"other consumer"))
            } else {
                Some(artifact_id())
            }
        }

        fn take_advice(&self, _: &JobStore) -> bool {
            true
        }

        fn admits_session(&self, _: &AgentSession) -> bool {
            true
        }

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
        jobs: Arc<JobStore>,
        token: LeaseToken,
        issued: harw_session_store::job_store::IssuedWorkerClaim,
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
            Self::with_budget(
                stored_goal, now, Budget::unbounded(), WorkDriverCaller::uia_default_spec(),
                (0, SignedDuration::ZERO),
            )
        }

        fn with_budget(
            stored_goal: &str, now: Timestamp, budget: Budget, spec: harw_agent_dsl::ir_v2::WorkDriverSpec,
            usage: (u64, SignedDuration),
        ) -> ResultOf<Self> {
            let dir = tempfile::tempdir()?;
            let jobs = Arc::new(JobStore::new(dir.path()));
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
            fixture.submitted = OffsetDateTime::from_unix_timestamp_nanos(now.as_nanosecond())?;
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
                spec,
                frozen_scope: None,
                tenant: Some(tenant),
            };
            let work_id = WorkId::new();
            let mut job = Job::new(
                work_id.clone(),
                JobKind::Custom(WORK_DRIVER_JOB_KIND.into()),
                budget,
                RetryPolicy {
                    max_attempts: 2,
                    base_delay: SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            );
            job.usage.tokens = usage.0;
            job.usage.wall = usage.1;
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
            let ready=jobs.get(&work_id)?;
            let issued = jobs
                .claim_worker_exact_issued(
                    &ready,
                    &ClaimRequest {
                        worker_id: "fixture-worker".into(),
                        lease_ttl: SignedDuration::from_secs(60),
                        now,
                    },
                    ||true,
                )
                .map_err(|_| "claim")?;
            let token = issued.claim_for(&jobs).ok_or("claim provenance")?.token.clone();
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
                replaced: AtomicBool::new(false),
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
            NativeTurnClaim::bind(&self.owner, &self.jobs, &self.token, Some(product(load)))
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
    fn declared_token_and_wall_caps_match_the_admitted_round() -> ResultOf<()> {
        let mut spec = WorkDriverCaller::uia_default_spec();
        spec.token_budget = Some(5_000);
        spec.wall_budget_secs = Some(600);
        let mut budget = Budget::unbounded();
        budget.max_tokens = spec.token_budget;
        budget.max_wall = Some(SignedDuration::from_secs(600));
        let live = Live::with_budget(
            "goal-test", Timestamp::now(), budget, spec, (7, SignedDuration::from_nanos(1)),
        )?;
        let f = &live.owner.fixture;
        let mut input = f.input();
        input.limits.token_budget = 5_000;
        input.limits.wall_budget = time::Duration::seconds(600);
        input.usage.tokens_used = 7;
        input.now += time::Duration::nanoseconds(1);
        let claim = live.bind(factory)?;
        let (decision, _hint) = claim.step(&live.session, &live.turn, &input, &f.plan)
            .map_err(|_| "admitted explicit budgets refused")?;
        assert_eq!(decision, WorkDriver::decide_with_plan(&input, &f.plan));
        Ok(())
    }

    #[test]
    fn stored_budget_or_round_limit_substitution_never_reaches_factory() -> ResultOf<()> {
        for field in [
            "row_tokens", "row_wall", "tokens", "wall", "iterations", "attempts", "parallel",
            "stall", "respawn", "usage", "elapsed", "clock", "iteration", "worker",
            "hidden_token", "hidden_nanosecond",
        ] {
            let mut budget = Budget::unbounded();
            if field == "row_tokens" { budget.max_tokens = Some(2_000_000); }
            if field == "row_wall" { budget.max_wall = Some(SignedDuration::from_secs(14_400)); }
            let live = Live::with_budget(
                "goal-test", Timestamp::now(), budget, WorkDriverCaller::uia_default_spec(),
                (
                    u64::from(field == "hidden_token"),
                    SignedDuration::from_nanos(i64::from(field == "hidden_nanosecond")),
                ),
            )?;
            let f = &live.owner.fixture;
            let mut input = f.input();
            match field {
                "row_tokens" | "row_wall" | "hidden_token" | "hidden_nanosecond" => {}
                "tokens" => input.limits.token_budget += 1,
                "wall" => input.limits.wall_budget += time::Duration::seconds(1),
                "iterations" => input.limits.max_iterations += 1,
                "attempts" => input.limits.max_attempts_per_worker += 1,
                "parallel" => input.limits.max_parallel_workers += 1,
                "stall" => input.limits.stall_iterations += 1,
                "respawn" => input.limits.respawn_context_tokens += 1,
                "usage" => input.usage.tokens_used = input.limits.token_budget,
                "elapsed" => input.now += input.limits.wall_budget,
                "clock" => input.usage.started_at += time::Duration::seconds(1),
                "iteration" => input.iteration = input.limits.max_iterations,
                "worker" => input.worker_role = Some("unrelated-worker"),
                _ => unreachable!(),
            }
            let claim = live.bind(|_| panic!("resource substitution reached factory"))?;
            assert!(claim.step(&live.session, &live.turn, &input, &f.plan).is_err(), "{field}");
            assert_eq!(claim.status(), ClaimStatus::Stopped);
        }
        Ok(())
    }

    #[test]
    fn shifted_accounting_origin_or_future_round_cannot_reach_activation() -> ResultOf<()> {
        for field in ["reset", "preclaim", "future", "stall"] {
            let start = Timestamp::now().checked_sub(SignedDuration::from_secs(2))?;
            let live = Live::admit_at("goal-test", start)?;
            let f = &live.owner.fixture;
            let mut input = f.input();
            match field {
                "reset" => {
                    // Same elapsed duration, wrong durable start.
                    input.usage.started_at += time::Duration::SECOND;
                    input.now += time::Duration::SECOND;
                }
                "preclaim" => {
                    input.usage.started_at -= time::Duration::nanoseconds(1);
                    input.now -= time::Duration::nanoseconds(1);
                }
                "future" => input.now += time::Duration::minutes(10),
                "stall" => input.usage.iterations_without_progress = input.limits.stall_iterations,
                _ => unreachable!(),
            }
            let claim = live.bind(|_| panic!("stale accounting reached factory"))?;
            assert!(claim.step(&live.session, &live.turn, &input, &f.plan).is_err(), "{field}");
            assert_eq!(claim.status(), ClaimStatus::Stopped);
        }
        Ok(())
    }

    #[test]
    fn unspent_zero_tool_ceiling_and_in_flight_tokens_allow_model_only_review() -> ResultOf<()> {
        let mut budget = Budget::unbounded();
        budget.max_tool_calls = Some(0);
        let live = Live::with_budget(
            "goal-test", Timestamp::now(), budget, WorkDriverCaller::uia_default_spec(),
            (2, SignedDuration::ZERO),
        )?;
        let f = &live.owner.fixture;
        let mut input = f.input();
        input.usage.tokens_used = 3;
        let before = live.jobs.get(&live.token.work_id)?;
        let claim = live.bind(factory)?;
        let (decision, _) = claim.step(&live.session, &live.turn, &input, &f.plan)
            .map_err(|_| "unexpected tool demand")?;
        assert_eq!(decision, WorkDriver::decide_with_plan(&input, &f.plan));
        assert_eq!(live.jobs.get(&live.token.work_id)?, before);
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
    fn diagnostic_factory_cannot_take_a_hosted_turn_grant() -> ResultOf<()> {
        let live = Live::new()?;
        let diagnostic = diagnostic(|_| panic!("diagnostic activation is not turn-bound"));
        assert!(matches!(
            NativeTurnClaim::bind(&live.owner, &live.jobs, &live.token, Some(diagnostic)),
            Err(WorkRefusal::Denied)
        ));
        assert!(live.bind(factory).is_ok());
        Ok(())
    }

    #[test]
    fn compiled_host_cannot_ignore_restarted_control() -> ResultOf<()> {
        use harw_cli::native_work_claim::{
            CompiledWorkInput, EmbeddedWorkRound, run_compiled_work_product_with_signal_graph,
        };
        use harw_session_driver::{CoreDriverConfig, CoreTurnDriver};
        // Keep the process-global named home private to this entry invocation.
        const CHILD: &str = "HARW_WORK_RESTART_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir()?;
            let child = std::process::Command::new(std::env::current_exe()?)
                .args(["--nocapture", "--exact", "turn::compiled_host_cannot_ignore_restarted_control"])
                .env(CHILD, "1")
                .env("HOME", dir.path())
                .env("HARW_HOME", dir.path())
                .output()?;
            assert!(child.status.success(), "{child:?}");
            assert!(String::from_utf8_lossy(&child.stdout).contains("checked restarted control"));
            return Ok(());
        }
        static REACHED: AtomicBool = AtomicBool::new(false);
        let mut agent =
            harw_registry_defaults::embedded_agents::builtin_agent_irs(OffsetDateTime::UNIX_EPOCH)?
                .remove("explorer").ok_or("builtin agent")?;
        agent.role = harw_agent_dsl::roles::AgentRoleId::UserInterface;
        agent.launch_contract = None;
        let artifact = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id: agent.id.to_string(),
            name: "work-round-fixture".into(),
            ir: serde_json::to_value(agent.with_snapshot())?,
            files: vec![],
            children: vec![],
        }).build()?;
        let (ir, pack) = release_for(artifact.digest(), WorkGuard::HostedTurnV1);
        let release = ir.digest()?;
        let ir_bytes: &'static [u8] = serde_json::to_vec(&ir)?.leak();
        let pack_bytes: &'static [u8] = serde_json::to_vec(&pack)?.leak();
        let make_input = || CompiledWorkInput {
            release,
            target: "fixture-target",
            ir: ir_bytes,
            pack: pack_bytes,
            source: b"fixture implementation",
            weights: b"synthetic constant",
            factory: |_| panic!("a restarted driver has no authority to load"),
            availability: |_| panic!("a restarted driver has no admission"),
            host: |_, review| {
                let live = Live::new().unwrap();
                let driver = CoreTurnDriver::new(CoreDriverConfig::new(live._dir.path().to_owned()))
                    .unwrap();
                let fixture = &live.owner.fixture;
                let result = review(EmbeddedWorkRound {
                    driver: &driver,
                    session: &live.session,
                    handle: &live.turn,
                    jobs: &live.jobs,
                    claim: &live.issued,
                    input: &fixture.input(),
                    plan: &fixture.plan,
                });
                assert!(matches!(result, Err(WorkRefusal::Denied)));
                REACHED.store(true, Ordering::Release);
                std::process::ExitCode::SUCCESS
            },
        };
        let input = make_input();
        let assembled = harw_agent_compiler::model_pack::assemble_hosted_product(
            input.release, artifact.digest(), input.target, input.ir, input.pack, input.source, input.weights,
        )?;
        let graph: &'static [u8] = assembled.default_signal_graph_bytes()?.leak();
        let pin = ArtifactDigest::of(graph);
        let artifact_bytes: &'static [u8] = artifact.to_bytes().leak();
        let refused = run_compiled_work_product_with_signal_graph(
            artifact_bytes, HomeChoice::Named("work-round-fixture"), make_input(), pin, b"{}",
        );
        assert_eq!(refused, std::process::ExitCode::from(2));
        assert!(!REACHED.load(Ordering::Acquire));
        let code = run_compiled_work_product_with_signal_graph(
            artifact_bytes, HomeChoice::Named("work-round-fixture"), input, pin, graph,
        );
        assert!(REACHED.load(Ordering::Acquire));
        assert_eq!(code, std::process::ExitCode::from(2));
        println!("checked restarted control");
        Ok(())
    }

    #[test]
    fn missing_owner_or_different_lease_cannot_bind() -> ResultOf<()> {
        let live = Live::new()?;
        let mut other = live.token.clone();
        other.epoch += 1;
        let bind = |token| NativeTurnClaim::bind(&live.owner, &live.jobs, token, Some(product(factory)));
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
    fn release_substitution_refuses_bind_and_late_readback() -> ResultOf<()> {
        let live = Live::new()?;
        live.owner.replaced.store(true, Ordering::Release);
        assert!(live.bind(factory).is_err());
        live.owner.replaced.store(false, Ordering::Release);
        let f = &live.owner.fixture;
        let input = f.input();
        let claim = live.bind(factory)?;
        let pending = claim.step_pending(&live.session, &live.turn, &input, &f.plan)
            .map_err(|_| "admitted round")?;
        live.owner.replaced.store(true, Ordering::Release);
        assert_eq!(
            pending.readback(&live.session, &live.turn, &input, &f.plan),
            Err(WorkRefusal::Stale)
        );
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        Ok(())
    }

    #[test]
    fn pending_advice_expires_when_the_registered_surface_rotates() -> ResultOf<()> {
        let mut live = Live::new()?;
        let claim = NativeTurnClaim::bind(&live.owner, &live.jobs, &live.token, Some(product(factory)))
            .map_err(|_| "bind")?;
        let f = &live.owner.fixture;
        let input = f.input();
        let pending = claim.step_pending(&live.session, &live.turn, &input, &f.plan)
            .map_err(|_| "admitted round")?;
        // Same lease, source and tool names, but a different schema visit.
        live.session.set_progressive_tool_metadata(true);
        live.session.set_progressive_tool_metadata(false);
        assert_eq!(
            pending.readback(&live.session, &live.turn, &input, &f.plan),
            Err(WorkRefusal::Stale)
        );
        assert_eq!(claim.status(), ClaimStatus::Stopped);
        Ok(())
    }

    #[test]
    fn no_advice_variant_can_replace_a_deterministic_decision() -> ResultOf<()> {
        use NativeWorkAdvice::*;
        let cases: [(NativeWorkAdvice, CompiledWorkFactory); 10] = [
            (Abstain, |s| with_advice(s, Abstain)),
            (ReviewDelegate, |s| with_advice(s, ReviewDelegate)),
            (ReviewContinue, |s| with_advice(s, ReviewContinue)),
            (ReviewRespawn, |s| with_advice(s, ReviewRespawn)),
            (ReviewVerification, |s| with_advice(s, ReviewVerification)),
            (ReviewJudge, |s| with_advice(s, ReviewJudge)),
            (ReviewCompletion, |s| with_advice(s, ReviewCompletion)),
            (ReviewEscalation, |s| with_advice(s, ReviewEscalation)),
            (ReviewGiveUp, |s| with_advice(s, ReviewGiveUp)),
            (WaitOrTerminal, |s| with_advice(s, WaitOrTerminal)),
        ];
        for (advice, load) in cases {
            let live = Live::new()?;
            let f = &live.owner.fixture;
            let input = f.input();
            let expected = WorkDriver::decide_with_plan(&input, &f.plan);
            let before = live.jobs.get(&live.token.work_id)?;
            let claim = live.bind(load)?;
            assert_eq!(
                claim.step(&live.session, &live.turn, &input, &f.plan),
                Ok((expected, Some(advice)))
            );
            assert_eq!(live.jobs.get(&live.token.work_id)?, before);
            assert_eq!(f.goal.status, GoalStatus::Active);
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
            NativeTurnClaim::bind(&live.owner, &reopened, &replacement.token, Some(product(factory)))
                .is_err()
        );
        assert_eq!(
            reopened.get(&live.token.work_id)?.lease,
            Some(replacement.lease)
        );
        Ok(())
    }
}

#[test]
fn substituted_package_scope_or_unavailable_product_never_publishes() -> Result<(), &'static str> {
    use harw_native_model_bridge::registry::{FeatureAbi, Registry, RegistryError};
    let f = Fixture::new();
    let fence = f.fence(b"fixture lease")?;
    let refused: CompiledWorkFactory = |_| unreachable!("unavailable product");
    let id = PackId(ContentDigest::of(b"fixture pack"));
    let pin = PackagePin {
        interface: ContentDigest::of(WORK_INTERFACE_V1),
        weights: ContentDigest::of(b"synthetic constant"),
    };
    let registry = || {
        let mut registry = Registry::default();
        registry.register(id, FeatureAbi::WorkStateV1, WORK_INTERFACE_V1, refused).unwrap();
        registry
    };
    assert!(matches!(
        registry().bind_work(id, pin, b"changed"),
        Err(RegistryError::InvalidPin)
    ));
    let activation = registry().bind_work(id, pin, b"synthetic constant").unwrap();
    assert!(matches!(
        activation.activate("00".repeat(32).parse().unwrap(), || Ok(())),
        Err(Error::ScopeMismatch)
    ));
    for (linked, expected) in [
        (diagnostic(|_| Err(Error::PackageMismatch)), Error::PackageMismatch),
        (diagnostic(|_| Err(Error::NotRunning)), Error::NotRunning),
        (product_with(refused, |_| Availability::Disabled, WorkGuard::LiveClaimV1), Error::Disabled),
        (product_with(refused, |_| Availability::NotInstalled, WorkGuard::LiveClaimV1), Error::NotInstalled),
        (product_with(refused, |_| Availability::Unavailable, WorkGuard::LiveClaimV1), Error::Unavailable),
        (product_with(refused, |_| Availability::Unknown, WorkGuard::LiveClaimV1), Error::UnknownAvailability),
    ] {
        let claim = NativeWorkClaim::new(linked);
        assert_eq!(
            claim.review(&f.input(), &f.plan, || Ok(fence)),
            Err(WorkRefusal::Model(expected))
        );
        assert_eq!(claim.status(), ClaimStatus::Stopped);
    }
    Ok(())
}

#[test]
fn availability_revoked_during_load_retires_the_claim() -> Result<(), &'static str> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ACTIVE: AtomicBool = AtomicBool::new(true);
    let linked = product_with(
        |package| {
            let engine = factory(package)?;
            ACTIVE.store(false, Ordering::Release);
            Ok(engine)
        },
        |_| {
            if ACTIVE.load(Ordering::Acquire) {
                Availability::Available
            } else {
                Availability::Disabled
            }
        },
        WorkGuard::LiveClaimV1,
    );
    let f = Fixture::new();
    let fence = f.fence(b"fixture lease")?;
    let claim = NativeWorkClaim::new(linked);
    assert_eq!(
        claim.review(&f.input(), &f.plan, || Ok(fence)),
        Err(WorkRefusal::Model(Error::Disabled))
    );
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    Ok(())
}

#[test]
fn diagnostic_review_cannot_downgrade_turn_or_substitute_artifact() -> Result<(), &'static str> {
    let f = Fixture::new();
    let fence = f.fence(b"fixture lease")?;
    let turn = NativeWorkClaim::new(product(|_| unreachable!("turn required")));
    assert_eq!(
        turn.review(&f.input(), &f.plan, || Ok(fence)),
        Err(WorkRefusal::Denied)
    );
    let claim = NativeWorkClaim::new(diagnostic(|_| unreachable!("wrong consumer")));
    assert_eq!(
        claim.review(&f.input(), &f.plan, || Ok((ArtifactDigest::of(b"other"), fence.1))),
        Err(WorkRefusal::Denied)
    );
    Ok(())
}

#[test]
fn compiled_entry_rejects_invalid_artifact_before_host() {
    use harw_cli::native_work_claim::{CompiledWorkInput, run_compiled_work_product};
    let input = CompiledWorkInput {
        release: artifact_id(),
        target: "fixture-target",
        ir: b"{}",
        pack: b"{}",
        source: b"fixture",
        weights: b"synthetic constant",
        factory: |_| panic!("must not load"),
        availability: |_| panic!("must not probe"),
        host: |_, _| panic!("must not start"),
    };
    let code = run_compiled_work_product(b"invalid", HomeChoice::Named("invalid"), input);
    assert_eq!(code, std::process::ExitCode::from(2));
}

#[test]
fn revoked_fence_after_hash_never_enters_constructor() -> Result<(), &'static str> {
    let f = Fixture::new();
    let live = f.fence(b"lease")?;
    let replaced = f.fence(b"replacement")?;
    let mut reads = 0;
    let claim = NativeWorkClaim::new(diagnostic(|_| panic!("no active lease")));
    let result = claim.review(&f.input(), &f.plan, || {
        reads += 1;
        Ok(if reads == 1 { live } else { replaced })
    });
    assert_eq!(result, Err(WorkRefusal::Stale));
    assert_eq!(reads, 2);
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    Ok(())
}

#[test]
fn revoked_constructor_drops_engine_before_publication() -> Result<(), &'static str> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    struct NeverRun;
    impl Drop for NeverRun {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Engine for NeverRun {
        type Request = NativeWorkState;
        type Response = NativeWorkAdvice;
        fn infer(&self, _: NativeWorkState, _: &Cancellation) -> Result<NativeWorkAdvice, Error> {
            panic!("revoked engine must never run")
        }
    }
    let f = Fixture::new();
    let live = f.fence(b"lease")?;
    let claim = NativeWorkClaim::new(diagnostic(|package| {
        assert_eq!(package.weights(), b"synthetic constant");
        assert_eq!(package.interface(), WORK_INTERFACE_V1);
        Ok(ErasedWorkEngine::new(NeverRun))
    }));
    let mut reads = 0;
    let result = claim.review(&f.input(), &f.plan, || {
        reads += 1;
        if reads == 3 { Err(WorkRefusal::Denied) } else { Ok(live) }
    });
    assert_eq!(result, Err(WorkRefusal::Denied));
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
    assert_eq!(claim.status(), ClaimStatus::Stopped);
    Ok(())
}
