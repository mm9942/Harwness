use super::*;
use harw_plan_bridge::native_work_state::NativeWorkFence;
use harw_plan_bridge::work_driver::WorkDriver;

fn pinned(f: &Fixture) -> NativeWorkFence {
    NativeWorkFence {
        scope: scope(),
        lease: lease(),
        source: exact_work_source_receipt(&f.input(), &f.plan).unwrap(),
    }
}

#[test]
fn work_advice_honors_external_stop_before_engine_and_planning() {
    use std::sync::atomic::AtomicBool;
    struct Probe(Arc<AtomicBool>);
    impl Engine for Probe {
        type Request = NativeWorkState;
        type Response = NativeWorkAdvice;
        fn infer(&self, _: NativeWorkState, cancel: &Cancellation)
            -> Result<NativeWorkAdvice, ModelError>
        {
            assert!(!cancel.requested());
            self.0.store(true, Ordering::Release);
            assert!(cancel.requested());
            // A successful-looking output is still refused.
            Ok(NativeWorkAdvice::ReviewCompletion)
        }
    }
    let f = Fixture::new();
    let pin = pinned(&f);
    let cancel = Arc::new(AtomicBool::new(false));
    let native = NativeModel::default();
    let interface = b"fixture work ABI";
    let weights = b"fixture work weights";
    native.start(PackagePin {
        interface: ContentDigest::of(interface), weights: ContentDigest::of(weights),
    }, interface, weights, scope(), |_| Ok(Probe(cancel.clone()))).unwrap();
    let claimed = ClaimedWorkModel::start(
        &f.input(), &f.plan, || Ok(pin), |_| Ok(native),
    ).unwrap();
    let cancelled = cancel.clone();
    let stop = move || cancelled.load(Ordering::Acquire);
    assert_eq!(claimed.decide_round_with_history_cancellable(
        &f.input(), &f.plan, &[], || Ok(pin), stop,
    ), Err(WorkRefusal::Model(ModelError::Cancelled)));
    // No deterministic decision or advisory hint escapes the cancelled round.
    let stop = || true;
    assert_eq!(claimed.decide_round_with_history_cancellable(
        &f.input(), &f.plan, &[], || Ok(pin), stop,
    ), Err(WorkRefusal::Model(ModelError::Cancelled)));
}

#[test]
fn legacy_claim_cannot_skip_command_criteria_or_invariants() {
    let mut invariant = Fixture::new();
    invariant.goal.invariants.push(harw_plan::goal::Invariant {
        id: "invariant".into(),
        statement: "synthetic invariant".into(),
        verification: vec![VerificationStep::Command { cmd: "guard".into(), expect_exit: 0 }],
    });
    invariant.report = evaluate_goal_with_evidence(&invariant.goal, Some(&invariant.plan));
    for f in [command_fixture(), invariant] {
        let pin = pinned(&f);
        let calls = Arc::new(AtomicUsize::default());
        let engine = ClaimedWorkModel::start(
            &f.input(), &f.plan, || Ok(pin), |_| Ok(model(calls.clone())),
        ).unwrap();
        let missing = WorkRefusal::Projection(NativeWorkProjectionError::Inconsistent);
        assert_eq!(engine.advise(&f.input(), &f.plan, || Ok(pin)), Err(missing));
        assert_eq!(engine.decide_round(&f.input(), &f.plan, || Ok(pin)), Err(missing));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn command_round_reconciles_the_actual_hint_before_the_last_read() {
    use crate::registry::{FeatureAbi, PackId, Registry, RegistryError};
    use HistoricalCheck::{Conflicting, Met, Unknown, Violated};
    use std::sync::LazyLock;

    // The test factory has the real noncapturing signature. The journal
    // and owner context remain outside both constructor and engine.
    static CALLS: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);
    const INTERFACE: &[u8] = b"synthetic work state ABI";
    const WEIGHTS: &[u8] = b"synthetic fixture only";
    let factory: CompiledWorkFactory = |package| {
        assert_eq!(package.interface(), INTERFACE);
        assert_eq!(package.weights(), WEIGHTS);
        Ok(ErasedWorkEngine::new(FixtureEngine(Arc::clone(&CALLS))))
    };
    let pack = PackId(ContentDigest::of(b"synthetic pinned release"));
    let package = PackagePin {
        interface: ContentDigest::of(INTERFACE),
        weights: ContentDigest::of(WEIGHTS),
    };
    let register = || {
        let mut registry = Registry::default();
        registry.register(pack, FeatureAbi::WorkStateV1, INTERFACE, factory).unwrap();
        registry
    };
    assert!(matches!(
        register().bind_work(pack, package, b"substituted"),
        Err(RegistryError::InvalidPin)
    ));
    assert!(matches!(
        register().bind_work(PackId(ContentDigest::of(b"other")), package, WEIGHTS),
        Err(RegistryError::Unregistered)
    ));
    let activation = register().bind_work(pack, package, WEIGHTS).unwrap();
    let mut f = command_fixture();
    let pin = pinned(&f);
    let calls = Arc::clone(&CALLS);
    let engine = ClaimedWorkModel::start_checked(
        &f.input(), &f.plan, || Ok(pin), |scope, live| {
            activation.activate(scope, || live().map_err(|_| ModelError::Cancelled))
                .map_err(WorkRefusal::Model)
        },
    ).unwrap();
    let expected = WorkDriver::decide_with_plan(&f.input(), &f.plan);
    assert_eq!(
        engine.decide_round_with_history(&f.input(), &f.plan, &[Conflicting], || Ok(pin)),
        Err(WorkRefusal::Denied)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    for check in [Unknown, Violated, Met] {
        assert_eq!(
            engine.decide_round_with_history(&f.input(), &f.plan, &[check], || Ok(pin)),
            Ok((expected.clone(), NativeWorkAdvice::Abstain))
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    f.verification = VerificationState::Passed;
    f.goal.evidence.push(harw_plan::EvidenceRef {
        kind: harw_plan::EvidenceKind::VerifiedCommand,
        locator: harw_plan::goal::command_receipt_locator("fixture", 7),
        attached_at: OffsetDateTime::UNIX_EPOCH,
        actor: "runtime:work-driver".into(),
        digest: Some(ContentDigest::of(b"synthetic")),
    });
    f.report = evaluate_goal_with_evidence(&f.goal, Some(&f.plan));
    let pin = pinned(&f);
    for check in [Unknown, Violated, Conflicting] {
        assert_eq!(
            engine.decide_round_with_history(&f.input(), &f.plan, &[check], || Ok(pin)),
            Err(WorkRefusal::Denied)
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        engine.decide_round_with_history(&f.input(), &f.plan, &[Met], || Ok(pin)),
        Ok((WorkDriver::decide_with_plan(&f.input(), &f.plan), NativeWorkAdvice::ReviewCompletion))
    );
    let mut reads = 0;
    let stale = engine.decide_round_with_history(&f.input(), &f.plan, &[Met], || {
        reads += 1;
        if reads == 5 { Err(WorkRefusal::Stale) } else { Ok(pin) }
    });
    assert_eq!(stale, Err(WorkRefusal::Stale));
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    assert_eq!(f.goal.status, GoalStatus::Active);
}

#[test]
fn planning_rechecks_the_claim_after_the_last_advice_read() {
    let f = Fixture::new();
    let input = f.input();
    let pin = pinned(&f);
    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &input,
        &f.plan,
        || Ok(pin),
        |_| Ok(model(calls.clone())),
    )
    .unwrap();
    let mut reads = 0;
    let result = engine.decide_round(&input, &f.plan, || {
        reads += 1;
        if reads == 5 {
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            return Ok(NativeWorkFence {
                lease: ContentDigest::of(b"next synthetic attempt"),
                ..pin
            });
        }
        Ok(pin)
    });
    assert_eq!(reads, 5);
    assert_eq!(result, Err(WorkRefusal::Stale));
    let (decision, _) = engine.decide_round(&input, &f.plan, || Ok(pin)).unwrap();
    assert_eq!(decision, WorkDriver::decide_with_plan(&input, &f.plan));
}

#[cfg(feature = "session-context")]
#[test]
fn pinned_turn_and_job_have_independent_revisions() {
    use crate::session_context::ContextAdmission;
    use crate::session_context::round::{RoundFence, WorkRound};
    use harw_context_ledger::{FileLedger, LedgerEntry, LedgerKind, LedgerSink};
    use harw_core::session::AgentSession;
    use harw_extension_api::ExtensionRegistryBuilder;
    use harw_types::AgentRole;
    use std::num::NonZeroU64;

    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(FileLedger::open(dir.path(), 4096).unwrap());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let extensions = ExtensionRegistryBuilder::default().build();
    let mut agent = AgentSession::new(AgentRole::Assistant, None, extensions, tx)
        .with_context_ledger(Some(log.clone()));
    let handle = agent.try_start_turn().unwrap();
    log.record(&[LedgerEntry::new(
        agent.id().as_str(),
        handle.turn_id.as_str(),
        LedgerKind::Offered,
        "round fixture",
    )]);

    let f = Fixture::new();
    let input = f.input();
    let session_scope = ContentDigest::of(b"session scope separate from work ID");
    let admission = ContextAdmission::new(session_scope, &agent, &handle).unwrap();
    let expected = RoundFence {
        session_scope,
        owner_generation: NonZeroU64::MIN,
        turn_revision: ContentDigest::of(b"ledger epoch one"),
        registered_tools: harw_core::turn_loop::capabilities::registered_tool_revision(&agent).unwrap(),
        activity: agent.native_context_activity(&handle).unwrap(),
        claim: pinned(&f),
    };
    let round = WorkRound {
        admission: &admission,
        session: &agent,
        handle: &handle,
        expected,
    };
    let mut reads = 0;
    let plain = round.step::<ErasedWorkEngine>(None, &input, &f.plan, |_| {
        reads += 1;
        Ok(expected)
    });
    assert_eq!(reads, 2);
    let planned = WorkDriver::decide_with_plan(&input, &f.plan);
    assert_eq!(plain, Ok((planned.clone(), None)));
    // A caller returning an internally consistent but foreign tool fence
    // must not stand in for the actual session.
    let mut foreign = expected;
    foreign.registered_tools = ContentDigest::of(b"unrelated tool visit");
    let stale = WorkRound { admission: &admission, session: &agent, handle: &handle, expected: foreign };
    assert_eq!(
        stale.step::<ErasedWorkEngine>(None, &input, &f.plan, |_| Ok(foreign)),
        Err(WorkRefusal::Stale)
    );
    let mut changed = expected;
    changed.owner_generation = NonZeroU64::new(2).unwrap();
    assert_eq!(
        round.step::<ErasedWorkEngine>(None, &input, &f.plan, |_| Ok(changed)),
        Err(WorkRefusal::Stale)
    );

    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &input,
        &f.plan,
        || Ok(expected.claim),
        |_| Ok(model(calls.clone())),
    )
    .unwrap();
    assert_eq!(
        round.step(Some(&engine), &input, &f.plan, |_| Ok(expected)),
        Ok((planned, Some(NativeWorkAdvice::ReviewCompletion)))
    );
    let mut rotated = expected;
    rotated.turn_revision = ContentDigest::of(b"ledger epoch two with identical counts");
    for (last, refusal) in [
        (Ok(rotated), WorkRefusal::Stale),
        (Err(WorkRefusal::Denied), WorkRefusal::Denied),
    ] {
        let mut reads = 0;
        let result = round.step(Some(&engine), &input, &f.plan, |_| {
            reads += 1;
            if reads == 5 { last } else { Ok(expected) }
        });
        assert_eq!(reads, 5);
        assert_eq!(result, Err(refusal));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // Reusing the exact turn and lease with a new input still requires a
    // complete journal projection. The old entry cannot omit the new check.
    let f = command_fixture();
    let expected = RoundFence { claim: pinned(&f), ..expected };
    let round = WorkRound { expected, ..round };
    assert_eq!(
        round.step(Some(&engine), &f.input(), &f.plan, |_| Ok(expected)),
        Err(WorkRefusal::Projection(NativeWorkProjectionError::Inconsistent))
    );
    let planned = WorkDriver::decide_with_plan(&f.input(), &f.plan);
    assert_eq!(
        round.step_with_history::<ErasedWorkEngine>(
            None, &f.input(), &f.plan, &[HistoricalCheck::Conflicting], |_| Ok(expected),
        ),
        Ok((planned.clone(), None))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        round.step_with_history(
            Some(&engine), &f.input(), &f.plan, &[HistoricalCheck::Unknown], |_| Ok(expected),
        ),
        Ok((planned, Some(NativeWorkAdvice::Abstain)))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[test]
fn no_load_or_reuse_past_any_review_budget() {
    let f = Fixture::new();
    let pin = pinned(&f);
    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &f.input(), &f.plan, || Ok(pin), |_| Ok(model(calls.clone())),
    ).unwrap();
    for case in 0..5 {
        let mut input = f.input();
        match case {
            0 => input.iteration = input.limits.max_iterations,
            1 => input.usage.tokens_used = input.limits.token_budget,
            2 => input.now += input.limits.wall_budget,
            3 => input.usage.iterations_without_progress = input.limits.stall_iterations,
            _ => input.usage.started_at += time::Duration::seconds(1),
        }
        let current = NativeWorkFence {
            source: exact_work_source_receipt(&input, &f.plan).unwrap(), ..pin
        };
        assert!(!WorkDriver::has_review_budget(&input));
        assert!(!history_allows_advice(&input, &f.plan, &[]).unwrap());
        let denied = ClaimedWorkModel::<FixtureEngine>::start(
            &input, &f.plan, || Ok(current), |_| panic!("spent round reached factory"),
        );
        assert!(matches!(denied, Err(WorkRefusal::Denied)));
        assert!(engine.advise(&input, &f.plan, || Ok(current)).is_err());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn invalid_specialist_sources_block_the_factory_and_engine_reuse() {
    let mut f = Fixture::new();
    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &f.input(), &f.plan, || Ok(pinned(&f)), |_| Ok(model(calls.clone())),
    ).unwrap();
    for case in 0..6 {
        if case == 4 {
            f.goal.updated_at = OffsetDateTime::UNIX_EPOCH + time::Duration::SECOND;
        } else if case == 5 {
            f.goal.updated_at = OffsetDateTime::UNIX_EPOCH;
            f.plan.nodes[0].updated_at = OffsetDateTime::UNIX_EPOCH + time::Duration::SECOND;
        }
        let mut input = f.input();
        match case {
            0 => input.limits.max_iterations = u32::MAX,
            1 => input.limits.max_attempts_per_worker = u32::MAX,
            2 => input.limits.max_parallel_workers = usize::MAX,
            3 => input.limits.stall_iterations = input.limits.max_iterations + 1,
            _ => {}
        }
        // The general time and token fence alone would admit this request.
        assert!(WorkDriver::has_review_budget(&input));
        let pin = NativeWorkFence {
            source: exact_work_source_receipt(&input, &f.plan).unwrap(), ..pinned(&f)
        };
        let expected = WorkRefusal::Projection(if case < 4 {
            NativeWorkProjectionError::Unsupported
        } else {
            NativeWorkProjectionError::Denied
        });
        let start = ClaimedWorkModel::<FixtureEngine>::start(
            &input, &f.plan, || Ok(pin), |_| panic!("ineligible source reached loader"),
        );
        assert_eq!(start.err(), Some(expected));
        assert_eq!(engine.advise(&input, &f.plan, || Ok(pin)), Err(expected));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn invariant_history_vetoes_judge_even_without_node_commands() {
    use HistoricalCheck::{Met, Unknown, Violated};
    use NativeWorkAdvice::{Abstain, ReviewJudge, ReviewVerification};
    let mut f = Fixture::new();
    f.goal.invariants.push(harw_plan::goal::Invariant {
        id: "invariant".into(), statement: "synthetic".into(),
        verification: vec![VerificationStep::Command { cmd: "guard".into(), expect_exit: 0 }],
    });
    f.report = evaluate_goal_with_evidence(&f.goal, Some(&f.plan));
    let pin = pinned(&f);
    for (check, expected) in [(Met, ReviewJudge), (Unknown, Abstain), (Violated, Abstain)] {
        let view = specialist::observe(
            &f.admitted(), &f.input(), &f.plan, pin, &[check], || Ok(pin),
        ).unwrap();
        assert!(view.nodes[0].commands.is_empty());
        assert_eq!(view.command_history, Some(check));
        assert_eq!(specialist::restrict(&view, ReviewJudge), expected);
        assert_eq!(specialist::restrict(&view, ReviewVerification), ReviewVerification);
        assert_eq!(specialist::restrict(&view, Abstain), Abstain);
    }
}

#[test]
fn covered_command_node_cannot_replace_the_goal_receipt() {
    use HistoricalCheck::Met;
    use NativeWorkAdvice::{Abstain, ReviewCompletion};
    let mut f = command_fixture();
    f.verification = VerificationState::Passed;
    let receipt = harw_plan::EvidenceRef {
        kind: harw_plan::EvidenceKind::VerifiedCommand,
        locator: harw_plan::goal::command_receipt_locator("fixture", 7),
        attached_at: OffsetDateTime::UNIX_EPOCH,
        actor: "runtime:work-driver".into(),
        digest: Some(ContentDigest::of(b"synthetic")),
    };
    f.plan.nodes[0].status = PlanNodeStatus::Completed;
    f.plan.nodes[0].evidence.push(receipt.clone());
    f.report = evaluate_goal_with_evidence(&f.goal, Some(&f.plan));
    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &f.input(), &f.plan, || Ok(pinned(&f)), |_| Ok(model(calls.clone())),
    ).unwrap();
    for expected in [Abstain, ReviewCompletion] {
        if expected == ReviewCompletion {
            f.goal.evidence.push(receipt.clone());
            f.report = evaluate_goal_with_evidence(&f.goal, Some(&f.plan));
        }
        assert!(f.report.criteria_open.is_empty());
        let pin = pinned(&f);
        let (decision, hint) = engine.decide_round_with_history(
            &f.input(), &f.plan, &[Met], || Ok(pin),
        ).unwrap();
        assert_eq!(hint, expected);
        assert_eq!(reconcile_history(&f.input(), &f.plan, &[Met], ReviewCompletion), Ok(expected));
        assert_eq!(decision, WorkDriver::decide_with_plan(&f.input(), &f.plan));
        assert_eq!(f.goal.status, GoalStatus::Active);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn indistinguishable_v1_counts_do_not_hide_unknown_evidence_from_review() {
    use harw_plan::{EvidenceKind, EvidenceRef};
    let mut f = Fixture::new();
    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &f.input(), &f.plan, || Ok(pinned(&f)), |_| Ok(model(calls.clone())),
    ).unwrap();
    for goal in [true, false] {
        let mut previous = None;
        for kind in [EvidenceKind::Finding, EvidenceKind::Other] {
            let item = EvidenceRef {
                kind, locator: "fixture".into(), actor: "synthetic".into(),
                attached_at: OffsetDateTime::UNIX_EPOCH,
                digest: Some(ContentDigest::of(b"fixture")),
            };
            f.goal.evidence.clear();
            f.plan.nodes[0].evidence.clear();
            if goal { f.goal.evidence.push(item); } else { f.plan.nodes[0].evidence.push(item); }
            f.report = evaluate_goal_with_evidence(&f.goal, Some(&f.plan));
            let pin = pinned(&f);
            let input = f.input();
            let state = project_native_work_state(
                &input, &f.plan, NativeWorkPlanMode::Bound, |_, _| true,
            ).unwrap();
            let (decision, hint) = engine.decide_round(&input, &f.plan, || Ok(pin)).unwrap();
            assert_eq!(decision, WorkDriver::decide_with_plan(&input, &f.plan));
            if let Some((before, prior)) = previous.take() {
                assert_eq!(before, state);
                assert_ne!(prior, pin.source);
                assert_eq!(hint, NativeWorkAdvice::Abstain);
            } else {
                assert_eq!(hint, NativeWorkAdvice::ReviewCompletion);
                previous = Some((state, pin.source));
            }
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[test]
fn assignment_and_judge_unknowns_cannot_reopen_a_specialist_view() {
    use harw_plan_bridge::work_driver::JudgeVerdict;
    use NativeWorkAdvice::*;
    let mut f = Fixture::new();
    for (attempt, job, expected) in [(0, None, Abstain), (1, None, ReviewContinue),
        (1, Some("job"), Abstain)]
    {
        f.plan.nodes[0].assignment = Some(harw_plan::Assignment {
            worker: "fixture".into(), attempt, job: job.map(str::to_owned),
        });
        f.report = evaluate_goal_with_evidence(&f.goal, Some(&f.plan));
        let pin = pinned(&f);
        let view = specialist::observe(&f.admitted(), &f.input(), &f.plan, pin, &[], || Ok(pin)).unwrap();
        assert_eq!(specialist::restrict(&view, ReviewContinue), expected);
        assert_eq!(specialist::restrict(&view, ReviewVerification), ReviewVerification);
        assert_eq!(specialist::restrict(&view, Abstain), Abstain);
    }
    let judge = JudgeVerdict { passed: true, comment: String::new(), missing: vec![] };
    let input = WorkDriveInput { judge: Some(&judge), ..f.input() };
    let pin = NativeWorkFence {
        source: exact_work_source_receipt(&input, &f.plan).unwrap(), ..pinned(&f)
    };
    let view = specialist::observe(&f.admitted(), &input, &f.plan, pin, &[], || Ok(pin)).unwrap();
    assert_eq!(specialist::restrict(&view, ReviewCompletion), Abstain);
    assert_eq!(specialist::restrict(&view, ReviewRespawn), Abstain);
}

#[test]
fn lost_specialist_fence_stops_before_inference() {
    let f = Fixture::new();
    let pin = pinned(&f);
    let calls = Arc::new(AtomicUsize::default());
    let engine = ClaimedWorkModel::start(
        &f.input(), &f.plan, || Ok(pin), |_| Ok(model(calls.clone())),
    ).unwrap();
    for stop_at in 1..=3 {
        let mut reads = 0;
        let result = engine.advise(&f.input(), &f.plan, || {
            reads += 1;
            if reads == stop_at {
                return Ok(NativeWorkFence { lease: ContentDigest::of(b"other lease"), ..pin });
            }
            Ok(pin)
        });
        assert_eq!(result, Err(WorkRefusal::Stale));
        assert_eq!(reads, stop_at);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
