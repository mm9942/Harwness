//! Original-session local Workbench density source owner. Independent of
//! FactStore/Diary and remote/profile reads. Merely creating a runtime
//! registers a dormant revision tracker, not a local model or source grant.
use harw_home::{ResolvedHomeContext,ProjectMemoryState};
use harw_knowledge::{KnowledgeOrigin,KnowledgeStore,OriginProjectId};
use harw_registry_defaults::workbench_tools::WorkbenchDensityDeliveryTracker;
use harw_types::{ContentDigest,ItemId,SessionId};
use std::{path::PathBuf,sync::{Arc,atomic::{AtomicU8,Ordering}}};

pub(super) struct LocalWorkbenchRoot {
    context:Arc<ResolvedHomeContext>,
    sessions_root:PathBuf,
    session:SessionId,
    store:Arc<KnowledgeStore>,
    tracker:Arc<WorkbenchDensityDeliveryTracker>,
    generation:ItemId,
    phase:AtomicU8,
}
impl LocalWorkbenchRoot {
    pub(super) fn prepare(context:Arc<ResolvedHomeContext>,sessions_root:PathBuf,
        session:SessionId,store:Arc<KnowledgeStore>)->Option<Self> {
        let project=OriginProjectId::parse(context.memory.project()?.as_str())?;
        if store.write_origin()!=&KnowledgeOrigin::Project(project.clone()) { return None; }
        let tracker=Arc::new(WorkbenchDensityDeliveryTracker::new(session.clone(),project));
        let root=Self {context,sessions_root,session,store,tracker,
            generation:ItemId::new(),phase:AtomicU8::new(0)};
        root.checked_revision()?;
        Some(root)
    }
    pub(super) fn tracker(&self)->Arc<WorkbenchDensityDeliveryTracker> { Arc::clone(&self.tracker) }
    pub(super) fn activate_issued(&self) {
        if self.checked_revision().is_some() {
            let _=self.phase.compare_exchange(0,1,Ordering::AcqRel,Ordering::Acquire);
        }
    }
    pub(super) fn close(&self) {
        self.phase.store(2,Ordering::Release);
        self.tracker.revoke();
    }
    pub(super) fn current_revision(&self)->Option<ContentDigest> {
        if self.phase.load(Ordering::Acquire)!=1 { return None; }
        let revision=self.checked_revision()?;
        (self.phase.load(Ordering::Acquire)==1).then_some(revision)
    }
    fn checked_revision(&self)->Option<ContentDigest> {
        use harw_memory::{PartId,PartState,ProjectPartStore};
        let memory=&self.context.memory;
        memory.recheck_pinned_policy().ok()?;
        if memory.state()!=ProjectMemoryState::Isolated || !memory.reads().sources.is_empty() { return None; }
        let layout=memory.part_layout()?;
        let part=memory.part()?;
        let project=memory.project()?;
        let origin=OriginProjectId::parse(project.as_str())?;
        if layout.knowledge!=self.store.root() || self.store.write_origin()!=&KnowledgeOrigin::Project(origin.clone())
            || !self.tracker.project_matches(&origin) || !self.tracker.session_matches(&self.session) {
            return None;
        }
        let session_current=|| {
            harw_session_store::session_part(&self.sessions_root,&self.session)
                .ok().flatten().is_some_and(|actual|actual.as_str()==part.as_str())
                && matches!(harw_session_store::TranscriptStore::new(&self.sessions_root)
                    .catalog_session_purpose(&self.session),Ok(None))
                && matches!(crate::project_memory::has_released_reads(&self.context.profile_dir,
                    Some(&layout.root),&self.session),Ok(false))
        };
        if !session_current() { return None; }
        let parts=ProjectPartStore::new(layout.root.parent()?);
        let id=PartId::parse(part.as_str()).ok()?;
        let record=parts.load(&id).ok()??;
        if parts.part_dir(&id)!=layout.root || record.part()!=&id || record.state()!=PartState::Active
            || record.project().as_str()!=project.as_str() || !record.bound_sessions().contains(self.session.as_str()) {
            return None;
        }
        let policy_revision=memory.policy_revision()?;
        let revision=ContentDigest::of_domain_stream("harw.workbench.local-root-source/v1",|writer|
            serde_json::to_writer(writer,&(&self.generation,&self.session,project.as_str(),memory.project_root(),
                policy_revision,part.as_str(),record.revision(),&self.sessions_root,self.store.root()))).ok()?;
        if parts.load(&id).ok()??!=record || !session_current() { return None; }
        memory.recheck_pinned_policy().ok()?;
        Some(revision)
    }
}

use super::RuntimeAssembly;
use crate::local_workbench_source::{LocalWorkbenchCustody,WorkbenchSourceSelection};
use harw_core::turn_loop::accepted_context::{AcceptedContextPort,AcceptedContextWork};
use harw_knowledge::{AgentId,workbench::density_projection::{WorkbenchDensityFeatures,WorkbenchDensitySelector,
    WorkbenchDensitySnapshot,validate_selector,MAX_WORKBENCH_DENSITY_BYTES,MAX_WORKBENCH_DENSITY_ROWS}};
use harw_registry_defaults::workbench_tools::WorkbenchDensityDelivery;
use harw_types::TurnId;
use serde::Serialize;
use std::{sync::{Mutex,atomic::AtomicBool},time::{Duration,Instant}};
use tokio::sync::{OwnedSemaphorePermit,Semaphore,mpsc};

#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct LocalWorkbenchProductPin {
    pub owner:ContentDigest,
    pub release:ContentDigest,
    pub partition:ContentDigest,
}
#[derive(Clone,Copy,PartialEq,Eq,Serialize)]
pub struct LocalWorkbenchDensityLimits {
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
    pub max_bytes_per_file:usize,
}
impl LocalWorkbenchDensityLimits {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=MAX_WORKBENCH_DENSITY_ROWS).contains(&self.max_rows)
            && (1..=MAX_WORKBENCH_DENSITY_BYTES).contains(&self.max_bytes_per_file)
    }
    fn within(self,reviewed:Self)->bool {
        self.valid() && reviewed.valid() && self.slots<=reviewed.slots && self.max_millis<=reviewed.max_millis
            && self.max_rows<=reviewed.max_rows && self.max_bytes_per_file<=reviewed.max_bytes_per_file
    }
}

/// Trusted local owner policy, not a tool/JSON/model argument. The full
/// exact session projection is separately allowed even when the ordinary
/// context fragment was truncated. Author IDs are expected ownership
/// metadata, not permission to read an arbitrary file or another session.
#[derive(Clone,Serialize)]
pub struct LocalWorkbenchDensityPolicy {
    pub scope:ContentDigest,
    pub product:LocalWorkbenchProductPin,
    pub manifest_author:AgentId,
    pub hypotheses_author:AgentId,
    pub allow_complete_projection:bool,
    pub limits:LocalWorkbenchDensityLimits,
}
impl LocalWorkbenchDensityPolicy {
    fn valid(&self)->bool {
        self.allow_complete_projection && self.limits.valid()
            && [self.scope,self.product.owner,self.product.release,self.product.partition]
                .iter().all(|d|d.as_bytes()!=&[0;32])
    }
    fn digest(&self)->Option<ContentDigest> {
        self.valid().then_some(())?;
        ContentDigest::of_domain_stream("harw.workbench.local-density-policy/v1",|writer|
            serde_json::to_writer(writer,self)).ok()
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum LocalWorkbenchDensityRefusal { Disabled,Denied,Busy,Stale,Unavailable }

pub(super) struct LocalWorkbenchGate {
    policy:LocalWorkbenchDensityPolicy,
    contract:ContentDigest,
    slots:Arc<Semaphore>,
    revoked:AtomicBool,
    attempted:Mutex<Option<(TurnId,ItemId)>>,
}
impl LocalWorkbenchGate {
    fn live(&self)->bool { !self.revoked.load(Ordering::Acquire) }
    fn revoke(&self) { self.revoked.store(true,Ordering::Release); }
    fn once(&self,work:&AcceptedContextWork)->Result<(),LocalWorkbenchDensityRefusal> {
        let mut attempted=self.attempted.try_lock().map_err(|_|LocalWorkbenchDensityRefusal::Busy)?;
        let key=(work.turn_id().clone(),work.round_id().clone());
        if attempted.as_ref()==Some(&key) { return Err(LocalWorkbenchDensityRefusal::Busy); }
        *attempted=Some(key);
        Ok(())
    }
}

/// Independently checked Workbench owner attached to the exact shared
/// original-root mailbox. Merely holding the common ticket never grants
/// this lane. Independent CPU pools can narrow the original deadline.
pub struct LocalWorkbenchResponsePort {
    core:Arc<AcceptedContextPort>,
    gate:Arc<LocalWorkbenchGate>,
    scope:ContentDigest,
    source:ContentDigest,
}
impl LocalWorkbenchResponsePort {
    pub fn turn_port(&self)->Arc<AcceptedContextPort> { Arc::clone(&self.core) }
    pub fn product_pin(&self)->LocalWorkbenchProductPin { self.gate.policy.product }
}

#[derive(Clone,Copy,PartialEq,Eq)]
struct AcceptedWorkbenchWitness {
    selected:ContentDigest,
    turn:ContentDigest,
}
struct ComputeState {
    gate:Arc<LocalWorkbenchGate>,
    deadline:Instant,
    cancelled:AtomicBool,
    original_abort:Arc<dyn Fn()->bool+Send+Sync>,
}
impl ComputeState {
    fn live(&self)->bool {
        self.gate.live() && !self.cancelled.load(Ordering::Acquire)
            && Instant::now()<self.deadline && !(self.original_abort)()
    }
}

/// Owned physical slot, retained through real worker cleanup even if the
/// original root is cancelled, the reservation is dropped, or a new turn
/// begins. No source identifiers or authority are carried into inference.
pub struct LocalWorkbenchComputeLease {
    state:Arc<ComputeState>,
    _permit:OwnedSemaphorePermit,
}
impl LocalWorkbenchComputeLease {
    pub fn is_live(&self)->bool { self.state.live() }
    pub fn abort_probe(&self)->impl Fn()->bool+Send+Sync+'static {
        let state=Arc::clone(&self.state);
        move || !state.live()
    }
}

/// Borrow the single original accepted event. The host can fan out
/// independent lane reservations while retaining that noncloneable event.
/// The worker itself receives only anonymous features and physical lease.
pub struct LocalWorkbenchReservation<'a> {
    assembly:&'a RuntimeAssembly,
    port:&'a LocalWorkbenchResponsePort,
    work:&'a AcceptedContextWork,
    witness:AcceptedWorkbenchWitness,
    custody:LocalWorkbenchCustody,
    snapshot:WorkbenchDensitySnapshot,
    revision:ContentDigest,
    state:Arc<ComputeState>,
    permit:Option<OwnedSemaphorePermit>,
}
impl LocalWorkbenchReservation<'_> {
    pub fn revision(&self)->ContentDigest { self.revision }
    pub fn features(&self)->&WorkbenchDensityFeatures { self.snapshot.features() }
    pub fn deadline(&self)->Instant { self.state.deadline }
    pub fn live(&self)->bool {
        self.state.live() && self.assembly.accepted_workbench_witness(self.port,self.work)==Some(self.witness)
            && self.state.live()
    }
    pub fn cancel(&self) { self.state.cancelled.store(true,Ordering::Release); }
    pub fn current(&self)->bool {
        self.live() && self.custody.read(||self.live()).is_ok_and(|fresh|
            fresh.revision()==self.snapshot.revision() && fresh.features()==self.snapshot.features()) && self.live()
    }
    pub fn take_compute(&mut self)->Option<LocalWorkbenchComputeLease> {
        if !self.live() { return None; }
        Some(LocalWorkbenchComputeLease {state:Arc::clone(&self.state),_permit:self.permit.take()?})
    }
    pub fn accepts(&self,lease:&LocalWorkbenchComputeLease)->bool {
        Arc::ptr_eq(&self.state,&lease.state) && self.current()
    }
    pub fn finish(self,lease:LocalWorkbenchComputeLease)->Result<(),LocalWorkbenchDensityRefusal> {
        if !self.accepts(&lease) { return Err(LocalWorkbenchDensityRefusal::Stale); }
        Ok(())
    }
}
impl Drop for LocalWorkbenchReservation<'_> {
    fn drop(&mut self) { self.cancel(); }
}

impl RuntimeAssembly {
    pub fn local_workbench_density_policy_scope(&self)->Option<ContentDigest> {
        self.local_context_ledger.as_ref()?;
        let root=self.local_workbench_root.as_ref()?;
        let source=root.current_revision()?;
        let memory=&self.home_context.memory;
        if !self.sandbox.permissions().contains(harw_authority::Permission::ReadWorkspace)
            || self.sandbox.workspace().canonical_root()!=memory.project_root() { return None; }
        let part=memory.part()?;
        let policy_revision=memory.policy_revision()?;
        let scope=ContentDigest::of_domain_stream("harw.workbench.local-density-scope/v1",|writer|
            serde_json::to_writer(writer,&(source,&self.spec.principal,memory.project_root(),
                part.as_str(),policy_revision))).ok()?;
        (root.current_revision()==Some(source)).then_some(scope)
    }

    /// The original issued root's trusted host selects this policy once.
    /// No default, project file, model input, Diary/Dream or Memory grant
    /// installs a Workbench density owner. Close and revoke are terminal.
    pub fn install_local_workbench_density_policy(&self,policy:LocalWorkbenchDensityPolicy)
        ->Result<(),LocalWorkbenchDensityRefusal> {
        let root=self.local_workbench_root.as_ref().ok_or(LocalWorkbenchDensityRefusal::Disabled)?;
        let contract=policy.digest().ok_or(LocalWorkbenchDensityRefusal::Denied)?;
        let scope=policy.scope;
        if self.local_workbench_density_policy_scope()!=Some(scope) { return Err(LocalWorkbenchDensityRefusal::Denied); }
        let KnowledgeOrigin::Project(project)=root.store.write_origin() else { return Err(LocalWorkbenchDensityRefusal::Denied); };
        validate_selector(&WorkbenchDensitySelector {
            session:self.root_session_id.as_str(),project,manifest_author:&policy.manifest_author,
            hypotheses_author:&policy.hypotheses_author,max_rows:policy.limits.max_rows,
            max_bytes_per_file:policy.limits.max_bytes_per_file,
        }).map_err(|_|LocalWorkbenchDensityRefusal::Denied)?;
        let slots=Arc::new(Semaphore::new(usize::from(policy.limits.slots)));
        let gate=Arc::new(LocalWorkbenchGate { policy,contract,slots,revoked:AtomicBool::new(false),
            attempted:Mutex::new(None) });
        self.local_workbench_gate.set(Some(Arc::clone(&gate))).map_err(|_|LocalWorkbenchDensityRefusal::Denied)?;
        if !gate.live() || self.local_workbench_density_policy_scope()!=Some(scope)
            || !root.tracker.activate() || !gate.live() || self.local_workbench_density_policy_scope()!=Some(scope) {
            gate.revoke();root.tracker.revoke();return Err(LocalWorkbenchDensityRefusal::Stale);
        }
        Ok(())
    }
    pub fn revoke_local_workbench_density_policy(&self) {
        let _=self.local_workbench_gate.set(None);
        if let Some(Some(gate))=self.local_workbench_gate.get() { gate.revoke(); }
        if let Some(root)=&self.local_workbench_root { root.tracker.revoke(); }
    }

    /// Exact separately installed Workbench lane window. A longer shared
    /// mailbox does not extend this product's accepted-response lifetime.
    pub(super) fn local_workbench_response_window(&self,product:LocalWorkbenchProductPin)
        ->Result<Duration,LocalWorkbenchDensityRefusal> {
        let gate=self.local_workbench_gate.get().and_then(Option::as_ref)
            .ok_or(LocalWorkbenchDensityRefusal::Disabled)?;
        let scope=self.local_workbench_density_policy_scope().ok_or(LocalWorkbenchDensityRefusal::Stale)?;
        if !gate.live() || gate.policy.product!=product || gate.policy.scope!=scope {
            return Err(LocalWorkbenchDensityRefusal::Denied);
        }
        Ok(Duration::from_millis(u64::from(gate.policy.limits.max_millis)).min(Duration::from_secs(60)))
    }

    /// Open the original root's sole live response mailbox. Another local
    /// owner can bind this same port; opening a competing queue is refused.
    pub fn open_local_workbench_response_port(&self,product:LocalWorkbenchProductPin,max_offers:u32)
        ->Result<(LocalWorkbenchResponsePort,mpsc::Receiver<AcceptedContextWork>),LocalWorkbenchDensityRefusal> {
        let gate=self.local_workbench_gate.get().and_then(Option::as_ref).ok_or(LocalWorkbenchDensityRefusal::Disabled)?;
        let scope=self.local_workbench_density_policy_scope().ok_or(LocalWorkbenchDensityRefusal::Stale)?;
        if !gate.live() || gate.policy.product!=product || gate.policy.scope!=scope { return Err(LocalWorkbenchDensityRefusal::Denied); }
        let (core,receiver)=self.local_accepted_mailbox.open(&self.root_session_id,
            Duration::from_millis(u64::from(gate.policy.limits.max_millis)).min(Duration::from_secs(60)),max_offers)
            .map_err(|why|match why {
                super::local_accepted_observation::MailboxRefusal::Busy=>LocalWorkbenchDensityRefusal::Busy,
                super::local_accepted_observation::MailboxRefusal::Closed=>LocalWorkbenchDensityRefusal::Stale,
                super::local_accepted_observation::MailboxRefusal::Invalid=>LocalWorkbenchDensityRefusal::Denied,
            })?;
        match self.bind_local_workbench_response_port(product,&core) {
            Ok(port)=>Ok((port,receiver)),
            Err(error)=>{core.close();Err(error)}
        }
    }

    pub fn bind_local_workbench_response_port(&self,product:LocalWorkbenchProductPin,core:&Arc<AcceptedContextPort>)
        ->Result<LocalWorkbenchResponsePort,LocalWorkbenchDensityRefusal> {
        let gate=self.local_workbench_gate.get().and_then(Option::as_ref).ok_or(LocalWorkbenchDensityRefusal::Disabled)?;
        let root=self.local_workbench_root.as_ref().ok_or(LocalWorkbenchDensityRefusal::Disabled)?;
        let scope=self.local_workbench_density_policy_scope().ok_or(LocalWorkbenchDensityRefusal::Stale)?;
        let source=root.current_revision().ok_or(LocalWorkbenchDensityRefusal::Stale)?;
        if !gate.live() || !root.tracker.is_active() || gate.policy.product!=product || gate.policy.scope!=scope
            || !self.local_accepted_mailbox.owns(core) { return Err(LocalWorkbenchDensityRefusal::Denied); }
        if !gate.live() || self.local_workbench_density_policy_scope()!=Some(scope)
            || root.current_revision()!=Some(source) || !self.local_accepted_mailbox.owns(core) {
            return Err(LocalWorkbenchDensityRefusal::Stale);
        }
        Ok(LocalWorkbenchResponsePort {core:Arc::clone(core),gate:Arc::clone(gate),scope,source})
    }

    fn accepted_workbench_witness(&self,port:&LocalWorkbenchResponsePort,work:&AcceptedContextWork)
        ->Option<AcceptedWorkbenchWitness> {
        let gate=self.local_workbench_gate.get()?.as_ref()?;
        let root=self.local_workbench_root.as_ref()?;
        let ledger=self.context_ledger.as_ref()?;
        self.local_context_ledger.as_ref()?;
        let live=|| Arc::ptr_eq(gate,&port.gate) && gate.live()
            && self.local_accepted_mailbox.owns(&port.core) && port.core.owns(work)
            && work.session_id()==&self.root_session_id
            && work.deadline_within(Duration::from_millis(u64::from(gate.policy.limits.max_millis))).is_some()
            && gate.policy.scope==port.scope && self.local_workbench_density_policy_scope()==Some(port.scope)
            && root.current_revision()==Some(port.source);
        if !live() { return None; }
        let (activity,sequence)=work.snapshot_for(ledger)?;
        let WorkbenchDensityDelivery::Selected(selected)=root.tracker.snapshot_for(work.session_id(),work.turn_id(),work.round_id())?
            else { return None; };
        let turn=ContentDigest::of_domain_stream("harw.workbench.accepted-root-observation/v1",|writer|
            serde_json::to_writer(writer,&(port.source,gate.contract,work.session_id(),work.turn_id(),
                work.round_id(),selected,sequence.get(),activity.offered_records,activity.omitted_records,activity.used_records))).ok()?;
        if !live() || work.snapshot_for(ledger)!=Some((activity,sequence))
            || root.tracker.snapshot_for(work.session_id(),work.turn_id(),work.round_id())!=Some(WorkbenchDensityDelivery::Selected(selected))
            || !live() { return None; }
        Some(AcceptedWorkbenchWitness {selected,turn})
    }

    /// The only source-selection point derives the exact revision from the
    /// original accepted turn. Reserve independent resources before any
    /// descriptor read. Missing/omitted/pending are not zero-valued inputs.
    pub fn reserve_accepted_local_workbench<'a>(&'a self,port:&'a LocalWorkbenchResponsePort,
        work:&'a AcceptedContextWork,reviewed:LocalWorkbenchDensityLimits)
        ->Result<LocalWorkbenchReservation<'a>,LocalWorkbenchDensityRefusal> {
        let root=self.local_workbench_root.as_ref().ok_or(LocalWorkbenchDensityRefusal::Disabled)?;
        let limits=port.gate.policy.limits;
        if !limits.within(reviewed) { return Err(LocalWorkbenchDensityRefusal::Denied); }
        let witness=self.accepted_workbench_witness(port,work).ok_or(LocalWorkbenchDensityRefusal::Stale)?;
        port.gate.once(work)?;
        let deadline=work.deadline_within(Duration::from_millis(u64::from(limits.max_millis)))
            .ok_or(LocalWorkbenchDensityRefusal::Stale)?;
        let permit=Arc::clone(&port.gate.slots).try_acquire_owned().map_err(|_|LocalWorkbenchDensityRefusal::Busy)?;
        let state=Arc::new(ComputeState {gate:Arc::clone(&port.gate),deadline,cancelled:AtomicBool::new(false),
            original_abort:Arc::new(work.abort_probe())});
        let live=||state.live() && self.accepted_workbench_witness(port,work)==Some(witness) && state.live();
        if !live() { return Err(LocalWorkbenchDensityRefusal::Stale); }
        let KnowledgeOrigin::Project(project)=root.store.write_origin() else { return Err(LocalWorkbenchDensityRefusal::Denied); };
        let selection=WorkbenchSourceSelection {session:work.session_id().as_str().to_owned(),project:project.clone(),
            manifest_author:port.gate.policy.manifest_author.clone(),hypotheses_author:port.gate.policy.hypotheses_author.clone(),
            max_rows:limits.max_rows,max_bytes_per_file:limits.max_bytes_per_file,accepted:witness.selected};
        let custody=LocalWorkbenchCustody::pin(root.store.root(),selection,||live()).map_err(|_|LocalWorkbenchDensityRefusal::Unavailable)?;
        let snapshot=custody.read(||live()).map_err(|_|LocalWorkbenchDensityRefusal::Unavailable)?;
        let revision=ContentDigest::of_domain_stream("harw.workbench.density-observation/v1",|writer|
            serde_json::to_writer(writer,&(port.gate.contract,port.scope,port.source,witness.turn,snapshot.revision())))
            .map_err(|_|LocalWorkbenchDensityRefusal::Unavailable)?;
        if !live() { return Err(LocalWorkbenchDensityRefusal::Stale); }
        Ok(LocalWorkbenchReservation {assembly:self,port,work,witness,custody,snapshot,revision,state,permit:Some(permit)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_compute_slot_survives_revocation_until_worker_returns() {
        let digest=|value:&[u8]|ContentDigest::of(value);
        let policy=LocalWorkbenchDensityPolicy {
            scope:digest(b"scope"),product:LocalWorkbenchProductPin {owner:digest(b"owner"),
                release:digest(b"release"),partition:digest(b"partition")},
            manifest_author:AgentId::new("operator"),hypotheses_author:AgentId::new("session-model"),
            allow_complete_projection:true,limits:LocalWorkbenchDensityLimits {
                slots:1,max_millis:500,max_rows:4,max_bytes_per_file:4096 },
        };
        assert!(!LocalWorkbenchDensityPolicy {allow_complete_projection:false,..policy.clone()}.valid());
        assert!(!policy.limits.within(LocalWorkbenchDensityLimits {max_bytes_per_file:4095,..policy.limits}));
        let gate=Arc::new(LocalWorkbenchGate {contract:policy.digest().unwrap(),policy,
            slots:Arc::new(Semaphore::new(1)),revoked:AtomicBool::new(false),attempted:Mutex::new(None)});
        let state=Arc::new(ComputeState {gate:Arc::clone(&gate),deadline:Instant::now()+Duration::from_secs(1),
            cancelled:AtomicBool::new(false),original_abort:Arc::new(||false)});
        let lease=LocalWorkbenchComputeLease {state,_permit:Arc::clone(&gate.slots).try_acquire_owned().unwrap()};
        assert!(lease.is_live());
        gate.revoke();
        assert!(!lease.is_live());
        assert!(Arc::clone(&gate.slots).try_acquire_owned().is_err());
        drop(lease);
        assert!(Arc::clone(&gate.slots).try_acquire_owned().is_ok());
        assert!(!gate.live());
    }
}
