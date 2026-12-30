//! Independent live Dream owner for the exact Diary source. This does not
//! reuse the Fact/feedback owner, a Memory turn, a human operator review,
//! or a general provider prompt. Installation is trusted host-side only.

use super::*;
use super::local_diary_source::{DiarySourceSelection, DiarySourceSnapshot, LocalDiaryCustody};
use harw_knowledge::{AgentId, AgentRoleRef, KnowledgeOrigin};
use harw_knowledge::diary::density_projection::{
    DiaryDensityFeatures, DiaryDensitySelector, MAX_DIARY_PROJECTION_BYTES,
    MAX_DIARY_PROJECTION_ROWS, validate_selector,
};
use harw_types::ContentDigest;
use serde::Serialize;
use std::{sync::atomic::{AtomicBool, Ordering}, time::{Duration, Instant}};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LocalDiaryProduct {
    pub owner: ContentDigest,
    pub release: ContentDigest,
    pub partition: ContentDigest,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DiaryObservationRequirement { Optional, Required }

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiaryObservationLimits {
    pub slots: u16,
    pub max_millis: u32,
    pub max_rows: u16,
    pub max_bytes_per_file: usize,
}

impl DiaryObservationLimits {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=MAX_DIARY_PROJECTION_ROWS).contains(&self.max_rows)
            && (1..=MAX_DIARY_PROJECTION_BYTES).contains(&self.max_bytes_per_file)
    }
    fn within(self, reviewed:Self)->bool {
        self.valid() && reviewed.valid()
            && self.slots<=reviewed.slots && self.max_millis<=reviewed.max_millis
            && self.max_rows<=reviewed.max_rows && self.max_bytes_per_file<=reviewed.max_bytes_per_file
    }
}

/// Exact source role, agent and day are installed once by the trusted local
/// owner. Neither role text nor the artifact's grant alone is authorization.
/// The independently reviewed product and limits cannot be widened here.
#[derive(Clone, Serialize)]
pub struct LocalDiaryPolicy {
    pub scope: ContentDigest,
    pub product: LocalDiaryProduct,
    pub agent: AgentId,
    pub date: String,
    pub reader: AgentRoleRef,
    pub limits: DiaryObservationLimits,
    pub requirement: DiaryObservationRequirement,
}

impl LocalDiaryPolicy {
    fn contract(&self)->Option<ContentDigest> {
        if !self.limits.valid()
            || [self.scope,self.product.owner,self.product.release,self.product.partition]
                .iter().any(|digest|digest.as_bytes()==&[0;32]) { return None; }
        ContentDigest::of_domain_stream("harw.dream.local-diary-policy/v1", |writer|
            serde_json::to_writer(writer,self)).ok()
    }
}

/// Only a trusted local product implements this port. No default consumer,
/// model weight, knowledge write or learning is installed here.
pub trait LocalDiaryObserver: Send+Sync {
    fn product(&self)->LocalDiaryProduct;
    fn limits(&self)->DiaryObservationLimits;
    fn observe<'a>(&'a self,source:&'a DreamDiaryJob<'_>)->DreamFuture<'a,Result<(),String>>;
}

pub(super) struct LocalDiaryOwner {
    policy:LocalDiaryPolicy,
    pub(super) contract:ContentDigest,
    reviewed:DiaryObservationLimits,
    revoked:Arc<AtomicBool>,
    slots:Arc<Semaphore>,
    observer:Arc<dyn LocalDiaryObserver>,
}

pub struct DreamDiaryJob<'a> {
    host:&'a RuntimeDreamLauncher,
    fence:&'a DreamExecutionFence<'a>,
    owner:&'a LocalDiaryOwner,
    binding:ContentDigest,
    attempted:AtomicBool,
    delivered:AtomicBool,
}

impl<'job> DreamDiaryJob<'job> {
    pub fn product(&self)->LocalDiaryProduct { self.owner.policy.product }

    pub fn current(&self)->bool {
        !self.owner.revoked.load(Ordering::Acquire)
            && self.host.local_feedback_scope()==Some(self.owner.policy.scope)
            && self.owner.observer.product()==self.owner.policy.product
            && self.owner.observer.limits()==self.owner.reviewed
            && self.host.local_observation_contract().is_some_and(|contract|
                self.host.jobs.as_deref().is_some_and(|jobs|
                    self.fence.checked_observation_for(jobs,contract)==Some(self.binding)))
            && !self.owner.revoked.load(Ordering::Acquire)
    }

    /// The physical slot is acquired before any Diary path is opened.
    /// One actual job gets one attempt; no hidden queue or repeated probing
    /// can turn a denied source into an admitted one.
    pub fn reserve<'a>(&'a self,reviewed:DiaryObservationLimits)
        ->Result<DreamDiaryReservation<'a,'job>,String> {
        let denied=||"Lokale Diary-Beobachtung nicht verfügbar".to_owned();
        if reviewed!=self.owner.reviewed || !self.owner.policy.limits.within(reviewed)
            || !self.current() || self.attempted.swap(true,Ordering::AcqRel) { return Err(denied()); }
        let limits=self.owner.policy.limits;
        let remaining=self.fence.remaining().map_err(|_|denied())?;
        let deadline=Instant::now().checked_add(remaining.min(Duration::from_millis(u64::from(limits.max_millis))))
            .ok_or_else(denied)?;
        let permit=Arc::clone(&self.owner.slots).try_acquire_owned().map_err(|_|denied())?;
        let state=Arc::new(DiaryComputeState { deadline,aborted:AtomicBool::new(false),
            revoked:Arc::clone(&self.owner.revoked) });
        let KnowledgeOrigin::Project(project)=self.host.knowledge.write_origin() else { return Err(denied()); };
        let selection=DiarySourceSelection {
            binding:self.binding,agent:self.owner.policy.agent.clone(),date:self.owner.policy.date.clone(),
            project:project.clone(),reader:self.owner.policy.reader.clone(),
            max_rows:limits.max_rows,max_bytes_per_file:limits.max_bytes_per_file,
        };
        let live=||state.live() && self.current() && state.live();
        let mount=LocalDiaryCustody::pin(self.host.knowledge.root(),selection,||live()).map_err(|_|denied())?;
        let snapshot=mount.read(||live()).map_err(|_|denied())?;
        if !live() { return Err(denied()); }
        Ok(DreamDiaryReservation { source:self,state,mount,snapshot,permit:Some(permit) })
    }
}

struct DiaryComputeState {
    deadline:Instant,
    aborted:AtomicBool,
    revoked:Arc<AtomicBool>,
}
impl DiaryComputeState {
    fn live(&self)->bool {
        !self.aborted.load(Ordering::Acquire) && !self.revoked.load(Ordering::Acquire)
            && Instant::now()<self.deadline
    }
}

/// Noncloneable permit stays with the actual worker until it cleans up,
/// even if the original task is dropped or the grant is revoked.
pub struct DreamDiaryComputeLease {
    state:Arc<DiaryComputeState>,
    _permit:OwnedSemaphorePermit,
}
impl DreamDiaryComputeLease {
    pub fn is_live(&self)->bool { self.state.live() }
    pub fn abort_probe(&self)->impl Fn()->bool+Send+Sync+'static {
        let state=Arc::clone(&self.state);
        move || !state.live()
    }
}

pub struct DreamDiaryReservation<'a,'job> {
    source:&'a DreamDiaryJob<'job>,
    state:Arc<DiaryComputeState>,
    mount:LocalDiaryCustody,
    snapshot:DiarySourceSnapshot,
    permit:Option<OwnedSemaphorePermit>,
}
impl DreamDiaryReservation<'_, '_> {
    pub fn revision(&self)->ContentDigest { self.snapshot.revision }
    pub fn input(&self)->&DiaryDensityFeatures { &self.snapshot.input }
    pub fn deadline(&self)->Instant { self.state.deadline }
    pub fn live(&self)->bool { self.state.live() && self.source.current() && self.state.live() }
    pub fn cancel(&self) { self.state.aborted.store(true,Ordering::Release); }
    pub fn current(&self)->bool {
        self.live() && self.mount.read(||self.live()).is_ok_and(|fresh|
            fresh.revision==self.snapshot.revision && fresh.input==self.snapshot.input) && self.live()
    }
    pub fn take_compute(&mut self)->Option<DreamDiaryComputeLease> {
        if !self.live() { return None; }
        Some(DreamDiaryComputeLease { state:Arc::clone(&self.state),_permit:self.permit.take()? })
    }
    pub fn accepts(&self,lease:&DreamDiaryComputeLease)->bool {
        Arc::ptr_eq(&self.state,&lease.state) && self.current()
    }
    /// Called only after the actual local consumer accepted its result.
    /// An observer returning Ok without this exact original lease and
    /// source readback does not satisfy a required Diary observation.
    pub fn finish(&self,lease:DreamDiaryComputeLease)->Result<(),String> {
        if !self.accepts(&lease) || self.source.delivered.swap(true,Ordering::AcqRel) {
            return Err("Diary-Beobachtung nicht aktuell".into());
        }
        Ok(())
    }
}
impl Drop for DreamDiaryReservation<'_, '_> {
    fn drop(&mut self) { self.cancel(); }
}

impl RuntimeDreamLauncher {
    pub fn with_local_diary_observer(mut self,policy:LocalDiaryPolicy,
        observer:Arc<dyn LocalDiaryObserver>)->Result<Self,String> {
        let denied=||"Lokale Diary-Beobachtung nicht freigegeben".to_owned();
        let contract=policy.contract().ok_or_else(denied)?;
        let reviewed=observer.limits();
        if self.local_diary.is_some() || self.local_feedback_scope()!=Some(policy.scope)
            || observer.product()!=policy.product || !policy.limits.within(reviewed) { return Err(denied()); }
        let KnowledgeOrigin::Project(project)=self.knowledge.write_origin() else { return Err(denied()); };
        validate_selector(&DiaryDensitySelector {
            agent:&policy.agent,date:&policy.date,project,reader_role:&policy.reader,
            max_rows:policy.limits.max_rows,max_bytes_per_file:policy.limits.max_bytes_per_file,
        }).map_err(|_|denied())?;
        let slots=Arc::new(Semaphore::new(usize::from(policy.limits.slots)));
        self.local_diary=Some(LocalDiaryOwner { policy,contract,reviewed,slots,
            revoked:Arc::new(AtomicBool::new(false)),observer });
        Ok(self)
    }
    pub fn revoke_local_diary_observer(&self) {
        if let Some(owner)=&self.local_diary { owner.revoked.store(true,Ordering::Release); }
    }
}

pub(super) async fn observe(admitted:&AdmittedDream<'_>,fence:&DreamExecutionFence<'_>)->Result<(),String> {
    let host=admitted.host;
    let Some(owner)=host.local_diary.as_ref() else { return Ok(()); };
    fence.ensure_current()?;
    let result=async {
        if admitted.part.is_none() || owner.revoked.load(Ordering::Acquire)
            || host.local_feedback_scope()!=Some(owner.policy.scope) {
            return Err("Diary-Beobachtung nicht freigegeben".to_owned());
        }
        let contract=host.local_observation_contract().ok_or("Traum-Beobachtungsvertrag fehlt")?;
        let binding=fence.checked_observation_for(host.jobs.as_deref().ok_or("Traum-Ledger fehlt")?,contract)
            .ok_or("Traum-Job nicht aktuell")?;
        let source=DreamDiaryJob {host,fence,owner,binding,
            attempted:AtomicBool::new(false),delivered:AtomicBool::new(false)};
        if !source.current() { return Err("Diary-Beobachtung nicht aktuell".into()); }
        owner.observer.observe(&source).await?;
        if !source.current() || !source.delivered.load(Ordering::Acquire) {
            return Err("Diary-Beobachtung nicht belegt".into());
        }
        Ok(())
    }.await;
    fence.ensure_current()?;
    match result {
        Ok(())=>Ok(()),
        Err(_) if owner.policy.requirement==DiaryObservationRequirement::Optional=>{
            tracing::debug!("dream.local_diary_observation_skipped");
            Ok(())
        }
        Err(_)=>Err("Erforderliche lokale Diary-Beobachtung nicht verfügbar".into()),
    }
}
