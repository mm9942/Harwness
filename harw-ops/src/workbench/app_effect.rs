//! Local Workbench co-approval. Not a command, model tool, device grant or
//! reusable resolution lookup. The gateway must independently consume its
//! enrolled owner decision for this same binding before publishing anything.
pub mod training_stage;
use crate::knowledge_common::knowledge_store;
use harw_knowledge::{KnowledgeStore, workbench::{WorkbenchScope, read_context_snapshot, with_session_revision}};
use harw_operations::OpContext;
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_types::{
    ContentDigest, IngressSurface, ItemId, PermissionTier, Principal, PrincipalKind,
    ReviewDecision, SessionId, SystemClock, TenantId, ToolCallId, WorkspaceId,
};
use jiff::Timestamp;
use std::{path::Path, sync::Arc};

/// The commitment includes the exact reviewed installation, stage, rights,
/// allocation and first/restore intent plus a fresh local review nonce.
pub struct Scope {
    pub binding: [u8; 32],
    pub tenant: TenantId,
    pub workspace: WorkspaceId,
    pub session: SessionId,
    pub revision: ContentDigest,
    pub expires: Timestamp,
}

/// Never clone, deserialize, or recreate from a stored resolution.
#[must_use]
pub struct Review {
    scope: Scope,
    owner: Principal,
    record: ApprovalRecord,
    payload: serde_json::Value,
    approvals: Arc<ApprovalStore>,
    knowledge: Arc<KnowledgeStore>,
}

fn operator(ctx: &OpContext, scope: &Scope) -> Option<Principal> {
    let p = ctx.service::<Principal>()?;
    let workspace = ctx.sandbox().workspace();
    (p.kind() == PrincipalKind::Human && p.tier() == PermissionTier::Owner
        && matches!(p.surface(), IngressSurface::Cli | IngressSurface::Tui)
        && !p.id().trim().is_empty() && ctx.tenant() == Some(&scope.tenant)
        && workspace.tenant() == &scope.tenant && workspace.workspace() == &scope.workspace
        && ctx.session_id() == &scope.session && !ctx.cancel_token().is_some_and(|c| c.is_cancelled())
        && scope.binding != [0; 32] && Timestamp::now() < scope.expires).then(|| p.clone())
}

/// A one-use proof handed directly to the local executor. No public constructor.
pub struct Approved([u8; 32]);

impl Approved {
    /// Consumes the proof even on a mismatch.
    #[must_use]
    pub fn matches(self, binding: [u8; 32]) -> bool { self.0 == binding }
}

impl Review {
    /// Called by the trusted local presenter holding the immutable review.
    /// Only the opaque commitment goes in the private approval store.
    pub fn begin(ctx: &OpContext, scope: Scope, expected_root: &Path) -> Option<Self> {
        Self::begin_kind(ctx,scope,expected_root,"workbench.paired-installation.v1")
    }

    /// One scoped series observation, separate from installation, job and
    /// source-transfer approvals. The scope digest binds the concrete
    /// operation, account, work, frontier, key and approved recipient.
    pub fn begin_series_read(ctx: &OpContext, scope: Scope, expected_root: &Path) -> Option<Self> {
        Self::begin_kind(ctx, scope, expected_root, "workbench.paired-series-read.v1")
    }

    /// Independent, pre-job installation key enrollment. This decision covers
    /// exactly the presented possession challenge, not a job or disclosure.
    pub fn begin_companion_enrollment(ctx: &OpContext, scope: Scope, expected_root: &Path) -> Option<Self> {
        Self::begin_kind(ctx, scope, expected_root, "workbench.companion-enrollment.v1")
    }

    /// Separate pre-job Browser source-disclosure review. Does not approve a model or job.
    pub fn begin_browser_offer(ctx:&OpContext,scope:Scope,expected_root:&Path)->Option<Self>{
        Self::begin_kind(ctx,scope,expected_root,"workbench.browser-offer.v1")
    }
    fn begin_kind(ctx:&OpContext,scope:Scope,expected_root:&Path,kind:&'static str)->Option<Self>{
        let owner = operator(ctx, &scope)?;
        let approvals = ctx.service::<Arc<ApprovalStore>>()?.clone();
        let knowledge = knowledge_store(ctx).ok()?;
        let session = WorkbenchScope::Session(scope.session.as_str().to_owned());
        if knowledge.root() != expected_root
            || read_context_snapshot(&knowledge, &session).ok()?.revision() != scope.revision
        {
            return None;
        }
        let record = ApprovalRecord {
            request: ItemId::new(), call_id: ToolCallId::new(), actor: owner.approval_actor()?,
            tenant: Some(scope.tenant.clone()), session: scope.session.clone(),
            issued_at: Timestamp::now(),
        };
        let payload = serde_json::json!({
            "kind": kind, "binding": scope.binding,
            "revision": scope.revision, "workspace": scope.workspace, "timeout_at": scope.expires,
        });
        approvals.issue_with_payload(&record, &payload).ok()?;
        Some(Self { scope, owner, record, payload, approvals, knowledge })
    }

    /// The presenter must echo this exact request with its explicit answer.
    #[must_use]
    pub fn request(&self) -> &ItemId { &self.record.request }

    /// Revalidate the same authenticated local caller. A prior generic
    /// resolution cannot activate an effect. A stale or ambiguous write
    /// consumes the review without returning a retry capability.
    pub fn decide<T>(
        self, ctx: &OpContext, request: &ItemId, binding: [u8; 32],
        decision: ReviewDecision, publish: impl FnOnce(Approved) -> T,
    ) -> Option<T> {
        let r = &self.record;
        let s = &self.scope;
        if request != &r.request || binding != s.binding || operator(ctx, s)? != self.owner
            || !Arc::ptr_eq(ctx.service::<Arc<ApprovalStore>>()?, &self.approvals)
            || knowledge_store(ctx).ok()?.root() != self.knowledge.root()
            || self.approvals.payload(&r.session, request).ok()?.as_ref() != Some(&self.payload)
            || !matches!(decision, ReviewDecision::ApprovedOnce | ReviewDecision::Rejected)
        {
            return None;
        }
        let resolution = self.approvals.resolve(
            &r.session, request, decision, None, &r.actor, &SystemClock,
        ).ok()?;
        if resolution.decision != ReviewDecision::ApprovedOnce
            || resolution.actor != r.actor || resolution.tenant != r.tenant
            || resolution.session != r.session || resolution.call_id != r.call_id
            || resolution.request != r.request || resolution.resolved_at < r.issued_at
            || resolution.resolved_at >= s.expires
        {
            return None;
        }
        with_session_revision(&self.knowledge, s.session.as_str(), s.revision, || {
            if operator(ctx, s)? != self.owner || Timestamp::now() < resolution.resolved_at {
                return None;
            }
            Some(publish(Approved(binding)))
        }).ok()??
    }
}

use harw_core::training_capture::{ConsentBinding, ConsentLedger, ToolClass};
use std::{collections::BTreeMap, time::Duration};

/// Owner-side input only: it is not a wire request, model tool or consent.
pub struct TrainingProposal {
    pub dataset:[u8;32],
    pub source_revision:u64,
    pub generation:u64,
    pub registry:[u8;32],
    pub recipient:[u8;32],
    pub classes:BTreeMap<String,ToolClass>,
    pub ttl_secs:u16,
}

/// A local authenticated human's one-use Workbench review. Source rights and
/// current registry/recipient are independently supplied by the actual owner;
/// neither membership nor a model output is sufficient.
#[must_use]
pub struct TrainingReview {
    review:Review,
    binding:ConsentBinding,
    classes:BTreeMap<String,ToolClass>,
    ttl:Duration,
    digest:[u8;32],
}

impl TrainingReview {
    pub fn begin(
        ctx:&OpContext,revision:ContentDigest,expected_root:&Path,proposal:TrainingProposal,
        source_current:impl FnOnce(&ConsentBinding,&BTreeMap<String,ToolClass>,Duration)->bool,
    )->Option<Self>{
        if proposal.source_revision==0||proposal.generation==0||proposal.ttl_secs==0||proposal.ttl_secs>3600
            || [proposal.dataset,proposal.registry,proposal.recipient].contains(&[0;32])
            || proposal.classes.len()>512||proposal.classes.keys().any(|key|key.is_empty()||key.len()>128) {
            return None;
        }
        let principal=ctx.service::<Principal>()?;
        let tenant=ctx.tenant()?.clone();
        let workspace=ctx.sandbox().workspace().workspace().clone();
        let session=ctx.session_id().clone();
        let subject=*ContentDigest::of(&serde_json::to_vec(&("harw.training.subject.v1",&tenant,principal.id())).ok()?).as_bytes();
        let nonce=ItemId::new();
        let review_receipt=*ContentDigest::of(&serde_json::to_vec(&("harw.training.review.nonce.v1",nonce.as_str())).ok()?).as_bytes();
        let binding=ConsentBinding{
            tenant:tenant.clone(),workspace:workspace.clone(),subject,session:session.clone(),
            dataset:proposal.dataset,generation:proposal.generation,source_revision:proposal.source_revision,
            registry:proposal.registry,recipient:proposal.recipient,review_receipt,
        };
        let ttl=Duration::from_secs(u64::from(proposal.ttl_secs));
        let expires=Timestamp::now().checked_add(jiff::SignedDuration::from_secs(90)).ok()?;
        // Canonical tuple with a sorted class map; no raw transcript in the
        // commitment or durable approval record.
        let digest=*ContentDigest::of(&serde_json::to_vec(&(
            "harw.training.workbench-consent.v1",(&binding.tenant,&binding.workspace,&binding.session),
            binding.subject,binding.dataset,binding.source_revision,binding.generation,
            binding.registry,binding.recipient,binding.review_receipt,&proposal.classes,
            proposal.ttl_secs,revision,expires,
        )).ok()?).as_bytes();
        let scope=Scope{binding:digest,tenant,workspace,session,revision,expires};
        operator(ctx,&scope)?;
        if !source_current(&binding,&proposal.classes,ttl){return None;}
        let review=Review::begin_kind(ctx,scope,expected_root,"workbench.training-consent.v1")?;
        Some(Self{review,binding,classes:proposal.classes,ttl,digest})
    }

    /// The trusted local presenter shows the complete frozen scope, not just
    /// the digest; it must obtain an explicit one-time user answer.
    pub fn scope(&self)->(&ItemId,&ConsentBinding,&BTreeMap<String,ToolClass>,Duration,[u8;32]){
        (self.review.request(),&self.binding,&self.classes,self.ttl,self.digest)
    }

    /// The exact Workbench proof is consumed while the local owner and
    /// revision fences hold. The source verifier must be nonblocking and
    /// independent of the model/presenter; do not re-enter Workbench here.
    /// No capture is mounted automatically; the owner still controls scope
    /// and rechecks durable receipts before staging/export.
    pub fn decide(
        self,ctx:&OpContext,request:&ItemId,digest:[u8;32],decision:ReviewDecision,
        ledger:&mut ConsentLedger,
        source_current:impl FnOnce(&ConsentBinding,&BTreeMap<String,ToolClass>,Duration)->bool,
    )->Option<ConsentBinding>{
        let Self{review,binding,classes,ttl,digest:expected}=self;
        if expected!=digest{return None;}
        let returned=binding.clone();
        review.decide(ctx,request,digest,decision,|proof|{
            ledger.register(binding,classes,ttl,|actual,map,duration|
                proof.matches(expected)&&source_current(actual,map,duration)
            ).ok().map(|_|returned)
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_test_support::{op_context, temporary_store};
    use crate::test_support::{TestError, TestResult, ctx as map};
    use harw_operations::context::ServiceMap;

    fn fixture(kind: PrincipalKind, tier: PermissionTier) -> TestResult<(OpContext, Scope, Arc<KnowledgeStore>)> {
        let store = Arc::new(temporary_store("paired-effect")?);
        let mut services = ServiceMap::new();
        services.insert(store.clone());
        services.insert(Arc::new(ApprovalStore::new(store.root())));
        services.insert(Principal::trusted_ingress(kind, "operator", IngressSurface::Tui, tier));
        let tenant = TenantId::from_str("test-tenant");
        let ctx = op_context(services)?.with_tenant(tenant.clone());
        let session = ctx.session_id().clone();
        let scope = WorkbenchScope::Session(session.as_str().to_owned());
        let revision = read_context_snapshot(&store, &scope).map_err(map("revision"))?.revision();
        let expires = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(90))
            .map_err(map("deadline"))?;
        Ok((ctx, Scope {
            session, tenant, workspace: WorkspaceId::from_str("ws"),
            revision, expires, binding: [7; 32],
        }, store))
    }

    #[tokio::test]
    async fn encrypted_training_stage_requires_actual_durable_capture_and_current_owner() -> TestResult {
        use super::training_stage::{TrainingStageVault,recipient_pin};
        use harw_core::{AgentSession,RecordingModelProvider,TranscriptStateStore,TurnInput,TurnOutcome,run_turn};
        use harw_secrets::{LocalHpkeDekWrapper,CryptoPolicy};
        use secrecy::SecretBox;
        let (ctx,scope,knowledge)=fixture(PrincipalKind::Human,PermissionTier::Owner)?;
        let temp=tempfile::tempdir().map_err(map("temporary training staging"))?;
        let wrapper=LocalHpkeDekWrapper::new("fixture/training",1,CryptoPolicy::strongest(),SecretBox::new(vec![7;32].into_boxed_slice())).map_err(map("training wrapper"))?;
        let proposal=TrainingProposal{dataset:[4;32],source_revision:1,generation:1,registry:[2;32],recipient:recipient_pin(&wrapper).ok_or(TestError::Missing("recipient"))?,classes:BTreeMap::new(),ttl_secs:60};
        let review=TrainingReview::begin(&ctx,scope.revision,knowledge.root(),proposal,|_,_,_|true).ok_or(TestError::Missing("consent"))?;
        let (request,_,_,_,digest)=review.scope();let request=request.clone();let mut ledger=ConsentLedger::default();
        let binding=review.decide(&ctx,&request,digest,ReviewDecision::ApprovedOnce,&mut ledger,|_,_,_|true).ok_or(TestError::Missing("consent approved"))?;
        let (tap,mut capture)=ledger.mount(&binding,16).map_err(|_|TestError::Missing("tap"))?;
        let (tx,_rx)=tokio::sync::mpsc::unbounded_channel();
        let mut session=AgentSession::new_with_id(binding.session.clone(),harw_types::AgentRole::Assistant,None,harw_extension_api::empty_extension_registry(),tx);
        session.set_training_event_tap(Some(tap)).map_err(|_|TestError::Missing("mount"))?;
        let journal=TranscriptStateStore::new(harw_session_store::TranscriptStore::new(&temp.path().join("journal")), |_|harw_types::ThreadRef::from_str("fixture-thread"));
        let model=RecordingModelProvider::with_response("SYNTHETIC_ANSWER_NOT_STAGED");
        let outcome=run_turn(&mut session,&model,&journal,TurnInput::user("SYNTHETIC_USER_NOT_STAGED")).await.map_err(map("synthetic turn"))?;
        assert!(matches!(outcome,TurnOutcome::Completed));
        let closed=ledger.next_closed_turn(&binding,&mut capture).map_err(|_|TestError::Missing("capture"))?.ok_or(TestError::Missing("closed"))?;
        let vault=TrainingStageVault::create(&temp.path().join("staging"),&wrapper).map_err(|_|TestError::Missing("staging vault"))?;
        assert!(vault.stage(&ctx,&ledger,&binding,&closed,&journal,|_|false).is_err());
        let receipt=vault.stage(&ctx,&ledger,&binding,&closed,&journal,|_|true).map_err(|_|TestError::Missing("encrypted stage"))?;
        assert_eq!(receipt.event_count(),3);
        assert!(vault.verify(&ctx,&ledger,&binding,&closed,&journal,&receipt,|_|true).is_ok());
        assert!(vault.stage(&ctx,&ledger,&binding,&closed,&journal,|_|true).is_err());
        let bytes=std::fs::read(temp.path().join("staging/records").join(format!("{}.json",receipt.id()))).map_err(map("read encrypted row"))?;
        let raw=String::from_utf8_lossy(&bytes);assert!(!raw.contains("SYNTHETIC_USER_NOT_STAGED")&&!raw.contains("SYNTHETIC_ANSWER_NOT_STAGED")&&!raw.contains(binding.session.as_str()));
        let outer:serde_json::Value=serde_json::from_slice(&bytes).map_err(map("sealed row"))?;
        let sealed:harw_secrets::SecretRecord=serde_json::from_value(outer["sealed"].clone()).map_err(map("sealed record"))?;
        let opened=harw_secrets::envelope::open_v3(&wrapper,&sealed).map_err(map("test-only decrypt"))?;
        use secrecy::ExposeSecret;
        let plain=String::from_utf8_lossy(opened.expose_secret());
        assert!(!plain.contains("SYNTHETIC_USER_NOT_STAGED")&&!plain.contains("SYNTHETIC_ANSWER_NOT_STAGED")&&!plain.contains(binding.session.as_str())&&!plain.contains(closed.turn().as_str()));
        let body:serde_json::Value=serde_json::from_str(&plain).map_err(map("training metadata"))?;
        assert_eq!(body["events"],serde_json::json!([{"kind":"user_message"},{"kind":"assistant_message"},{"kind":"terminal","state":"completed"}]));
        let wrong=LocalHpkeDekWrapper::new("fixture/training",1,CryptoPolicy::strongest(),SecretBox::new(vec![8;32].into_boxed_slice())).map_err(map("different key"))?;
        let other_vault=TrainingStageVault::create(&temp.path().join("staging"),&wrong).map_err(|_|TestError::Missing("wrong-key vault"))?;
        assert!(other_vault.verify(&ctx,&ledger,&binding,&closed,&journal,&receipt,|_|true).is_err());
        // A separate local review binds the verified candidate to an exact
        // destination. No raw text, transcript IDs or bearer export proof.
        let destination=[9;32];
        assert!(vault.begin_projection(&ctx,&ledger,&binding,&closed,&journal,&receipt,scope.revision,knowledge.root(),destination,|_,_|false).is_err());
        for case in ["rejected","generic","swapped","wrong-destination","revoked-source","approved"] {
            let review=vault.begin_projection(&ctx,&ledger,&binding,&closed,&journal,&receipt,scope.revision,knowledge.root(),destination,|_,_|true).map_err(|_|TestError::Missing("projection review"))?;
            let (request,digest,actual_destination,count)=review.scope();
            assert_eq!(actual_destination,destination);
            assert_eq!(count,3);
            let request=request.clone();
            let decision=match case{"rejected"=>ReviewDecision::Rejected,"generic"=>ReviewDecision::Approved,_=>ReviewDecision::ApprovedOnce};
            let result=review.decide(&vault,&ctx,&ledger,&binding,&closed,&journal,&receipt,&request,if case=="swapped"{[8;32]}else{digest},if case=="wrong-destination"{[10;32]}else{destination},decision,|_,_|case!="revoked-source");
            assert_eq!(result.is_ok(),case=="approved", "{case}");
            if let Ok(projection)=result {
                assert_eq!(projection.events(),&serde_json::json!([{"kind":"user_message"},{"kind":"assistant_message"},{"kind":"terminal","state":"completed"}]));
                let trajectory=projection.into_tool_trajectory().map_err(|_|TestError::Missing("approved trajectory"))?;
                assert_eq!(trajectory.destination(),destination);
                assert!(trajectory.is_empty(),"a real completed turn without tools must not invent a training label");
                let mut corpus=super::training_stage::ToolTrajectoryCorpus::new(binding.dataset,destination,[5;32]).map_err(|_|TestError::Missing("corpus"))?;
                corpus.add(trajectory).map_err(|_|TestError::Missing("actual reviewed corpus"))?;
                assert_eq!(corpus.training_examples().count()+corpus.validation_examples().count()+corpus.test_examples().count(),0);
            }
        }
        let review=vault.begin_projection(&ctx,&ledger,&binding,&closed,&journal,&receipt,scope.revision,knowledge.root(),destination,|_,_|true).map_err(|_|TestError::Missing("projection review before revoke"))?;
        let (request,digest,_,_)=review.scope();let request=request.clone();
        ledger.revoke(&binding.session);
        assert!(review.decide(&vault,&ctx,&ledger,&binding,&closed,&journal,&receipt,&request,digest,destination,ReviewDecision::ApprovedOnce,|_,_|true).is_err());
        assert!(vault.verify(&ctx,&ledger,&binding,&closed,&journal,&receipt,|_|true).is_err());
        Ok(())
    }

    #[test]
    fn training_review_is_exact_human_owner_and_source_bound() -> TestResult {
        use harw_core::training_capture::{ConsentLedger,ToolClass};
        use std::collections::BTreeMap;
        let proposal=||TrainingProposal{
            dataset:[4;32],source_revision:1,generation:1,registry:[2;32],recipient:[3;32],
            classes:BTreeMap::from([("fs.read".into(),ToolClass::Read)]),ttl_secs:60,
        };
        for (kind,tier) in [(PrincipalKind::Model,PermissionTier::Owner),(PrincipalKind::Human,PermissionTier::Maintainer)]{
            let (ctx,scope,store)=fixture(kind,tier)?;
            assert!(TrainingReview::begin(&ctx,scope.revision,store.root(),proposal(),|_,_,_|true).is_none());
        }
        let (ctx,scope,store)=fixture(PrincipalKind::Human,PermissionTier::Owner)?;
        assert!(TrainingReview::begin(&ctx,scope.revision,store.root(),proposal(),|_,_,_|false).is_none());
        for case in ["source-denied","swapped","generic","rejected","stale","approved"] {
            let (ctx,scope,store)=fixture(PrincipalKind::Human,PermissionTier::Owner)?;
            let review=TrainingReview::begin(&ctx,scope.revision,store.root(),proposal(),|_,_,_|true)
                .ok_or(TestError::Missing("training review"))?;
            let (request,_,_,_,digest)=review.scope();
            let request=request.clone();
            if case=="stale"{
                harw_knowledge::workbench::add_hypothesis(&store,&WorkbenchScope::Session(scope.session.as_str().to_owned()),&harw_knowledge::AgentId::new("operator"),"change",Timestamp::now()).map_err(map("update workbench"))?;
            }
            let decision=match case{"generic"=>ReviewDecision::Approved,"rejected"=>ReviewDecision::Rejected,_=>ReviewDecision::ApprovedOnce};
            let mut ledger=ConsentLedger::default();
            let returned=review.decide(&ctx,&request,if case=="swapped"{[8;32]}else{digest},decision,&mut ledger,|_,_,_|case!="source-denied");
            assert_eq!(returned.is_some(),case=="approved", "{case}");
            if let Some(binding)=returned{
                let (_tap,capture)=ledger.mount(&binding,8).map_err(|_|TestError::Missing("consent mount"))?;
                assert!(ledger.current(&binding,&capture));
            }
        }
        Ok(())
    }

    #[test]
    fn series_read_needs_separate_current_human_approval() -> TestResult {
        let (ctx, scope, store) = fixture(PrincipalKind::Model, PermissionTier::Owner)?;
        assert!(Review::begin_series_read(&ctx, scope, store.root()).is_none());
        for case in ["wrong-book", "generic", "rejected", "stale", "once"] {
            let (ctx, scope, store) = fixture(PrincipalKind::Human, PermissionTier::Owner)?;
            let session = scope.session.clone();
            let expected = scope.binding;
            let review = Review::begin_series_read(&ctx, scope, store.root())
                .ok_or(TestError::Missing("series review"))?;
            assert_eq!(review.payload["kind"], "workbench.paired-series-read.v1");
            let request = review.request().clone();
            let mut received = expected;
            if case == "wrong-book" { received[0] ^= 1; }
            if case == "stale" {
                harw_knowledge::workbench::add_hypothesis(&store,
                    &WorkbenchScope::Session(session.as_str().to_owned()),
                    &harw_knowledge::AgentId::new("operator"), "changed", Timestamp::now())
                    .map_err(map("update series review"))?;
            }
            let answer = match case {
                "generic" => ReviewDecision::Approved,
                "rejected" => ReviewDecision::Rejected,
                _ => ReviewDecision::ApprovedOnce,
            };
            let result = review.decide(&ctx, &request, received, answer, |p| p.matches(expected));
            assert_eq!(result == Some(true), case == "once");
        }
        Ok(())
    }

    #[test]
    fn paired_effect_requires_human_owner_and_exact_tenant() -> TestResult {
        for (kind, tier) in [
            (PrincipalKind::Model, PermissionTier::Owner),
            (PrincipalKind::Human, PermissionTier::Maintainer),
        ] {
            let (ctx, scope, store) = fixture(kind, tier)?;
            assert!(Review::begin(&ctx, scope, store.root()).is_none());
        }
        let (ctx, mut scope, store) = fixture(PrincipalKind::Human, PermissionTier::Owner)?;
        scope.tenant = TenantId::from_str("other");
        assert!(Review::begin(&ctx, scope, store.root()).is_none());
        Ok(())
    }

    #[test]
    fn paired_effect_rejects_swaps_replays_and_generic_approval() -> TestResult {
        for case in ["swapped", "generic", "already", "denied", "stale", "once"] {
            let (ctx, scope, store) = fixture(PrincipalKind::Human, PermissionTier::Owner)?;
            let session = scope.session.clone();
            let review = Review::begin(&ctx, scope, store.root()).ok_or(TestError::Missing("review"))?;
            let request = review.request().clone();
            if case == "already" {
                review.approvals.resolve(&session, &request, ReviewDecision::ApprovedOnce,
                    None, &review.record.actor, &SystemClock).map_err(map("prior approval"))?;
            }
            if case == "stale" {
                harw_knowledge::workbench::add_hypothesis(&store,
                    &WorkbenchScope::Session(session.as_str().to_owned()),
                    &harw_knowledge::AgentId::new("operator"), "change", Timestamp::now())
                    .map_err(map("update workbench"))?;
            }
            let decision = match case {
                "generic" => ReviewDecision::Approved,
                "denied" => ReviewDecision::Rejected,
                _ => ReviewDecision::ApprovedOnce,
            };
            let binding = if case == "swapped" { [8; 32] } else { [7; 32] };
            let mut ran = false;
            let result = review.decide(&ctx, &request, binding, decision, |proof| ran = proof.matches(binding));
            assert_eq!(ran, case == "once");
            assert_eq!(result.is_some(), ran);
        }
        Ok(())
    }
}
