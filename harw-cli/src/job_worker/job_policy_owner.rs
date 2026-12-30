//! Optional same-process composition for one independent job-owned review
//! scope. This is not a generic MCP endpoint and does not connect the
//! separate session daemon to the worker. No model or approval is mounted.
use harw_runtime::EntryKind;
use harw_session_host::{LocalJobOperatorVisit, SessionHost};
use harw_session_store::JobStore;
use harw_job_runtime::{JobClaim, JobScope, LeaseToken};
use harw_session_store::job_store::IssuedWorkerClaim;
use harw_session_store::job_store::job_owned_policy::{
    JobOwnedPolicyRefusal, JobOwnedPolicyResponse, PendingJobOwnedPolicy,
    broker::{JobOwnedPolicyBroker, JobOwnedPolicyNotice, JobOwnedPolicyTicket},
};
use harw_types::{ContentDigest, ItemId, ReviewDecision, TenantId, WorkspaceId};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak, atomic::{AtomicBool, Ordering}};
use tokio::sync::watch;
#[cfg(feature="native-command-evidence")]
use crate::native_advisory::{
    LinkedAdvice,job_owned_command::{CommandPolicyLimits,CommandPolicyPool,CommandPolicySignal,SelectedCommandProduct}};
#[cfg(feature="native-command-evidence")]
use harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceCpu;


#[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
use crate::native_advisory::{LinkedCommandCognitionJunction,
    job_owned_cognition::{CommandCognitionPool,CommandCognitionLimits,CommandCognitionAdvisory}};

const CHANGED: &str = "Job policy review owner unavailable or superseded";

/// Trusted composition chooses one of the ordinary local entry scopes, not
/// an arbitrary tenant/workspace from a request. None is the default.
pub struct JobPolicyReviewBootstrap {
    host: Weak<SessionHost>,
    entry: EntryKind,
    capacity: usize,
    #[cfg(feature="native-command-evidence")]
    command_product:Option<(Arc<LinkedAdvice<CommandEvidenceCpu>>,CommandPolicyLimits)>,
    #[cfg(feature="native-command-evidence")]
    command_consumer:Option<(usize,Box<dyn FnOnce(CommandPolicyInbox)->Result<(),String>+Send>)>,
    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    command_cognition:Option<(Arc<CommandCognitionPool>,usize,Box<dyn FnOnce(CommandCognitionInbox)->Result<(),String>+Send>)>,
    attach: Box<dyn FnOnce(JobPolicyReviews) -> Result<(), String> + Send>,
}
impl JobPolicyReviewBootstrap {
    pub fn new(
        host: &Arc<SessionHost>, entry: EntryKind, capacity: usize,
        attach: impl FnOnce(JobPolicyReviews) -> Result<(), String> + Send + 'static,
    ) -> Self {
        Self { host: Arc::downgrade(host), entry, capacity, attach: Box::new(attach),
            #[cfg(feature="native-command-evidence")]
            command_product:None,
            #[cfg(feature="native-command-evidence")]
            command_consumer:None,
            #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
            command_cognition:None,
        }
    }

    /// Explicit trusted composition of this one already linked local
    /// model product. No environment/argument/model selection fallback,
    /// no factory construction, and no replacement of an existing product.
    #[cfg(feature="native-command-evidence")]
    pub fn with_command_product(mut self,product:Arc<LinkedAdvice<CommandEvidenceCpu>>,
        limits:CommandPolicyLimits)->Result<Self,String>{
        if self.command_product.is_some() || !limits.valid()
            || SelectedCommandProduct::new(&product).is_none(){
            return Err(CHANGED.into());
        }
        self.command_product=Some((product,limits));
        Ok(self)
    }

    /// Trusted same-process topology only. A product without an explicitly
    /// wired bounded receiver cannot nominate or spend for an automatic
    /// encoding. Do not mount a shared/public transport here.
    #[cfg(feature="native-command-evidence")]
    pub fn with_command_consumer(mut self,capacity:usize,
        attach:impl FnOnce(CommandPolicyInbox)->Result<(),String>+Send+'static)
        ->Result<Self,String>{
        if self.command_product.is_none() || self.command_consumer.is_some()
            || !(1..=32).contains(&capacity) {
            return Err(CHANGED.into());
        }
        // The channel is allocated only when the exact physical mount is
        // bound. A caller cannot supply or clone another mount's sender.
        self.command_consumer=Some((capacity,Box::new(attach)));
        Ok(self)
    }

    /// The second product is independently linked and explicitly wired to
    /// a different bounded receiving endpoint. The original encoder Arc
    /// must already be selected, with its own configured consumer. No
    /// runtime inference, generic sender injection, default or fallback.
    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    pub fn with_command_cognition(mut self,linked:Arc<LinkedCommandCognitionJunction>,
        limits:CommandCognitionLimits,capacity:usize,
        attach:impl FnOnce(CommandCognitionInbox)->Result<(),String>+Send+'static)->Result<Self,String>{
        let (encoder,_)=self.command_product.as_ref().ok_or(CHANGED)?;
        if self.command_cognition.is_some() || self.command_consumer.is_none()
            || !(1..=32).contains(&capacity){return Err(CHANGED.into());}
        let pool=CommandCognitionPool::new(linked,limits).filter(|pool|pool.matches_encoder(encoder))
            .ok_or(CHANGED)?;
        self.command_cognition=Some((pool,capacity,Box::new(attach)));
        Ok(self)
    }
}

/// A blocking handle has two owners: the ordinary per-attempt pump and
/// the physical Review mount's cleanup registry. Await without taking the
/// handle out of the slot: if the first join future is cancelled, shutdown
/// can still await the exact same handle. No claim/source authority here.
#[cfg(feature="native-command-evidence")]
pub(super) struct CommandTask{
    handle:tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}
#[cfg(feature="native-command-evidence")]
impl CommandTask{
    pub(super) async fn join(&self){
        let mut slot=self.handle.lock().await;
        if let Some(task)=slot.as_mut(){
            if let Err(error)=task.await{
                tracing::warn!(cancelled=error.is_cancelled(),"optional command task failed");
            }
        }
        let _=slot.take();
    }
    fn reap_finished(&self)->bool{
        use std::{future::Future,pin::Pin,task::{Context,Poll,Waker}};
        let Ok(mut slot)=self.handle.try_lock() else{return false;};
        let Some(task)=slot.as_mut() else{return true;};
        if !task.is_finished(){return false;}
        // Poll only an already-finished handle; do not install a blocking
        // waiter or silently discard a panic when a prior waiter cancelled.
        let mut cx=Context::from_waker(Waker::noop());
        match Pin::new(task).poll(&mut cx){
            Poll::Pending=>false,
            Poll::Ready(result)=>{
                if let Err(error)=result{
                    tracing::warn!(cancelled=error.is_cancelled(),"optional command task failed");
                }
                let _=slot.take();
                true
            }
        }
    }
}

#[cfg(feature="native-command-evidence")]
#[derive(Default)]
struct CommandTaskState{
    closed:bool,
    tasks:Vec<Arc<CommandTask>>,
}
/// Explicit bounded cleanup custody, separate from model slots and
/// approvals. It owns only JoinHandles, never allows any new work or
/// prolongs logical profile authority. Finished handles are reaped before
/// the next admission, with a fixed maximum even across cancelled claims.
#[cfg(feature="native-command-evidence")]
#[derive(Default)]
pub(super) struct CommandTaskGroup{
    state:std::sync::Mutex<CommandTaskState>,
}
#[cfg(feature="native-command-evidence")]
impl CommandTaskGroup{
    pub(super) fn spawn(&self,run:impl FnOnce()+Send+'static)->Option<Arc<CommandTask>>{
        let mut state=self.state.try_lock().ok()?;
        if state.closed{return None;}
        state.tasks.retain(|task|!task.reap_finished());
        if state.tasks.len()>=32{return None;}
        let task=Arc::new(CommandTask{
            handle:tokio::sync::Mutex::new(Some(tokio::task::spawn_blocking(run))),
        });
        state.tasks.push(task.clone());
        Some(task)
    }
    fn close(&self){
        self.state.lock().unwrap_or_else(|poison|poison.into_inner()).closed=true;
    }
    async fn drain(&self){
        self.close();
        // Keep ownership in the group until each join returns; even a
        // cancelled drain future cannot remove a running blocking handle.
        let tasks=self.state.lock().unwrap_or_else(|poison|poison.into_inner()).tasks.clone();
        for task in tasks{task.join().await;}
        self.state.lock().unwrap_or_else(|poison|poison.into_inner()).tasks.retain(|task|!task.reap_finished());
    }
}

/// One physical owner retains the exact linked product and its pool for
/// all jobs in the declared scope, with no automatic model start.
#[cfg(feature="native-command-evidence")]
pub(crate) struct MountedCommandPolicy{
    pub(crate) pool:Arc<CommandPolicyPool>,
    pub(crate) limits:CommandPolicyLimits,
    consumer:Option<tokio::sync::mpsc::Sender<CommandPolicyDelivery>>,
    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    pub(crate) cognition:Option<MountedCommandCognition>,
}

/// Separate physical scope-owned cognitive product and output channel.
/// The callback receives only a move-only inbox; no arbitrary sender can
/// be mounted or reused across workspaces.
#[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
pub(crate) struct MountedCommandCognition{
    pub(crate) pool:Arc<CommandCognitionPool>,
    consumer:tokio::sync::mpsc::Sender<CommandCognitionDelivery>,
}
#[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
pub(super) struct CommandCognitionDelivery{
    advisory:CommandCognitionAdvisory,
    current:Box<dyn Fn()->bool+Send+Sync>,
}
#[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
impl CommandCognitionDelivery{
    pub(super) fn new(advisory:CommandCognitionAdvisory,current:impl Fn()->bool+Send+Sync+'static)->Self{
        Self{advisory,current:Box::new(current)}
    }
}

/// A distinct scoped receiver of numeric review scores, never the encoder
/// inbox, raw command evidence, generic transport or model execution port.
/// Full currentness is checked before and after the synchronous host visit.
#[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
pub struct CommandCognitionInbox{
    owner:Weak<Review>,
    receiver:tokio::sync::mpsc::Receiver<CommandCognitionDelivery>,
}
#[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
impl CommandCognitionInbox{
    pub fn try_visit(&mut self,visit:impl for<'a> FnOnce(&'a CommandCognitionAdvisory))
        ->Result<bool,JobOwnedPolicyRefusal>{
        use tokio::sync::mpsc::error::TryRecvError;
        let owner=self.owner.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !owner.running(){return Err(JobOwnedPolicyRefusal::Revoked);}
        let delivery=match self.receiver.try_recv(){
            Ok(delivery)=>delivery,
            Err(TryRecvError::Empty)=>return Ok(false),
            Err(TryRecvError::Disconnected)=>return Err(JobOwnedPolicyRefusal::Revoked),
        };
        if !(delivery.current)() || !owner.running(){return Err(JobOwnedPolicyRefusal::ClaimChanged);}
        visit(&delivery.advisory);
        if !(delivery.current)() || !owner.running(){return Err(JobOwnedPolicyRefusal::ClaimChanged);}
        Ok(true)
    }
}

/// One immutable advisory plus a private weak claim/target fence supplied
/// only by the actual Gate. The receiver cannot pull arbitrary job inputs.
#[cfg(feature="native-command-evidence")]
pub(super) struct CommandPolicyDelivery{
    signal:CommandPolicySignal,
    current:Box<dyn Fn()->bool+Send+Sync>,
}
#[cfg(feature="native-command-evidence")]
impl CommandPolicyDelivery{
    pub(super) fn new(signal:CommandPolicySignal,current:impl Fn()->bool+Send+Sync+'static)->Self{
        Self{signal,current:Box::new(current)}
    }
}

/// Move-only receive endpoint, allocated at the physical mount and never
/// exposed to tools, agents or a generic transport. A trusted local consumer
/// must use a blocking host lane; access is scoped to the current original
/// claim and target. The output is advisory, not a permission or proof
/// that the historical journal coverage is still the newest evidence.
#[cfg(feature="native-command-evidence")]
pub struct CommandPolicyInbox{
    owner:Weak<Review>,
    receiver:tokio::sync::mpsc::Receiver<CommandPolicyDelivery>,
}
#[cfg(feature="native-command-evidence")]
impl CommandPolicyInbox{
    pub fn try_visit(&mut self,visit:impl for<'a> FnOnce(&'a CommandPolicySignal))
        ->Result<bool,JobOwnedPolicyRefusal>{
        use tokio::sync::mpsc::error::TryRecvError;
        let owner=self.owner.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !owner.running(){return Err(JobOwnedPolicyRefusal::Revoked);}
        let delivery=match self.receiver.try_recv(){
            Ok(delivery)=>delivery,
            Err(TryRecvError::Empty)=>return Ok(false),
            Err(TryRecvError::Disconnected)=>return Err(JobOwnedPolicyRefusal::Revoked),
        };
        // Refused stale signals are consumed and dropped, never rebound to
        // another job, revision or receiver. No waiting and no source scan
        // on the inference thread; only the ordinary control-plane fence.
        if !(delivery.current)() || !owner.running(){return Err(JobOwnedPolicyRefusal::ClaimChanged);}
        visit(&delivery.signal);
        if !(delivery.current)() || !owner.running(){return Err(JobOwnedPolicyRefusal::ClaimChanged);}
        Ok(true)
    }
}

#[cfg(all(test,feature="native-command-evidence"))]
impl MountedCommandPolicy{
    pub(crate) fn has_consumer(&self)->bool{self.consumer.is_some()}
}

#[cfg(all(test,feature="native-command-evidence"))]
pub(crate) fn fixture_check_inbox(owner:&Review,jobs:&Arc<JobStore>,mut inbox:CommandPolicyInbox)
    ->Result<(),Box<dyn std::error::Error>>{
    assert!(inbox.try_visit(|_|panic!("unstarted mount")).is_err());
    let (shutdown,watch)=tokio::sync::watch::channel(false);
    assert!(owner.start(jobs,watch));
    assert!(!inbox.try_visit(|_|panic!("empty inbox"))?);
    shutdown.send(true)?;
    assert!(inbox.try_visit(|_|panic!("retired mount")).is_err());
    Ok(())
}

#[cfg(all(test,feature="native-command-evidence",feature="native-command-cognition"))]
pub(crate) fn fixture_check_cognition_mount(owner:&Review,jobs:&Arc<JobStore>,
    mut encoder:CommandPolicyInbox,mut cognition:CommandCognitionInbox)
    ->Result<(),Box<dyn std::error::Error>>{
    assert!(encoder.try_visit(|_|panic!("unstarted encoder")).is_err());
    assert!(cognition.try_visit(|_|panic!("unstarted cognition")).is_err());
    let (shutdown,watch)=tokio::sync::watch::channel(false);
    assert!(owner.start(jobs,watch));
    assert!(!encoder.try_visit(|_|panic!("empty encoder"))?);
    assert!(!cognition.try_visit(|_|panic!("empty cognition"))?);
    shutdown.send(true)?;
    assert!(cognition.try_visit(|_|panic!("retired cognition")).is_err());
    assert!(encoder.try_visit(|_|panic!("retired encoder")).is_err());
    Ok(())
}

/// A weak, scope-bound local operator inbox. It cannot publish a request,
/// answer on behalf of a human, or keep the worker alive.
#[derive(Clone)]
pub struct JobPolicyReviews(Weak<Review>);

struct DirectoryPin {
    path: PathBuf,
    opened: File,
}
impl DirectoryPin {
    fn open(path: &Path) -> Option<Self> {
        if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
            return None;
        }
        let opened = File::from(harw_fsutil::open_dir_nofollow(path).ok()?);
        Some(Self { path: path.to_owned(), opened })
    }
    fn current(&self) -> bool {
        Self::open(&self.path).is_some_and(|new|
            match (self.opened.metadata(), new.opened.metadata()) {
                (Ok(old), Ok(now)) => old.dev() == now.dev() && old.ino() == now.ino(),
                _ => false,
            })
    }
}

pub(crate) struct Review {
    host: Weak<SessionHost>,
    store: Arc<JobStore>,
    broker: JobOwnedPolicyBroker,
    home: PathBuf,
    profile: DirectoryPin,
    jobs: DirectoryPin,
    workspace_root: DirectoryPin,
    tenant: TenantId,
    workspace: WorkspaceId,
    shutdown: OnceLock<watch::Receiver<bool>>,
    retired: AtomicBool,
    #[cfg(feature="native-command-evidence")]
    command_product:Option<MountedCommandPolicy>,
    #[cfg(feature="native-command-evidence")]
    command_tasks:CommandTaskGroup,
}

pub(crate) fn bind(
    store: Arc<JobStore>, home: &Path, cwd: &Path, bootstrap: JobPolicyReviewBootstrap,
) -> Result<Arc<Review>, String> {
    if !matches!(bootstrap.entry, EntryKind::Tui | EntryKind::OneShot | EntryKind::McpServe | EntryKind::SessionHost) {
        return Err(CHANGED.into());
    }
    if bootstrap.host.upgrade().is_none_or(|host| host.is_draining()) { return Err(CHANGED.into()); }
    let profile = crate::verify_sandbox::profile_verify_storage_home(home, &store)?
        .ok_or(CHANGED)?;
    let profile = DirectoryPin::open(&profile).ok_or(CHANGED)?;
    let jobs = DirectoryPin::open(store.root()).ok_or(CHANGED)?;
    let workspace_root = DirectoryPin::open(cwd).ok_or(CHANGED)?;
    let spec = harw_runtime::root_sandbox(bootstrap.entry, cwd).map_err(|e| e.to_string())?;
    if spec.workspace().canonical_root() != cwd ||
        !spec.permissions().contains(harw_authority::Permission::ReadWorkspace) {
        return Err(CHANGED.into());
    }
    let broker = JobOwnedPolicyBroker::new(&store, bootstrap.capacity).ok_or(CHANGED)?;
    #[cfg(feature="native-command-evidence")]
    let (consumer,inbox)=match bootstrap.command_consumer{
        Some((capacity,attach))=>{
            let (send,receive)=tokio::sync::mpsc::channel(capacity);
            (Some(send),Some((receive,attach)))
        }
        None=>(None,None),
    };
    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    let (cognition,cognition_inbox)=match bootstrap.command_cognition{
        Some((pool,capacity,attach))=>{
            if consumer.is_none() || bootstrap.command_product.as_ref().is_none_or(|(product,_)|!pool.matches_encoder(product)){
                return Err(CHANGED.into());
            }
            let (send,receive)=tokio::sync::mpsc::channel(capacity);
            (Some(MountedCommandCognition{pool,consumer:send}),Some((receive,attach)))
        }
        None=>(None,None),
    };
    #[cfg(feature="native-command-evidence")]
    let command_product=bootstrap.command_product.map(|(product,limits)|
        CommandPolicyPool::new(&product).filter(|_|limits.valid())
            .map(|pool|MountedCommandPolicy{pool,limits,consumer,
                #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
                cognition,
            }).ok_or(CHANGED)).transpose()?;
    let owner = Arc::new(Review {
        host: bootstrap.host, store, broker, home: home.to_owned(), profile, jobs, workspace_root,
        tenant: spec.workspace().tenant().clone(), workspace: spec.workspace().workspace().clone(),
        shutdown: OnceLock::new(), retired: AtomicBool::new(false),
        #[cfg(feature="native-command-evidence")]
        command_product,
        #[cfg(feature="native-command-evidence")]
        command_tasks:CommandTaskGroup::default(),
    });
    (bootstrap.attach)(JobPolicyReviews(Arc::downgrade(&owner)))?;
    #[cfg(feature="native-command-evidence")]
    if let Some((receiver,attach))=inbox{
        attach(CommandPolicyInbox{owner:Arc::downgrade(&owner),receiver})?;
    }
    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    if let Some((receiver,attach))=cognition_inbox{
        attach(CommandCognitionInbox{owner:Arc::downgrade(&owner),receiver})?;
    }
    Ok(owner)
}

/// Weak job-attempt custody; only the ordinary dispatcher may produce it
/// while it still holds the exact profile permit and renewed claim.
pub(super) struct ReviewClaim {
    owner: Weak<Review>,
    token: LeaseToken,
    scope: JobScope,
}
impl ReviewClaim {
    /// Owned fast cancellation probe for the actual native pool only.
    /// No directory or job reads on a model thread. Full physical mount
    /// currentness still fences the outer scoped source visit pre/post.
    #[cfg(feature="native-command-evidence")]
    pub(super) fn command_available(&self)->bool{
        self.owner.upgrade().is_some_and(|owner|
            owner.live_without_io() && owner.command_product().and_then(|mounted|mounted.consumer.as_ref())
                .is_some_and(|consumer|!consumer.is_closed() && consumer.capacity()>0))
    }

    #[cfg(feature="native-command-evidence")]
    pub(super) fn spawn_command_task(&self,run:impl FnOnce()+Send+'static)->Option<Arc<CommandTask>>{
        let owner=self.owner.upgrade()?;
        if !owner.live_without_io(){return None;}
        owner.command_tasks.spawn(run)
    }

    #[cfg(feature="native-command-evidence")]
    pub(super) fn reserve_command_delivery(&self)->Option<tokio::sync::mpsc::OwnedPermit<CommandPolicyDelivery>>{
        let owner=self.owner.upgrade()?;
        if !owner.live_without_io(){return None;}
        owner.command_product()?.consumer.as_ref()?.clone().try_reserve_owned().ok()
    }

    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    pub(super) fn reserve_cognition_delivery(&self)->Option<tokio::sync::mpsc::OwnedPermit<CommandCognitionDelivery>>{
        let owner=self.owner.upgrade()?;
        if !owner.live_without_io(){return None;}
        owner.command_product()?.cognition.as_ref()?.consumer.clone().try_reserve_owned().ok()
    }

    #[cfg(all(feature="native-command-evidence",feature="native-command-cognition"))]
    pub(super) fn cognition_abort_probe(&self)->Arc<dyn Fn()->bool+Send+Sync>{
        let owner=self.owner.clone();
        Arc::new(move||owner.upgrade().is_none_or(|owner|!owner.live_without_io()
            || owner.command_product().and_then(|mounted|mounted.cognition.as_ref())
                .is_none_or(|mounted|mounted.consumer.is_closed())))
    }

    #[cfg(feature="native-command-evidence")]
    pub(super) fn abort_probe(&self)->Arc<dyn Fn()->bool+Send+Sync>{
        let owner=self.owner.clone();
        Arc::new(move||owner.upgrade().is_none_or(|owner|!owner.live_without_io()
            || owner.command_product().and_then(|mounted|mounted.consumer.as_ref())
                .is_none_or(|consumer|consumer.is_closed())))
    }

    pub(super) fn visit<T>(
        &self, store:&Arc<JobStore>, issued:&IssuedWorkerClaim, live:&dyn Fn()->bool,
        use_owner:impl for<'a> FnOnce(&'a Review,&'a dyn Fn()->bool)->T,
    )->Option<T>{
        let owner=self.owner.upgrade()?;
        let current=||live() && Arc::ptr_eq(&owner.store,store)
            && issued.claim_for(store).is_some_and(|claim|
                claim.token==self.token && claim.scope==self.scope)
            && owner.running();
        if !current(){return None;}
        let result=use_owner(&owner,&current);
        current().then_some(result)
    }
}

impl Review {
    #[cfg(feature="native-command-evidence")]
    pub(super) fn stop_command_tasks(&self){
        self.retired.store(true,Ordering::Release);
        self.command_tasks.close();
    }

    #[cfg(feature="native-command-evidence")]
    pub(super) async fn join_command_tasks(&self){
        self.stop_command_tasks();
        self.command_tasks.drain().await;
    }

    #[cfg(feature="native-command-evidence")]
    pub(crate) fn command_product(&self)->Option<&MountedCommandPolicy>{
        self.command_product.as_ref()
    }

    /// No source reads in the dispatcher. Full physical mount checks occur
    /// on the already admitted blocking source visit.
    pub(super) fn for_claim(self:&Arc<Self>,store:&Arc<JobStore>,claim:&JobClaim,
        proof:&super::profile::ProfileReviewWitness)->Option<ReviewClaim>{
        if !self.live_without_io() || !Arc::ptr_eq(&self.store,store)
            || claim.scope.tenant()!=&self.tenant || claim.scope.workspace()!=&self.workspace
            || !proof.matches_renewed(store,claim) {
            return None;
        }
        Some(ReviewClaim{owner:Arc::downgrade(self),token:claim.token.clone(),scope:claim.scope.clone()})
    }

    pub(super) fn start(&self, store: &Arc<JobStore>, shutdown: watch::Receiver<bool>) -> bool {
        if !Arc::ptr_eq(&self.store, store) || self.shutdown.set(shutdown).is_err() {
            return false;
        }
        self.running()
    }

    fn live_without_io(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self.shutdown.get().is_some_and(|stop| !*stop.borrow() && stop.has_changed().is_ok())
            && self.host.upgrade().is_some_and(|host| !host.is_draining())
    }

    fn running(&self) -> bool {
        if self.retired.load(Ordering::Acquire) { return false; }
        // An ingress attaching before the worker starts has no scope yet,
        // but must not accidentally retire an otherwise valid bootstrap.
        let Some(stop) = self.shutdown.get() else { return false; };
        let live = !*stop.borrow() && stop.has_changed().is_ok()
            && self.host.upgrade().is_some_and(|host| !host.is_draining())
            && crate::verify_sandbox::profile_verify_storage_home(&self.home, &self.store)
                .is_ok_and(|root| root.as_ref() == Some(&self.profile.path))
            && self.profile.current() && self.jobs.current() && self.workspace_root.current();
        if !live { self.retired.store(true, Ordering::Release); }
        live && !self.retired.load(Ordering::Acquire)
    }

    /// The pending object must be the genuine one issued in this exact
    /// worker scope. The broker checks the physical store and original
    /// claim again. This is not callable by the operator inbox.
    #[allow(dead_code)] // the deterministic product declaration will own this call
    pub(crate) fn publish(&self, pending: PendingJobOwnedPolicy)
        -> Result<JobOwnedPolicyTicket, JobOwnedPolicyRefusal> {
        if !self.running() || !pending.matches_scope(&self.tenant, &self.workspace) {
            return Err(JobOwnedPolicyRefusal::Denied);
        }
        // Until an independently authorized actual cognitive owner is mounted,
        // never publish a two-stage policy through the encoder-only owner.
        if pending.policy().cognition_followup.is_some(){return Err(JobOwnedPolicyRefusal::InvalidDeclaration);}
        #[cfg(feature="native-command-evidence")]
        if self.command_product.as_ref().is_some_and(|mounted|
            !mounted.pool.matches_pending(&pending)
            || !mounted.limits.permits_declaration(pending.policy(),jiff::Timestamp::now())){
            return Err(JobOwnedPolicyRefusal::ReviewMismatch);
        }
        self.broker.publish(pending)
    }
}

impl JobPolicyReviews {
    /// Read only the currently authenticated operator's pending notices.
    /// No tenant/workspace is accepted from a wire payload. An explicit
    /// connection tenant must agree with the trusted mount; None does not
    /// widen the mount. Run on a blocking host lane.
    pub fn pending_for(&self, visit: &LocalJobOperatorVisit)
        -> Result<Vec<JobOwnedPolicyNotice>, JobOwnedPolicyRefusal> {
        let owner = self.0.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !owner.running() { return Err(JobOwnedPolicyRefusal::Revoked); }
        let host = owner.host.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !visit.belongs_to(&host) { return Err(JobOwnedPolicyRefusal::Denied); }
        let identity = visit.current_identity().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if identity.tenant.as_ref().is_some_and(|tenant| tenant != &owner.tenant) {
            return Err(JobOwnedPolicyRefusal::Denied);
        }
        let notices = owner.broker.pending_for(&identity.principal, &owner.tenant, &owner.workspace)?;
        if !owner.running() || !visit.belongs_to(&host) {
            return Err(JobOwnedPolicyRefusal::Revoked);
        }
        Ok(notices)
    }

    /// The trusted local operator must answer the exact notice. The slow
    /// job check is outside the host decision lock; only the final bounded
    /// channel delivery is inside that lock and the exact durable epoch.
    /// The scope is the mount's scope, never a request parameter. No wire
    /// route or automatic answer is installed.
    pub fn respond(
        &self, visit: &LocalJobOperatorVisit, request: &ItemId,
        digest: ContentDigest, decision: ReviewDecision,
    ) -> Result<(), JobOwnedPolicyRefusal> {
        let owner = self.0.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !owner.running() { return Err(JobOwnedPolicyRefusal::Revoked); }
        let host = owner.host.upgrade().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if !visit.belongs_to(&host) { return Err(JobOwnedPolicyRefusal::Denied); }
        let identity = visit.current_identity().ok_or(JobOwnedPolicyRefusal::Revoked)?;
        if identity.tenant.as_ref().is_some_and(|tenant| tenant != &owner.tenant) {
            return Err(JobOwnedPolicyRefusal::Denied);
        }
        let prepared = owner.broker.prepare_response(JobOwnedPolicyResponse {
            request, digest, decision, principal: &identity.principal,
            tenant: &owner.tenant, workspace: &owner.workspace,
        })?;
        // A removed request is never reinserted after a valid answer. If
        // the authority vanished, dropping this prepared decision closes the
        // ticket; the worker cannot obtain any approved owner.
        if !owner.running() { return Err(JobOwnedPolicyRefusal::Revoked); }
        visit.commit_job_policy_decision(&host, prepared, || owner.live_without_io())
    }
}

#[cfg(test)]
pub(crate) fn fixture_idle_host(root:&Path)->Result<Arc<SessionHost>,harw_session_host::HostError>{
    SessionHost::open(harw_session_host::HostConfig::new(root.to_path_buf()),Arc::new(tests::IdleDriver),
        Arc::new(harw_session_host::replay::MemoryTranscripts::new()),
        Arc::new(harw_session_host::approvals::MemoryApprovals::new())).map(Arc::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use harw_session_host::driver::{CancelSignal, DriverFuture, EventSink, ExecutionAdmission,
        Setting, TurnDriver, TurnInput, TurnOutcome};
    use harw_types::SessionId;

    pub(super) struct IdleDriver;
    impl TurnDriver for IdleDriver {
        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn run_turn(&self, _: TurnInput, _: CancelSignal, _: Arc<dyn EventSink>) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }
        fn resume_after_approval(&self, _: &SessionId, _: CancelSignal, _: Arc<dyn EventSink>) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }
        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn model_name(&self, _: &SessionId) -> Option<String> { None }
    }

    fn synthetic_local(uid: u32) -> harw_session_host::ClientIdentity {
        use harw_types::{ApprovalActor, AuthStrength, IngressSurface, PermissionTier, Principal, PrincipalKind, TrustZone};
        harw_session_host::ClientIdentity {
            principal: Principal::trusted_ingress(PrincipalKind::Human, format!("uid:{uid}"),
                IngressSurface::Tui, PermissionTier::Operator),
            tenant: None, caps: harw_session_host::caps_for_tier(PermissionTier::Operator),
            device: None, authenticated_node: None, authenticated_key_fingerprint: None,
            actor: ApprovalActor::Operator { id: format!("uid:{uid}") },
            label: format!("local-{uid}"), zone: TrustZone::Local, strength: AuthStrength::PeerCredential,
            connection: harw_session_host::ConnectionId::next(), agent: None,
        }
    }

    async fn connected(host: &SessionHost, uid: u32) -> Result<harw_session_host::HostConnection, Box<dyn std::error::Error>> {
        use harw_protocol::{SessionPort, session_wire::HelloParams};
        let connection = host.connect(synthetic_local(uid))?;
        connection.hello(HelloParams {
            client_label:"fixture".into(),wire_minor:1,features:Vec::new(),requested_caps:None,
        }).await?;
        Ok(connection)
    }

    #[cfg(feature="native-command-evidence")]
    #[tokio::test]
    async fn command_cleanup_joins_after_cancelled_waiter()->Result<(),Box<dyn std::error::Error>>{
        let group=CommandTaskGroup::default();
        let (entered_tx,entered_rx)=tokio::sync::oneshot::channel();
        let (release_tx,release_rx)=std::sync::mpsc::channel();
        let exited=Arc::new(AtomicBool::new(false));
        let flag=exited.clone();
        let task=group.spawn(move||{
            let _=entered_tx.send(());
            let _=release_rx.recv();
            flag.store(true,Ordering::Release);
        }).ok_or("task")?;
        entered_rx.await?;
        // Simulate cancellation of the per-claim wait. The actual blocking
        // task must be retained by the physical cleanup group.
        assert!(tokio::time::timeout(std::time::Duration::from_millis(5),task.join()).await.is_err());
        drop(task);
        assert!(!exited.load(Ordering::Acquire));
        group.close();
        assert!(group.spawn(||panic!("closed group admitted work")).is_none());
        release_tx.send(())?;
        group.drain().await;
        assert!(exited.load(Ordering::Acquire));
        assert!(group.state.lock().map_err(|_|"group")?.tasks.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn mounted_job_policy_response_reaches_only_original_ticket() -> Result<(), Box<dyn std::error::Error>> {
        use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob};
        use harw_session_store::ClaimRequest;
        use harw_types::{ApprovalActor, WorkId, job_owned_review::{JobOwnedReviewPolicy, JobOwnedReviewPurpose}};
        use jiff::{SignedDuration, Timestamp};
        let temp=tempfile::tempdir()?;
        let home=temp.path();
        let make_host=|name:&str| SessionHost::open(
            harw_session_host::HostConfig::new(home.join(name)),Arc::new(IdleDriver),
            Arc::new(harw_session_host::replay::MemoryTranscripts::new()),
            Arc::new(harw_session_host::approvals::MemoryApprovals::new()),
        ).map(Arc::new);
        let host=make_host("host")?;
        let foreign_host=make_host("foreign")?;
        let profile=harw_home::profile_dir(home,&harw_home::active_profile_name(home))?;
        let jobs=Arc::new(JobStore::new(&profile));
        std::fs::create_dir_all(jobs.root())?;
        let workspace=tempfile::tempdir()?;
        let cwd=workspace.path().canonicalize()?;
        let inbox=Arc::new(Mutex::new(None));
        let capture=Arc::clone(&inbox);
        let owner=bind(Arc::clone(&jobs),home,&cwd,JobPolicyReviewBootstrap::new(&host,EntryKind::Tui,2,
            move |reviews|{*capture.lock().map_err(|_| CHANGED)?=Some(reviews);Ok(())}))?;
        let (_stop,watch)=watch::channel(false);
        assert!(owner.start(&jobs,watch));
        let reviews=inbox.lock().map_err(|_| CHANGED)?.take().ok_or(CHANGED)?;
        let operator=connected(&host,42).await?;
        let visit=operator.local_job_operator_visit()?;
        let foreign=connected(&foreign_host,42).await?;
        let foreign_visit=foreign.local_job_operator_visit()?;
        let other=connected(&host,43).await?;
        let other_visit=other.local_job_operator_visit()?;
        let digest=ContentDigest::of(b"synthetic release");
        for decision in [ReviewDecision::ApprovedOnce,ReviewDecision::Rejected]{
            let now=Timestamp::now();
            let mut job=Job::new(WorkId::new(),JobKind::Custom("work_driver".into()),Budget::unbounded(),
                RetryPolicy{max_attempts:1,base_delay:SignedDuration::from_secs(1),factor:1.0,
                    max_delay:SignedDuration::from_secs(1),jitter:0.0},now);
            job.mark_ready(now)?;
            let row=StoredJob{job,scope:JobScope::new(owner.tenant.clone(),owner.workspace.clone(),
                ApprovalActor::Operator{id:"uid:42".into()}),
                input:serde_json::json!({"goal_id":"g","plan_id":"p","requested_by":"uid:42","tenant":owner.tenant.as_str()}),
                submitted_at:now,not_before:now,lease:None,lease_epoch:0,completion:None,
                cancellation:None,revision:0,trace:None};
            jobs.admit(&row)?;
            let issued=jobs.claim_worker_exact_issued(&row,&ClaimRequest {
                worker_id:"fixture".into(),lease_ttl:SignedDuration::from_secs(60),now:Timestamp::now(),
            },||true)?;
            let claim=issued.claim_for(&jobs).ok_or("claim")?;
            let policy=JobOwnedReviewPolicy{purpose:JobOwnedReviewPurpose::EncodeCommandEvidenceV1,
                work:row.job.id.clone(),scope_commitment:jobs.job_owned_review_scope(&row)?,
                target_commitment:digest,attempt:1,epoch:claim.token.epoch,from_goal_revision:2,
                through_goal_revision:3,plan_revision:1,asset:digest,release:digest,partition:digest,
                max_calls:2,max_millis_each:1000,max_total_millis:1500,max_observations:8,cognition_followup:None,max_source_bytes:4096,
                expires_at:Timestamp::now().checked_add(SignedDuration::from_secs(45))?};
            let before=jobs.get(&row.job.id)?;
            let mut ticket=owner.publish(jobs.prepare_job_owned_policy(&issued,policy)?)?;
            let notices=reviews.pending_for(&visit)?;
            assert_eq!(notices.len(),1);
            let notice=&notices[0];
            assert!(reviews.pending_for(&foreign_visit).is_err());
            assert!(reviews.pending_for(&other_visit)?.is_empty());
            assert!(reviews.respond(&foreign_visit,&notice.request,notice.digest,decision).is_err());
            assert!(reviews.respond(&other_visit,&notice.request,notice.digest,decision).is_err());
            assert!(reviews.respond(&visit,&notice.request,digest,decision).is_err());
            assert_eq!(reviews.pending_for(&visit)?.len(),1);
            assert!(ticket.try_take()?.is_none());
            reviews.respond(&visit,&notice.request,notice.digest,decision)?;
            assert!(reviews.pending_for(&visit)?.is_empty());
            if decision==ReviewDecision::ApprovedOnce {
                assert_eq!(ticket.try_take()?.ok_or("approved")?.review_digest(),notice.digest);
            } else {
                assert!(matches!(ticket.try_take(),Err(JobOwnedPolicyRefusal::Denied)));
            }
            assert!(reviews.respond(&visit,&notice.request,notice.digest,decision).is_err());
            assert_eq!(jobs.get(&row.job.id)?,before);
        }
        Ok(())
    }

    #[tokio::test]
    async fn mount_requires_exact_active_profile_and_worker_lifetime() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let host = Arc::new(SessionHost::open(
            harw_session_host::HostConfig::new(home.join("fixture-host")),
            Arc::new(IdleDriver),
            Arc::new(harw_session_host::replay::MemoryTranscripts::new()),
            Arc::new(harw_session_host::approvals::MemoryApprovals::new()),
        )?);
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
        let jobs = Arc::new(JobStore::new(&profile));
        std::fs::create_dir_all(jobs.root())?;
        let workspace = tempfile::tempdir()?;
        let cwd = workspace.path().canonicalize()?;
        let bootstrap = |entry, capacity| JobPolicyReviewBootstrap::new(&host, entry, capacity, |_| Ok(()));
        assert!(bind(Arc::clone(&jobs), home, &cwd, bootstrap(EntryKind::JobPlanNode, 1)).is_err());
        assert!(bind(Arc::clone(&jobs), home, &cwd, bootstrap(EntryKind::Tui, 0)).is_err());
        let global = Arc::new(JobStore::new(home));
        assert!(bind(global, home, &cwd, bootstrap(EntryKind::Tui, 1)).is_err());
        let received = Arc::new(Mutex::new(None));
        let inbox = Arc::clone(&received);
        let owner = bind(Arc::clone(&jobs), home, &cwd,
            JobPolicyReviewBootstrap::new(&host, EntryKind::Tui, 2, move |reviews| {
                *inbox.lock().map_err(|_| CHANGED)? = Some(reviews);
                Ok(())
            }))?;
        assert!(!owner.running());
        let (stop, watch) = watch::channel(false);
        let reopened = Arc::new(JobStore::new(&profile));
        assert!(!owner.start(&reopened, watch.clone()));
        assert!(owner.start(&jobs, watch));
        assert!(owner.running());
        let expected = harw_runtime::root_sandbox(EntryKind::Tui, &cwd)?;
        assert_eq!(&owner.tenant, expected.workspace().tenant());
        assert_eq!(&owner.workspace, expected.workspace().workspace());
        stop.send_replace(true);
        assert!(!owner.running());
        stop.send_replace(false);
        assert!(!owner.running());
        let reviews = received.lock().map_err(|_| CHANGED)?.take().ok_or(CHANGED)?;
        drop(owner);
        assert!(reviews.0.upgrade().is_none());

        // Replacing and restoring the exact spelling of the jobs path
        // does not revive an already observed mount loss.
        let next = bind(Arc::clone(&jobs), home, &cwd, bootstrap(EntryKind::Tui, 1))?;
        let (_next_stop, next_watch) = watch::channel(false);
        assert!(next.start(&jobs, next_watch));
        let moved = profile.join("old-jobs");
        std::fs::rename(jobs.root(), &moved)?;
        std::fs::create_dir(jobs.root())?;
        assert!(!next.running());
        std::fs::remove_dir(jobs.root())?;
        std::fs::rename(&moved, jobs.root())?;
        assert!(!next.running());
        Ok(())
    }
}
