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
}
