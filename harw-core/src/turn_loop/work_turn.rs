//! One optional observation on the original turn control. Only the approved
//! executor future sees the scope. Direct calls, spawned tasks and recovery
//! with a fresh control cannot populate it.

use super::TurnControl;
use crate::session::{AgentSession, PendingApproval, TurnHandle};
use harw_authority::SandboxSpec;
use harw_context_ledger::LedgerSink;
use harw_session_store::ApprovalResolutionRecord;
use harw_types::{Principal, SessionId, TurnId};
use std::{
    any::Any,
    num::NonZeroU64,
    sync::{Arc, OnceLock, Weak},
};

type Verify =
    dyn Fn(&PendingApproval, &TurnId, &Principal) -> Option<ApprovalResolutionRecord> + Send + Sync;

/// Explicit trusted in-process host visitor, borrowed only on the originating
/// Core turn after its successful enqueue result was durably persisted.
/// It is not a job claim, permission, model invocation or subscription.
/// A visitor must not wait for a claim, re-enter the session slot, spawn a
/// borrowed turn, or hold the foreground turn beyond its own local budget.
/// A missing ready claim is a normal omission, not a reason to poll here.
pub type HostedWorkVisitor =
    dyn Fn(&AgentSession,&TurnHandle)+Send+Sync;


/// The host supplies a live check against its own execution and approval records.
pub struct WorkTurn {
    generation: NonZeroU64,
    verify: Box<Verify>,
    enqueue: OnceLock<Enqueue>,
    bound: OnceLock<()>,
    visitor:Option<Arc<HostedWorkVisitor>>,
    visited:OnceLock<()>,
}

#[derive(Clone)]
struct Origin {
    session: SessionId,
    turn: TurnId,
    pending: PendingApproval,
    sandbox: SandboxSpec,
    ledger: Weak<dyn LedgerSink>,
    revision: NonZeroU64,
}

struct Enqueue {
    origin: Origin,
    principal: Principal,
    decision: ApprovalResolutionRecord,
    // Concrete admission and scoped stores belong to the downstream operation.
    work: Box<dyn Any + Send + Sync>,
}

tokio::task_local! {
    static APPROVED: Box<(TurnControl, Origin)>;
}

impl TurnControl {
    /// Install on the original driver leg only. Clones share the one slot.
    #[must_use]
    pub fn with_work_turn(mut self, work: Option<Arc<WorkTurn>>) -> Self {
        self.work_turn = work;
        self
    }

    /// Match the actual parked/resumed control and its live ledger.
    #[must_use]
    pub fn current_work(
        &self,
        session: &AgentSession,
        handle: &TurnHandle,
    ) -> Option<Arc<WorkTurn>> {
        let work = self.work_turn.as_ref()?;
        let active = session.active_turn_control()?;
        if !Arc::ptr_eq(work, active.work_turn.as_ref()?) || !active.work_live() {
            return None;
        }
        let enqueue = work.enqueue.get()?;
        let origin = &enqueue.origin;
        let spawn = session.spawn_context()?;
        session.native_context_activity(handle)?;
        (origin.session == handle.session_id
            && origin.turn == handle.turn_id
            && origin.sandbox == spawn.sandbox
            && spawn.approval_actor.as_ref() == Some(&origin.pending.actor)
            && Arc::ptr_eq(session.context_ledger()?, &origin.ledger.upgrade()?)
            && (work.verify)(&origin.pending, &origin.turn, &enqueue.principal)?
                == enqueue.decision
            && origin.live()
            && active.work_live())
        .then(|| Arc::clone(work))
    }
}

impl WorkTurn {
    /// One generation of the runtime execution admission.
    #[must_use]
    pub fn new(generation: NonZeroU64, verify: Box<Verify>) -> Self {
        Self {
            generation,
            verify,
            enqueue: OnceLock::new(),
            bound: OnceLock::new(),
            visitor:None,
            visited:OnceLock::new(),
        }
    }

    /// Only the embedding host installs a visitor before this WorkTurn is
    /// mounted. Default construction and all existing callers remain inert.
    #[must_use]
    pub fn with_visitor(mut self,visitor:Option<Arc<HostedWorkVisitor>>)->Self {
        self.visitor=visitor;
        self
    }

    /// Legacy work-only token. Encoder reviews cannot be spent by this
    /// compatibility entry. The actual hosted path uses the exact pin
    /// comparison below. No regrant after a stopped or failed native claim.
    #[must_use]
    pub fn take_advice(&self) -> bool {
        use harw_types::hosted_work_review::{HostedReview,ReviewPurpose};
        let allowed=|| self.plain_enqueue_review() || self.operator_review()
            .and_then(|wire|serde_json::from_value::<HostedReview>(wire.clone()).ok())
            .is_some_and(|grant|grant.valid()&&grant.purpose==ReviewPurpose::ReviewCommandHistoryV1);
        allowed() && self.bound.set(()).is_ok() && allowed()
    }

    /// The original turn has ONE advice consumption, across all purposes.
    /// A failed model or revoked decision after consumption never refunds it.
    #[must_use]
    pub fn take_work_advice(&self,asset:&[u8;32],release:&[u8;32],revision:u64)->bool {
        use harw_types::hosted_work_review::HostedReview;
        if asset==&[0;32] || release==&[0;32] {return false;}
        let allowed=|| if revision==1 {self.plain_enqueue_review()} else {
            self.operator_review().and_then(|wire|serde_json::from_value::<HostedReview>(wire.clone()).ok())
                .is_some_and(|grant|grant.permits(asset,release,revision))
        };
        allowed() && self.bound.set(()).is_ok() && allowed()
    }

    #[must_use]
    pub fn take_command_evidence_advice(&self,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],revision:u64)->bool {
        self.take_encoder_advice(asset,release,partition,revision,harw_types::hosted_work_review::HostedReview::permits_encoding)
    }
    #[must_use]
    pub fn take_goal_history_advice(&self,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],revision:u64)->bool {
        self.take_encoder_advice(asset,release,partition,revision,harw_types::hosted_work_review::HostedReview::permits_goal_history)
    }
    #[must_use]
    pub fn take_plan_history_advice(&self,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],revision:u64)->bool {
        self.take_encoder_advice(asset,release,partition,revision,harw_types::hosted_work_review::HostedReview::permits_plan_history)
    }
    fn take_encoder_advice(&self,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],revision:u64,
        permits:fn(&harw_types::hosted_work_review::HostedReview,&[u8;32],&[u8;32],&[u8;32],u64)->bool)->bool {
        use harw_types::hosted_work_review::HostedReview;
        let allowed=|| self.operator_review().and_then(|wire|serde_json::from_value::<HostedReview>(wire.clone()).ok())
            .is_some_and(|grant|permits(&grant,asset,release,partition,revision));
        // Rechecking after the CAS is deliberate: a revocation racing the
        // spend denies the action but leaves the token permanently consumed.
        allowed() && self.bound.set(()).is_ok() && allowed()
    }

    /// Revalidate the original operator, approval and observed revision.
    /// A failed read is distinct from an explicitly omitted review request.
    fn checked_operator_enqueue(&self) -> Option<&Enqueue> {
        let e = self.enqueue.get()?;
        let harw_types::ApprovalActor::Operator { id } = &e.decision.actor else { return None };
        if id.trim().is_empty() || e.origin.pending.actor != e.decision.actor
            || (e.principal.kind() != harw_types::PrincipalKind::Human && e.principal.id() == id.as_str())
            || !e.origin.live()
            || (self.verify)(&e.origin.pending, &e.origin.turn, &e.principal)? != e.decision
            || !e.origin.live()
        { return None; }
        Some(e)
    }

    /// Exact decision, used only inside a revalidated current_work scope.
    #[must_use]
    pub fn operator_review(&self) -> Option<&serde_json::Value> {
        self.checked_operator_enqueue()?.origin.pending.call.arguments.get("hosted_review")
    }

    /// The original approved object expressly omitted the history-review
    /// field. Unknown, invalid, null or unavailable is never plain enqueue.
    /// This is a purpose observation, not an independently usable grant.
    #[must_use]
    pub fn plain_enqueue_review(&self) -> bool {
        self.checked_operator_enqueue().is_some_and(|e| {
            e.origin.pending.call.arguments.as_object()
                .is_some_and(|args| !args.contains_key("hosted_review"))
        })
    }

    /// Typed, process-local admission. Use only after current_work succeeds.
    #[must_use]
    pub fn observation<T: Any>(&self) -> Option<(&T, NonZeroU64, NonZeroU64, jiff::Timestamp)> {
        let e = self.enqueue.get()?;
        Some((
            e.work.downcast_ref()?,
            self.generation,
            e.origin.revision,
            e.origin.pending.timeout_at,
        ))
    }
}

/// The actual Core success path is the only caller. The Slot may be locked
/// by the running/resumed turn, so borrowing the original session here is
/// essential: an external lookup would either deadlock or reconstruct a
/// different turn. No history/advice source is read by this hook itself.
pub(super) fn visit_after_enqueue(session:&AgentSession,handle:&TurnHandle,
    control:&TurnControl,pending:&PendingApproval)->bool {
    let Some(work)=control.current_work(session,handle) else {return false;};
    let Some(visitor)=work.visitor.as_ref() else {return false;};
    let Some(enqueue)=work.enqueue.get() else {return false;};
    let original=&enqueue.origin.pending;
    if original.call.id!=pending.call.id || original.call.name!=pending.call.name
        || original.call.arguments!=pending.call.arguments || original.request!=pending.request
        || original.actor!=pending.actor || original.requested_at!=pending.requested_at
        || original.timeout_at!=pending.timeout_at || pending.call.name.as_str()!="work_driver.enqueue" {
        return false;
    }
    if work.visited.set(()).is_err() {return false;}
    let current=||control.current_work(session,handle).is_some_and(|now|Arc::ptr_eq(&now,&work));
    if !current() {return false;}
    // An optional host observation must not change the durable tool result.
    // Panic isolation is not a forced stop; all native work still needs its
    // own cooperative cancellation, deadline and physical reservation.
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(||visitor(session,handle))).is_err() {
        tracing::warn!("optional hosted work visitor panicked");
        return false;
    }
    current()
}

impl Origin {
    fn live(&self) -> bool {
        !self.pending.is_timed_out(jiff::Timestamp::now())
            && self.ledger.upgrade().and_then(|ledger| {
                ledger.observed_turn_revision(self.session.as_str(), self.turn.as_str())
            }) == Some(self.revision)
    }

    fn capture(
        session: &AgentSession,
        handle: &TurnHandle,
        pending: &PendingApproval,
    ) -> Option<(TurnControl, Self)> {
        if pending.call.name.as_str() != "work_driver.enqueue" {
            return None;
        }
        let control = session.active_turn_control()?;
        control.work_turn.as_ref()?;
        let spawn = session.spawn_context()?;
        if spawn.approval_actor.as_ref() != Some(&pending.actor) || !control.work_live() {
            return None;
        }
        let (_, revision) = session.native_context_snapshot(handle)?;
        let ledger = session.context_ledger()?;
        Some((
            control.clone(),
            Self {
                session: handle.session_id.clone(),
                turn: handle.turn_id.clone(),
                pending: pending.clone(),
                sandbox: spawn.sandbox.clone(),
                ledger: Arc::downgrade(ledger),
                revision,
            },
        ))
    }
}

pub(super) fn approved<F: std::future::Future>(
    session: &AgentSession,
    handle: &TurnHandle,
    pending: &PendingApproval,
    call: F,
) -> impl std::future::Future<Output = F::Output> + use<F> {
    let scope = Origin::capture(session, handle, pending).map(Box::new);
    async move {
        match scope {
            Some(scope) => APPROVED.scope(scope, call).await,
            None => call.await,
        }
    }
}

/// Called only after the durable no-clobber enqueue succeeds. Failure loses
/// the optional observation without changing the result of the operation.
pub fn observe_enqueue<T: Any + Send + Sync>(
    session: &SessionId,
    turn: &TurnId,
    sandbox: &SandboxSpec,
    principal: &Principal,
    capture: impl FnOnce(&serde_json::Value) -> Option<T>,
) {
    let _ = APPROVED.try_with(|scope| {
        let (control, origin) = scope.as_ref();
        let work = control.work_turn.as_ref()?;
        if work.enqueue.get().is_some()
            || session != &origin.session
            || turn != &origin.turn
            || sandbox != &origin.sandbox
            || !origin.live()
            || !control.work_live()
        {
            return None;
        }
        let decision = (work.verify)(&origin.pending, turn, principal)?;
        let data = capture(&origin.pending.call.arguments)?;
        if (work.verify)(&origin.pending, turn, principal)? != decision
            || decision.resolved_at > jiff::Timestamp::now()
            || decision.tenant.as_ref() != Some(sandbox.workspace().tenant())
            || !origin.live()
            || !control.work_live()
        {
            return None;
        }
        work.enqueue
            .set(Enqueue {
                origin: origin.clone(),
                principal: principal.clone(),
                decision,
                work: Box::new(data),
            })
            .ok()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::CancelReason;
    use std::sync::atomic::{AtomicBool, Ordering};
    use crate::session::SpawnContext;
    use harw_agent_dsl::roles::AgentRoleId;
    use harw_authority::{PermissionSet, WorkspaceRegistration, WorkspaceRegistry};
    use harw_context_ledger::{FileLedger, LedgerEntry, LedgerKind};
    use harw_extension_api::ExtensionRegistryBuilder;
    use harw_tools::{ToolCall, ToolName};
    use harw_types::{
        AgentRole, ApprovalActor, IngressSurface, ItemId, PermissionTier, PrincipalKind,
        ReviewDecision, TenantId, ToolCallId, WorkspaceId,
    };

    #[tokio::test]
    async fn approved_enqueue_is_turn_local_and_revoked_by_stop_or_new_evidence()
    -> Result<(), Box<dyn std::error::Error>> {
        for (invalidation, purpose) in [(0, None), (1, None), (2, None),
            (0, Some("review_command_history_v1")), (2, Some("review_command_history_v1")),
            (0, Some("encode_command_evidence_v1")), (2, Some("encode_command_evidence_v1")),
            (0,Some("encode_goal_history_v1")),(2,Some("encode_goal_history_v1")),
            (0,Some("encode_plan_history_v1")),(2,Some("encode_plan_history_v1"))] {
            let history=purpose.is_some();
            let dir = tempfile::tempdir()?;
            let tenant = TenantId::from_str("test-tenant");
            let workspace = WorkspaceId::from_str("test-workspace");
            std::fs::create_dir(dir.path().join("project"))?;
            let registry = WorkspaceRegistry::build(
                dir.path(),
                [WorkspaceRegistration {
                    tenant: tenant.clone(),
                    workspace: workspace.clone(),
                    root: "project".into(),
                }],
            )?;
            let actor = ApprovalActor::Operator {
                id: "creator".into(),
            };
            let spawn = SpawnContext {
                sandbox: SandboxSpec::from_resolved(
                    registry.resolve(&tenant, &workspace)?,
                    PermissionSet::empty(),
                ),
                approval_actor: Some(actor.clone()),
                suggestions: None,
                capability_snapshot: None,
                organizational_role: AgentRoleId::RootOrchestrator,
                allowed_child_orchestrators: Vec::new(),
                trace: None,
                ceiling: None,
            };
            let ledger = Arc::new(FileLedger::open(dir.path(), 4096)?);
            let (events, _) = tokio::sync::mpsc::unbounded_channel();
            let mut session = AgentSession::new(
                AgentRole::Assistant,
                None,
                ExtensionRegistryBuilder::default().build(),
                events,
            )
            .with_spawn_context(spawn)
            .with_context_ledger(Some(ledger.clone()));
            let handle = session.try_start_turn().map_err(|_| "turn")?;
            let log = || {
                ledger.record(&[LedgerEntry::new(
                    handle.session_id.as_str(),
                    handle.turn_id.as_str(),
                    LedgerKind::Used,
                    "same",
                )])
            };
            log();
            let now = jiff::Timestamp::now();
            let pending = PendingApproval {
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new("work_driver.enqueue"),
                    arguments: if let Some(purpose)=purpose {
                        let mut review=serde_json::json!({
                            "purpose": purpose,
                            "asset": "a".repeat(64),
                            "release": "b".repeat(64),
                            "through_revision": 5
                        });
                        if purpose!="review_command_history_v1" {
                            review["partition"]=serde_json::json!("c".repeat(64));
                        }
                        serde_json::json!({"hosted_review":review})
                    } else { serde_json::json!({}) },
                },
                actor: actor.clone(),
                request: ItemId::new(),
                requested_at: now,
                timeout_at: now.checked_add(jiff::SignedDuration::from_secs(60))?,
            };
            let decision = ApprovalResolutionRecord {
                request: pending.request.clone(),
                session: session.id().clone(),
                call_id: pending.call.id.clone(),
                actor,
                decision: ReviewDecision::Approved,
                comment: None,
                resolved_at: now,
                tenant: Some(tenant),
            };
            let available = Arc::new(AtomicBool::new(true));
            let verifies = available.clone();
            let visits=Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let expected_session=session.id().clone();
            let expected_turn=handle.turn_id.clone();
            let visitor:Arc<HostedWorkVisitor>=Arc::new({
                let visits=Arc::clone(&visits);
                move |session,handle| {
                    assert_eq!(session.id(),&expected_session);
                    assert_eq!(handle.turn_id,expected_turn);
                    assert_eq!(session.active_turn_control().and_then(|control|control.current_work(session,handle))
                        .and_then(|work|work.observation::<u32>().map(|v|*v.0)),Some(2));
                    visits.fetch_add(1,Ordering::AcqRel);
                }
            });
            let work = Arc::new(WorkTurn::new(
                NonZeroU64::MIN,
                Box::new(move |_, _, _| verifies.load(Ordering::Acquire).then(|| decision.clone())),
            ).with_visitor(Some(visitor)));
            let control = TurnControl::new().with_work_turn(Some(work));
            control.start();
            session.set_active_turn_control(control.clone());
            let principal = Principal::trusted_ingress(
                PrincipalKind::Human,
                "creator",
                IngressSurface::Gateway,
                PermissionTier::Operator,
            );
            let sandbox = &session.spawn_context().ok_or("spawn")?.sandbox;
            let note = |value: u32| {
                observe_enqueue(session.id(), &handle.turn_id, sandbox, &principal, |_| {
                    Some(value)
                })
            };
            let read = || control.current_work(&session, &handle);
            note(1);
            assert!(read().is_none());
            assert!(!visit_after_enqueue(&session,&handle,&control,&pending));
            assert_eq!(visits.load(Ordering::Acquire),0);
            approved(&session, &handle, &pending, async {
                note(2);
                note(3);
            })
            .await;
            let captured = read().ok_or("missing observation")?;
            assert_eq!(captured.observation::<u32>().map(|v| *v.0), Some(2));
            assert_eq!(captured.operator_review().is_some(), history);
            assert_eq!(captured.operator_review().and_then(|v|v.get("purpose")).and_then(|v|v.as_str()),purpose);
            assert_eq!(captured.plain_enqueue_review(), !history);
            let mut unrelated=pending.clone();
            unrelated.call.id=ToolCallId::new();
            assert!(!visit_after_enqueue(&session,&handle,&control,&unrelated));
            available.store(false,Ordering::Release);
            assert!(!visit_after_enqueue(&session,&handle,&control,&pending));
            available.store(true,Ordering::Release);
            assert!(visit_after_enqueue(&session,&handle,&control,&pending));
            assert!(!visit_after_enqueue(&session,&handle,&control,&pending));
            assert_eq!(visits.load(Ordering::Acquire),1);
            // Intermittent approval read failure is not omission. Even an
            // already captured observation cannot silently switch purposes.
            available.store(false, Ordering::Release);
            assert!(captured.operator_review().is_none());
            assert!(!captured.plain_enqueue_review());
            available.store(true, Ordering::Release);
            assert_eq!(captured.plain_enqueue_review(), !history);
            // Same original control, not four fabricated independent tokens.
            // Every nonselected purpose must fail BEFORE the selected route
            // spends the single token; even startup failure cannot refund it.
            let asset:harw_types::ContentDigest="a".repeat(64).parse()?;
            let release:harw_types::ContentDigest="b".repeat(64).parse()?;
            let partition:harw_types::ContentDigest="c".repeat(64).parse()?;
            let work=|| captured.take_work_advice(asset.as_bytes(),release.as_bytes(),if history {2} else {1});
            let command=|| captured.take_command_evidence_advice(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2);
            let goal=|| captured.take_goal_history_advice(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2);
            let plan=|| captured.take_plan_history_advice(asset.as_bytes(),release.as_bytes(),partition.as_bytes(),2);
            let selected=match purpose {
                None|Some("review_command_history_v1")=>0,
                Some("encode_command_evidence_v1")=>1,
                Some("encode_goal_history_v1")=>2,
                Some("encode_plan_history_v1")=>3,
                _=>return Err("unexpected fixture purpose".into()),
            };
            let routes:[&dyn Fn()->bool;4]=[&work,&command,&goal,&plan];
            for (index,route) in routes.iter().enumerate() {
                if index!=selected {assert!(!route());}
            }
            if selected!=0 {assert!(!captured.take_advice());}
            assert!(!captured.take_goal_history_advice(asset.as_bytes(),release.as_bytes(),asset.as_bytes(),2));
            assert!(!captured.take_plan_history_advice(asset.as_bytes(),release.as_bytes(),asset.as_bytes(),2));
            available.store(false,Ordering::Release);
            assert!(!routes[selected]());
            available.store(true,Ordering::Release);
            assert!(routes[selected]());
            for route in routes {assert!(!route());}
            assert!(!captured.take_advice());
            match invalidation {
                0 => { control.cancel_token().cancel(CancelReason::User); },
                1 => log(),
                _ => crate::context_ledger_hook::record_turn(
                    ledger.as_ref(),
                    handle.session_id.as_str(),
                    handle.turn_id.as_str(),
                    &[],
                    &crate::context_budget::ContextAssembly::default(),
                    None,
                    None,
                ),
            };
            assert!(read().is_none());
        }
        Ok(())
    }
}
