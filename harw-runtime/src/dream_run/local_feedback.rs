//! Optional own-project Dream feedback observation, bound to the actual
//! independent Dream job admission. The host chooses the policy and local
//! observer once; no model, slash command or live Memory turn can grant it.
use super::*;
use harw_memory::routing::mounted_facts::{LocalFactMountCustody,DreamFeedbackFeatures,DreamFeedbackRefusal,
    DREAM_FEEDBACK_MAX_ROWS};
use harw_types::ContentDigest;
use serde::Serialize;
use std::{sync::atomic::{AtomicBool,Ordering},time::{Duration,Instant}};
use tokio::sync::{OwnedSemaphorePermit,Semaphore};

#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct LocalDreamFeedbackProduct {
    pub owner:ContentDigest,
    pub release:ContentDigest,
    pub partition:ContentDigest,
}
#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub enum DreamFeedbackRequirement { Optional,Required }

/// Independent resource limits from the reviewed local product. The
/// installed host policy and actual Dream job may only narrow them.
#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct DreamFeedbackLimits {
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
}
impl DreamFeedbackLimits {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=DREAM_FEEDBACK_MAX_ROWS).contains(&usize::from(self.max_rows))
    }
    fn within(self,reviewed:Self)->bool {
        self.valid() && reviewed.valid() && self.slots<=reviewed.slots
            && self.max_millis<=reviewed.max_millis && self.max_rows<=reviewed.max_rows
    }
}

#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct LocalDreamFeedbackPolicy {
    pub scope:ContentDigest,
    pub product:LocalDreamFeedbackProduct,
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
    pub requirement:DreamFeedbackRequirement,
}
impl LocalDreamFeedbackPolicy {
    pub fn limits(self)->DreamFeedbackLimits {
        DreamFeedbackLimits { slots:self.slots,max_millis:self.max_millis,max_rows:self.max_rows }
    }
    pub(super) fn contract(&self)->Option<ContentDigest> {
        if [self.scope,self.product.owner,self.product.release,self.product.partition]
            .iter().any(|digest|digest.as_bytes()==&[0;32])
            || !self.limits().valid() { return None; }
        ContentDigest::of_domain_stream("harw.dream.local-feedback-policy/v2",|writer|
            serde_json::to_writer(writer,self)).ok()
    }
}

/// Trusted local product entry, not a remote provider or DreamReasoner
/// text interface. It receives a typed job-bound source and no raw text.
/// No default observer or knowledge write is introduced by this trait.
pub trait LocalDreamFeedbackObserver:Send+Sync {
    fn product(&self)->LocalDreamFeedbackProduct;
    fn limits(&self)->DreamFeedbackLimits;
    fn observe<'a>(&'a self,source:&'a DreamFeedbackJob<'_>)->DreamFuture<'a,Result<(),String>>;
}

pub(super) struct LocalDreamFeedbackOwner {
    pub(super) policy:LocalDreamFeedbackPolicy,
    pub(super) contract:ContentDigest,
    reviewed:DreamFeedbackLimits,
    revoked:Arc<AtomicBool>,
    slots:Arc<Semaphore>,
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
impl<'job> DreamFeedbackJob<'job> {
    pub fn product(&self)->LocalDreamFeedbackProduct { self.owner.policy.product }
    pub fn remaining(&self)->Result<Duration,String> {
        if !self.current() { return Err("Lokale Traum-Beobachtung nicht aktuell".into()); }
        self.fence.remaining()
    }
    pub fn current(&self)->bool {
        !self.owner.revoked.load(Ordering::Acquire)
            && self.host.local_feedback_scope()==Some(self.owner.policy.scope)
            && self.owner.observer.product()==self.owner.policy.product
            && self.owner.observer.limits()==self.owner.reviewed
            && self.mount.is_current()
            && self.host.jobs.as_deref().is_some_and(|jobs|
                self.host.local_observation_contract().is_some_and(|contract|
                    self.fence.checked_observation_for(jobs,contract)==Some(self.binding)))
            && !self.owner.revoked.load(Ordering::Acquire)
    }

    fn read_current(&self,mut extra:impl FnMut()->bool)->Result<DreamJobFeedbackSnapshot,DreamFeedbackRefusal> {
        let mut live=|| extra() && self.current() && extra();
        if !live() { return Err(DreamFeedbackRefusal::Denied); }
        let observation=self.mount.read_dream_feedback_features(usize::from(self.owner.policy.max_rows),
            &mut live)?;
        let revision=ContentDigest::of_domain_stream("harw.dream.job-feedback-observation/v1",|writer|
            serde_json::to_writer(writer,&(self.binding,self.owner.contract,observation.revision())))
            .map_err(|_|DreamFeedbackRefusal::Unavailable)?;
        if !live() { return Err(DreamFeedbackRefusal::Changed); }
        Ok(DreamJobFeedbackSnapshot { revision,input:observation.features().clone() })
    }

    pub fn read(&self)->Result<DreamJobFeedbackSnapshot,DreamFeedbackRefusal> {
        self.read_current(||true)
    }
    pub fn revalidate(&self,revision:ContentDigest)->bool {
        self.read().is_ok_and(|fresh|fresh.revision()==revision)
    }

    /// The installed local pool is physically reserved before reading the
    /// selected cohort. A reviewed budget is not itself a source grant.
    pub fn reserve<'a>(&'a self,reviewed:DreamFeedbackLimits)
        ->Result<DreamFeedbackReservation<'a,'job>,DreamComputeRefusal> {
        if reviewed!=self.owner.reviewed || !self.owner.policy.limits().within(reviewed) {
            return Err(DreamComputeRefusal::Denied);
        }
        let started=Instant::now();
        let remaining=self.remaining().map_err(|_|DreamComputeRefusal::Stale)?;
        let deadline=started.checked_add(remaining.min(Duration::from_millis(u64::from(self.owner.policy.max_millis))))
            .ok_or(DreamComputeRefusal::Stale)?;
        let permit=Arc::clone(&self.owner.slots).try_acquire_owned().map_err(|_|DreamComputeRefusal::Busy)?;
        let state=Arc::new(DreamComputeState { deadline,aborted:AtomicBool::new(false),
            revoked:Arc::clone(&self.owner.revoked) });
        let snapshot=self.read_current(||state.live()).map_err(DreamComputeRefusal::Source)?;
        if !state.live() || !self.current() { return Err(DreamComputeRefusal::Stale); }
        Ok(DreamFeedbackReservation { source:self,state,snapshot,permit:Some(permit) })
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DreamComputeRefusal { Denied,Stale,Busy,Source(DreamFeedbackRefusal) }

struct DreamComputeState {
    deadline:Instant,
    aborted:AtomicBool,
    revoked:Arc<AtomicBool>,
}
impl DreamComputeState {
    fn live(&self)->bool {
        !self.aborted.load(Ordering::Acquire) && !self.revoked.load(Ordering::Acquire) && Instant::now()<self.deadline
    }
}

/// Non-cloneable physical permit moved into the actual CPU worker. It is
/// returned only after engine cleanup. The original source remains with
/// the actual Dream job, never in the worker.
pub struct DreamFeedbackComputeLease {
    state:Arc<DreamComputeState>,
    _permit:OwnedSemaphorePermit,
}
impl DreamFeedbackComputeLease {
    pub fn is_live(&self)->bool { self.state.live() }
    pub fn abort_probe(&self)->impl Fn()->bool+Send+Sync+'static {
        let state=Arc::clone(&self.state);
        move || !state.live()
    }
}

/// An original admitted Dream observation and owned slot. Dropping this
/// owner signals cancellation but cannot release a physical worker permit
/// before the worker itself actually cleans up.
pub struct DreamFeedbackReservation<'a,'job> {
    source:&'a DreamFeedbackJob<'job>,
    state:Arc<DreamComputeState>,
    snapshot:DreamJobFeedbackSnapshot,
    permit:Option<OwnedSemaphorePermit>,
}
impl DreamFeedbackReservation<'_, '_> {
    pub fn revision(&self)->ContentDigest { self.snapshot.revision() }
    pub fn input(&self)->&DreamFeedbackFeatures { self.snapshot.input() }
    pub fn deadline(&self)->Instant { self.state.deadline }
    /// Lightweight live job/policy check; exact cohort readback is separate.
    pub fn live(&self)->bool { self.state.live() && self.source.current() && self.state.live() }
    pub fn cancel(&self) { self.state.aborted.store(true,Ordering::Release); }
    pub fn current(&self)->bool {
        self.live() && self.source.read_current(||self.state.live())
            .is_ok_and(|fresh|fresh.revision()==self.snapshot.revision()) && self.live()
    }
    pub fn take_compute(&mut self)->Option<DreamFeedbackComputeLease> {
        if !self.live() { return None; }
        Some(DreamFeedbackComputeLease { state:Arc::clone(&self.state),_permit:self.permit.take()? })
    }
    pub fn accepts(&self,lease:&DreamFeedbackComputeLease)->bool {
        Arc::ptr_eq(&self.state,&lease.state) && self.current()
    }
}
impl Drop for DreamFeedbackReservation<'_, '_> {
    fn drop(&mut self) { self.cancel(); }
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
        let reviewed=observer.limits();
        if self.local_feedback.is_some() || self.local_feedback_scope()!=Some(policy.scope)
            || observer.product()!=policy.product || !policy.limits().within(reviewed) {
            return Err("Lokale Traum-Beobachtung nicht freigegeben".into());
        }
        self.local_feedback=Some(LocalDreamFeedbackOwner { policy,contract,reviewed,
            revoked:Arc::new(AtomicBool::new(false)),slots:Arc::new(Semaphore::new(usize::from(policy.slots))),observer });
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
            || host.local_feedback_scope()!=Some(owner.policy.scope) {
            return Err("Traum-Beobachtungsfreigabe verändert".into());
        }
        let contract=host.local_observation_contract().ok_or("Traum-Beobachtungsvertrag fehlt")?;
        let binding=fence.checked_observation_for(host.jobs.as_deref().ok_or("Traum-Ledger fehlt")?,contract)
            .ok_or("Traum-Job nicht aktuell")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dream_budget_can_only_narrow_and_contract_binds_all_ceilings() {
        let reviewed=DreamFeedbackLimits { slots:2,max_millis:500,max_rows:64 };
        let narrow=DreamFeedbackLimits { slots:1,max_millis:499,max_rows:63 };
        assert!(narrow.within(reviewed));
        assert!(!DreamFeedbackLimits { slots:3,..narrow }.within(reviewed));
        assert!(!DreamFeedbackLimits { max_millis:501,..narrow }.within(reviewed));
        assert!(!DreamFeedbackLimits { max_rows:65,..narrow }.within(reviewed));
        let policy=LocalDreamFeedbackPolicy { scope:ContentDigest::of(b"scope"),
            product:LocalDreamFeedbackProduct { owner:ContentDigest::of(b"owner"),
                release:ContentDigest::of(b"release"),partition:ContentDigest::of(b"partition") },
            slots:1,max_millis:499,max_rows:63,requirement:DreamFeedbackRequirement::Optional };
        assert_ne!(policy.contract(),LocalDreamFeedbackPolicy { max_rows:62,..policy }.contract());
        assert_ne!(policy.contract(),LocalDreamFeedbackPolicy { slots:2,..policy }.contract());
        assert_ne!(policy.contract(),LocalDreamFeedbackPolicy { max_millis:498,..policy }.contract());
        assert!(LocalDreamFeedbackPolicy { max_rows:0,..policy }.contract().is_none());
    }
    #[test]
    fn revoked_worker_keeps_physical_slot_until_destruction() {
        let slots=Arc::new(Semaphore::new(1));
        let state=Arc::new(DreamComputeState { deadline:Instant::now()+Duration::from_secs(5),
            aborted:AtomicBool::new(false),revoked:Arc::new(AtomicBool::new(false)) });
        let lease=DreamFeedbackComputeLease { state:Arc::clone(&state),_permit:Arc::clone(&slots).try_acquire_owned().unwrap() };
        let abort=lease.abort_probe();
        assert!(!abort());
        assert!(Arc::clone(&slots).try_acquire_owned().is_err());
        state.aborted.store(true,Ordering::Release);
        assert!(abort());
        assert!(Arc::clone(&slots).try_acquire_owned().is_err());
        drop(lease);
        assert!(Arc::clone(&slots).try_acquire_owned().is_ok());
    }
}
