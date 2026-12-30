use super::*;
use harw_context_ledger::TurnActivity;
use harw_context_ledger::{FileLedger, LedgerEntry, LedgerKind, LedgerSink};
use harw_core::session::AgentSession;
use harw_digest::ContentDigest;
use harw_extension_api::ExtensionRegistryBuilder;
use harw_native_model::{Cancellation, PackagePin};
use harw_native_model::{Engine, Error as ModelError, NativeModel};
use harw_types::AgentRole;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct FixtureEngine {
    ledger: Arc<FileLedger>,
    subsequent_record: LedgerEntry,
    change: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}
impl Engine for FixtureEngine {
    type Request = TurnActivity;
    type Response = ContextAdvice;
    fn infer(&self, input: TurnActivity, _: &Cancellation) -> Result<ContextAdvice, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(input.offered_records > 0);
        if self.change.load(Ordering::Acquire) {
            self.ledger
                .record(std::slice::from_ref(&self.subsequent_record));
        }
        Ok(ContextAdvice::ReviewContext)
    }
}

#[test]
fn actual_session_and_ledger_feed_native_model_only_for_current_matching_admission() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(FileLedger::open(dir.path(), 4096).unwrap());
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let mut session = AgentSession::new(
        AgentRole::Assistant,
        None,
        ExtensionRegistryBuilder::default().build(),
        events,
    )
    .with_context_ledger(Some(ledger.clone()));
    let turn = session.try_start_turn().unwrap();
    let record = |kind| {
        LedgerEntry::new(
            session.id().as_str(),
            turn.turn_id.as_str(),
            kind,
            "fixture label",
        )
    };
    let model = NativeModel::default();
    let weights = b"synthetic immutable context advisor";
    let interface = b"native-context-activity/v1";
    let scope = ContentDigest::of(b"synthetic trusted admitted scope");
    let pin = PackagePin {
        weights: ContentDigest::of(weights),
        interface: ContentDigest::of(interface),
    };
    let change = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    model
        .start(pin, interface, weights, scope, |_| {
            Ok(FixtureEngine {
                ledger: ledger.clone(),
                subsequent_record: record(LedgerKind::Used),
                change: change.clone(),
                calls: calls.clone(),
            })
        })
        .unwrap();
    let binding = ContextAdmission::new(scope, &session, &turn).unwrap();
    assert_eq!(
        infer_context_advice(&model, &session, &turn, &binding, |_| true),
        Ok(None)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    ledger.record(&[record(LedgerKind::Offered)]);
    assert_eq!(
        infer_context_advice(&model, &session, &turn, &binding, |_| false),
        Err(ContextRefusal::Denied)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        infer_context_advice(&model, &session, &turn, &binding, |_| true),
        Ok(Some(ContextAdvice::ReviewContext))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let stale = TurnHandle {
        session_id: session.id().clone(),
        turn_id: harw_types::TurnId::new(),
    };
    assert!(ContextAdmission::new(scope, &session, &stale).is_none());
    assert_eq!(
        infer_context_advice(&model, &session, &stale, &binding, |_| true),
        Err(ContextRefusal::Denied)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut checks = 0;
    assert_eq!(
        infer_context_advice(&model, &session, &turn, &binding, |_| {
            checks += 1;
            checks == 1
        }),
        Err(ContextRefusal::Denied)
    );
    change.store(true, Ordering::Release);
    assert_eq!(
        infer_context_advice(&model, &session, &turn, &binding, |_| true),
        Err(ContextRefusal::Stale)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}
