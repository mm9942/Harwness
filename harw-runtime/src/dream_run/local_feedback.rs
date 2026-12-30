//! Optional own-project Dream feedback observation, bound to the actual
//! independent Dream job admission. The host chooses the policy and local
//! observer once; no model, slash command or live Memory turn can grant it.
use super::*;
use harw_memory::routing::mounted_facts::{LocalFactMountCustody,DreamFeedbackFeatures,DreamFeedbackRefusal,
    DREAM_FEEDBACK_MAX_ROWS};
use harw_types::ContentDigest;
use serde::Serialize;
use std::sync::atomic::{AtomicBool,Ordering};

#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct LocalDreamFeedbackProduct {
    pub owner:ContentDigest,
    pub release:ContentDigest,
    pub partition:ContentDigest,
}
#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub enum DreamFeedbackRequirement { Optional,Required }

#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct LocalDreamFeedbackPolicy {
    pub scope:ContentDigest,
    pub product:LocalDreamFeedbackProduct,
    pub max_rows:u16,
    pub requirement:DreamFeedbackRequirement,
}
impl LocalDreamFeedbackPolicy {
    pub(super) fn contract(&self)->Option<ContentDigest> {
        if [self.scope,self.product.owner,self.product.release,self.product.partition]
            .iter().any(|digest|digest.as_bytes()==&[0;32])
            || !(1..=DREAM_FEEDBACK_MAX_ROWS).contains(&usize::from(self.max_rows)) { return None; }
        ContentDigest::of_domain_stream("harw.dream.local-feedback-policy/v1",|writer|
            serde_json::to_writer(writer,self)).ok()
    }
}

/// Trusted local product entry, not a remote provider or DreamReasoner
/// text interface. It receives a typed job-bound source and no raw text.
/// No default observer or knowledge write is introduced by this trait.
pub trait LocalDreamFeedbackObserver:Send+Sync {
    fn product(&self)->LocalDreamFeedbackProduct;
    fn observe<'a>(&'a self,source:&'a DreamFeedbackJob<'_>)->DreamFuture<'a,Result<(),String>>;
}

pub(super) struct LocalDreamFeedbackOwner {
    pub(super) policy:LocalDreamFeedbackPolicy,
    pub(super) contract:ContentDigest,
    revoked:AtomicBool,
    observer:Arc<dyn LocalDreamFeedbackObserver>,
}

pub struct DreamJobFeedbackSnapshot {
    revision:ContentDigest,
    input:DreamFeedbackFeatures,
}
impl DreamJobFeedbackSnapshot {
    pub fn revision(&self)->ContentDigest { self.revision }
    pub fn input(&self)->&DreamFeedbackFeatures { &self.input }
}

/// Short-lived host source borrowing the actual active Dream job and exact
/// mount. It cannot be retained in a detached job or synthesized from IDs.
pub struct DreamFeedbackJob<'a> {
    host:&'a RuntimeDreamLauncher,
    fence:&'a DreamExecutionFence<'a>,
    owner:&'a LocalDreamFeedbackOwner,
    mount:LocalFactMountCustody,
    binding:ContentDigest,
}
impl DreamFeedbackJob<'_> {
    pub fn product(&self)->LocalDreamFeedbackProduct { self.owner.policy.product }
    pub fn remaining(&self)->Result<std::time::Duration,String> {
        if !self.current() { return Err("Lokale Traum-Beobachtung nicht aktuell".into()); }
        self.fence.remaining()
    }
    pub fn current(&self)->bool {
        !self.owner.revoked.load(Ordering::Acquire)
            && self.host.jobs.as_deref().is_some_and(|jobs|self.fence.owns_jobs(jobs))
            && self.fence.observation_binding()==Some(self.binding)
            && self.fence.observation_contract()==Some(self.owner.contract)
            && self.host.local_feedback_scope()==Some(self.owner.policy.scope)
            && self.owner.observer.product()==self.owner.policy.product
            && self.mount.is_current() && self.fence.ensure_current().is_ok()
    }
    pub fn read(&self)->Result<DreamJobFeedbackSnapshot,DreamFeedbackRefusal> {
        if !self.current() { return Err(DreamFeedbackRefusal::Denied); }
        let observation=self.mount.read_dream_feedback_features(usize::from(self.owner.policy.max_rows),
            ||self.current())?;
        let revision=ContentDigest::of_domain_stream("harw.dream.job-feedback-observation/v1",|writer|
            serde_json::to_writer(writer,&(self.binding,self.owner.contract,observation.revision())))
            .map_err(|_|DreamFeedbackRefusal::Unavailable)?;
        if !self.current() { return Err(DreamFeedbackRefusal::Changed); }
        Ok(DreamJobFeedbackSnapshot { revision,input:observation.features().clone() })
    }
    pub fn revalidate(&self,revision:ContentDigest)->bool {
        self.read().is_ok_and(|fresh|fresh.revision()==revision)
    }
}

impl RuntimeDreamLauncher {
    /// Resolve a current isolated owner scope for independent host policy
    /// selection. The configured profile, other projects, ordinary reader
    /// and remote storage scopes cannot enter this local path.
    pub fn local_feedback_scope(&self)->Option<ContentDigest> {
        let DreamScope::Part(context)=self.scope.as_ref()? else { return None; };
        let jobs=self.jobs.as_deref()?;
        recheck(context).ok()?;
        if !knowledge_matches(context,&self.knowledge) || !ledger_matches(context,jobs) { return None; }
        let part=session_store_part(context).ok()??;
        let origin=crate::project_memory::knowledge_origin(&crate::project_memory::write_origin(context));
        if !matches!(&origin,harw_knowledge::KnowledgeOrigin::Project(_))
            || self.knowledge.write_origin()!=&origin { return None; }
        let memory=&context.memory;
        let project=memory.project()?.as_str();
        let policy_revision=memory.policy_revision()?;
        let pin=ContentDigest::of_domain_stream("harw.dream.local-feedback-scope/v1",|writer|
            serde_json::to_writer(writer,&(memory.project_root(),project,part.as_str(),
                policy_revision,self.knowledge.root(),jobs.root(),&origin)))
            .ok()?;
        recheck(context).ok()?;
        Some(pin)
    }

    /// Independent host opt-in before launch. The actual Dream admission
    /// later pins the selected contract. No default, profile fallback,
    /// repeated in-prompt declaration or live Memory grant.
    pub fn with_local_feedback_observer(mut self,policy:LocalDreamFeedbackPolicy,
        observer:Arc<dyn LocalDreamFeedbackObserver>)->Result<Self,String> {
        let contract=policy.contract().ok_or("Ungültiger lokaler Traum-Beobachtungsvertrag")?;
        if self.local_feedback.is_some() || self.local_feedback_scope()!=Some(policy.scope)
            || observer.product()!=policy.product {
            return Err("Lokale Traum-Beobachtung nicht freigegeben".into());
        }
        self.local_feedback=Some(LocalDreamFeedbackOwner { policy,contract,revoked:AtomicBool::new(false),observer });
        Ok(self)
    }

    /// The feature owner can be revoked independently of the primary Dream.
    /// No replacement can silently reuse this installed policy.
    pub fn revoke_local_feedback_observer(&self) {
        if let Some(owner)=&self.local_feedback { owner.revoked.store(true,Ordering::Release); }
    }
}

pub(super) async fn observe(admitted:&AdmittedDream<'_>,fence:&DreamExecutionFence<'_>)->Result<(),String> {
    let Some(owner)=admitted.host.local_feedback.as_ref() else { return Ok(()); };
    fence.ensure_current()?;
    let result=async {
        let host=admitted.host;
        let DreamScope::Part(context)=host.scope.as_ref().ok_or("Traum-Quellbereich fehlt")?
            else { return Err("Fremde Traum-Quelle".to_owned()); };
        if owner.revoked.load(Ordering::Acquire) || admitted.part.is_none()
            || fence.observation_contract()!=Some(owner.contract)
            || !host.jobs.as_deref().is_some_and(|jobs|fence.owns_jobs(jobs))
            || host.local_feedback_scope()!=Some(owner.policy.scope) {
            return Err("Traum-Beobachtungsfreigabe verändert".into());
        }
        let binding=fence.observation_binding().ok_or("Traum-Job nicht aktuell")?;
        let root=context.project_home.memories_dir();
        let origin=crate::project_memory::fact_label(&crate::project_memory::write_origin(context))
            .ok_or("Traum-Faktursprung fehlt")?;
        let store=Arc::new(harw_memory::FactStore::open_existing(&root,harw_memory::FactScope::Project)
            .map_err(|_|"Traum-Faktquelle nicht verfügbar")?.with_origin(origin.clone()));
        let mount=LocalFactMountCustody::pin(store,&root,&origin).ok_or("Traum-Faktquelle nicht aktuell")?;
        let source=DreamFeedbackJob { host,fence,owner,mount,binding };
        if !source.current() { return Err("Traum-Beobachtungsfreigabe verändert".into()); }
        owner.observer.observe(&source).await?;
        if !source.current() { return Err("Traum-Beobachtungsfreigabe verändert".into()); }
        Ok(())
    }.await;
    // The local optional feature lane may decline while the original
    // Dream is still live. The original job and project-policy fence must
    // remain current even when the optional local cohort is unavailable.
    fence.ensure_current()?;
    match result {
        Ok(())=>Ok(()),
        Err(_) if owner.policy.requirement==DreamFeedbackRequirement::Optional=>{
            tracing::debug!("dream.local_feedback_observation_skipped");
            Ok(())
        }
        Err(_)=>Err("Erforderliche lokale Traum-Beobachtung nicht verfügbar".into()),
    }
}
