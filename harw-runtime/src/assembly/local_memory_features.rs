//! Selected own-project Memory neural inputs from the actual local root.
//! This is an observation interface, not a model grant, job or Dream path.
use super::RuntimeAssembly;
use harw_core::{AgentSession,TurnHandle,turn_loop::accepted_context::{AcceptedContextPort,AcceptedContextWork}};
use harw_memory::routing::mounted_facts::{LocalMemoryFactSelection,LocalMemoryFeatureInput};
use harw_types::{ContentDigest,ItemId,SessionId,TurnId};
use harw_context_ledger::TurnActivity;
use time::OffsetDateTime;
use std::{sync::{Arc,atomic::{AtomicBool,Ordering}},time::{Duration,Instant}};
use tokio::sync::{OwnedSemaphorePermit,Semaphore};

/// Pins supplied by the independently authorized local Memory model owner.
/// Matching values alone grant nothing; the owner must check the actual
/// product and exact permission in the live callback.
#[derive(Clone,Copy,PartialEq,Eq)]
pub struct LocalMemoryProductPin {
    pub owner:ContentDigest,
    pub release:ContentDigest,
    pub partition:ContentDigest,
}

#[derive(Clone,Copy)]
pub struct LocalMemoryFeatureSelection<'a> {
    pub product:LocalMemoryProductPin,
    pub name:&'a str,
    pub fact:LocalMemoryFactSelection,
    pub source_revision:ContentDigest,
    pub turn_revision:ContentDigest,
    /// A response-driven selection must remain in this actual accepted round.
    /// None is the distinct explicit host-selected local observation route.
    pub delivery_round:Option<&'a ItemId>,
    /// Optional context activity projection; the exact turn revision is
    /// still required as a local source fence when counts are omitted.
    pub include_context:bool,
    pub reference_time:OffsetDateTime,
}

/// The exact projected record and host-only commitment. The named source,
/// session, revision and selected product never enter the neural row.
pub struct LocalMemoryFeatureSnapshot {
    revision:ContentDigest,
    features:LocalMemoryFeatureInput,
}
impl LocalMemoryFeatureSnapshot {
    pub fn revision(&self)->ContentDigest { self.revision }
    pub fn features(&self)->&LocalMemoryFeatureInput { &self.features }
}

impl RuntimeAssembly {
    /// Only the actual issued local root may supply this read, with the
    /// exact isolated ephemeral turn ledger and pinned own-project mount.
    /// A separately authorized Memory feature owner must check all selected
    /// fields and current rights; a Dream/Work grant does not cover this.
    /// No source access before that explicit live callback. No model is
    /// loaded, no resource reserved or information exported by this method.
    pub fn read_local_memory_feature_snapshot(&self,session:&AgentSession,handle:&TurnHandle,
        selected:&LocalMemoryFeatureSelection<'_>,
        mut current_access:impl FnMut(&LocalMemoryFeatureSelection<'_>)->bool)
        ->Option<LocalMemoryFeatureSnapshot> {
        let snapshot=|| {
            let revision=self.local_project_fact_turn_revision(session,handle)?;
            let (activity,_)=session.native_context_snapshot(handle)?;
            (self.local_project_fact_turn_revision(session,handle)==Some(revision)).then_some((revision,activity))
        };
        self.read_local_memory_projection(session.id(),&handle.turn_id,selected,snapshot,&mut current_access)
    }

    fn read_local_memory_projection(&self,session:&SessionId,turn:&TurnId,selected:&LocalMemoryFeatureSelection<'_>,
        turn_snapshot:impl Fn()->Option<(ContentDigest,TurnActivity)>,
        mut current_access:impl FnMut(&LocalMemoryFeatureSelection<'_>)->bool)
        ->Option<LocalMemoryFeatureSnapshot> {
        let p=selected.product;
        if [p.owner,p.release,p.partition,selected.source_revision,selected.turn_revision,selected.fact.revision]
            .iter().any(|digest|digest.as_bytes()==&[0;32])
            || selected.reference_time>OffsetDateTime::now_utc() {
            return None;
        }
        let delivery=|| selected.delivery_round.is_none_or(|round|
            self.feedback_tracker.as_ref().is_some_and(|tracker|tracker.delivered_project_revision_current(
                session.as_str(),turn,round,selected.name,selected.fact.revision)));
        let mut live=|| self.local_project_fact_source_revision()==Some(selected.source_revision)
            && turn_snapshot().is_some_and(|(revision,_)|revision==selected.turn_revision)
            && current_access(selected) && delivery()
            && self.local_project_fact_source_revision()==Some(selected.source_revision)
            && turn_snapshot().is_some_and(|(revision,_)|revision==selected.turn_revision)
            && delivery();
        if !live() { return None; }
        let observation=self.local_project_fact_source.as_ref()?.read_selected_memory_features(
            selected.source_revision,selected.name,selected.fact,&mut live)?;
        let context=if selected.include_context {
            let (revision,activity)=turn_snapshot()?;
            if revision!=selected.turn_revision { return None; }
            Some([activity.offered_records,activity.omitted_records,activity.used_records])
        } else { None };
        let features=observation.features(selected.reference_time,context)?;
        // Bind the immutable projection and every selected permission
        // dimension, never serialize the binding to the model.
        let bytes=serde_json::to_vec(&("harw.memory.local-feature-observation/v2",
            p.owner,p.release,p.partition,session,turn,
            selected.source_revision,selected.turn_revision,selected.delivery_round,selected.name,observation.revision(),
            selected.fact.feedback,observation.feedback_revision(),selected.include_context,
            selected.reference_time.unix_timestamp_nanos(),&features)).ok()?;
        if !live() { return None; }
        Some(LocalMemoryFeatureSnapshot { revision:ContentDigest::of(&bytes),features })
    }
}

/// Host-owned selection from the actual current accepted response, not an
/// arbitrary model-supplied fact name or a scan of all local memory.
pub struct LocalMemoryDeliveredSelection {
    product:LocalMemoryProductPin,
    name:String,
    fact:LocalMemoryFactSelection,
    source_revision:ContentDigest,
    turn_revision:ContentDigest,
    delivery_round:ItemId,
    include_context:bool,
    reference_time:OffsetDateTime,
}
impl LocalMemoryDeliveredSelection {
    pub fn selection(&self)->LocalMemoryFeatureSelection<'_> {
        LocalMemoryFeatureSelection { product:self.product,name:&self.name,fact:self.fact,
            source_revision:self.source_revision,turn_revision:self.turn_revision,
            delivery_round:Some(&self.delivery_round),include_context:self.include_context,
            reference_time:self.reference_time }
    }
}

/// The actual local root owns the selected product, source generation
/// and exact core response port. The host can move this binding and a
/// received ticket to a local worker, but not create either from a prompt.
pub struct LocalMemoryResponsePort {
    core:Arc<AcceptedContextPort>,
    gate:Arc<LocalMemoryFeatureGate>,
    scope:ContentDigest,
    source_revision:ContentDigest,
}
impl LocalMemoryResponsePort {
    pub fn turn_port(&self)->Arc<AcceptedContextPort> { Arc::clone(&self.core) }
    pub fn product_pin(&self)->LocalMemoryProductPin { self.gate.policy.product }
}

/// Explicit configuration from the independently authorized local product
/// host. This type is not deserializable from model requests or registered
/// as a tool. A scope is an exact project/part/policy/principal commitment,
/// not a wildcard, storage node or generic Memory/Dream permission.
#[derive(Clone,Copy,PartialEq,Eq)]
pub struct LocalMemoryFeaturePolicy {
    pub scope:ContentDigest,
    pub product:LocalMemoryProductPin,
    pub allow_revision_feedback:bool,
    pub allow_turn_context:bool,
    pub slots:u16,
    pub max_millis:u32,
}
impl LocalMemoryFeaturePolicy {
    pub fn valid(self)->bool {
        [self.scope,self.product.owner,self.product.release,self.product.partition]
            .iter().all(|d| d.as_bytes()!=&[0;32])
            && (1..=256).contains(&self.slots) && self.max_millis!=0
    }
    fn admits(self,selected:&LocalMemoryFeatureSelection<'_>,scope:ContentDigest)->bool {
        self.scope==scope && self.product==selected.product
            && (!selected.fact.feedback || self.allow_revision_feedback)
            && (!selected.include_context || self.allow_turn_context)
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum LocalMemoryFeatureRefusal { Disabled,Denied,Busy,Stale }

/// One actual runtime assembly owns the whole pool. Revocation is terminal;
/// an expired or revoked permit still occupies its slot until actual cleanup.
pub(super) struct LocalMemoryFeatureGate {
    policy:LocalMemoryFeaturePolicy,
    slots:Arc<Semaphore>,
    revoked:AtomicBool,
}
impl LocalMemoryFeatureGate {
    fn new(policy:LocalMemoryFeaturePolicy)->Option<Self> {
        policy.valid().then(||Self { policy,slots:Arc::new(Semaphore::new(usize::from(policy.slots))),
            revoked:AtomicBool::new(false) })
    }
    fn live(&self)->bool { !self.revoked.load(Ordering::Acquire) }
    fn revoke(&self) { self.revoked.store(true,Ordering::Release); }
    fn hold(&self,reviewed_slots:u16,reviewed_millis:u32)->Result<OwnedSemaphorePermit,LocalMemoryFeatureRefusal> {
        if !self.live() { return Err(LocalMemoryFeatureRefusal::Stale); }
        if reviewed_slots==0 || reviewed_slots>256 || reviewed_millis==0
            || self.policy.slots>reviewed_slots || self.policy.max_millis>reviewed_millis {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        let permit=Arc::clone(&self.slots).try_acquire_owned().map_err(|_|LocalMemoryFeatureRefusal::Busy)?;
        if !self.live() { return Err(LocalMemoryFeatureRefusal::Stale); }
        Ok(permit)
    }
}

/// Non-cloneable permit for one exact selected anonymous input, carrying
/// the original root/turn and owned pool slot. Never construct from JSON.
pub struct LocalMemoryFeatureReservation<'a> {
    assembly:&'a RuntimeAssembly,
    session:&'a AgentSession,
    handle:&'a TurnHandle,
    selected:LocalMemoryFeatureSelection<'a>,
    gate:Arc<LocalMemoryFeatureGate>,
    deadline:Instant,
    snapshot:LocalMemoryFeatureSnapshot,
    _permit:OwnedSemaphorePermit,
}
impl LocalMemoryFeatureReservation<'_> {
    pub fn revision(&self)->ContentDigest { self.snapshot.revision() }
    pub fn features(&self)->&LocalMemoryFeatureInput { self.snapshot.features() }
    pub fn deadline(&self)->Instant { self.deadline }

    /// The actual original control and installed owner revocation can stop
    /// cooperative computation even while the host is borrowing the turn.
    pub fn abort_probe(&self)->Option<impl Fn()->bool+Send+Sync+'static> {
        let abort=self.session.native_turn_abort_probe(self.handle)?;
        let gate=Arc::clone(&self.gate);
        let deadline=self.deadline;
        Some(move || !gate.live() || Instant::now()>=deadline || abort())
    }

    /// Repeat the exact descriptor/fact/feedback/context projection, not
    /// just the scope digest. A stale/revoked/expired result is discarded.
    pub fn current(&self)->bool {
        let live=|| self.gate.live() && Instant::now()<self.deadline
            && self.assembly.local_memory_feature_policy_scope().is_some_and(|scope|
                self.gate.policy.admits(&self.selected,scope))
            && self.session.native_optional_remaining_wall(self.handle).is_some();
        live() && self.assembly.read_local_memory_feature_snapshot(self.session,self.handle,&self.selected,
            |_|live()).is_some_and(|fresh|fresh.revision()==self.snapshot.revision())
            && live()
    }
}

/// Borrow only the owned event, runtime owner, and exact selected revision.
/// No AgentSession/TurnHandle borrow survives the foreground call.
pub struct AcceptedLocalMemoryReservation<'a> {
    assembly:&'a RuntimeAssembly,
    port:&'a LocalMemoryResponsePort,
    work:&'a AcceptedContextWork,
    selected:LocalMemoryFeatureSelection<'a>,
    deadline:Instant,
    snapshot:LocalMemoryFeatureSnapshot,
    _permit:OwnedSemaphorePermit,
}
impl AcceptedLocalMemoryReservation<'_> {
    pub fn revision(&self)->ContentDigest { self.snapshot.revision() }
    pub fn features(&self)->&LocalMemoryFeatureInput { self.snapshot.features() }
    pub fn deadline(&self)->Instant { self.deadline }
    pub fn abort_probe(&self)->impl Fn()->bool+Send+Sync+'static {
        let abort=self.work.abort_probe();
        let gate=Arc::clone(&self.port.gate);
        let deadline=self.deadline;
        move || !gate.live() || Instant::now()>=deadline || abort()
    }
    pub fn current(&self)->bool {
        let live=|| self.port.gate.live() && Instant::now()<self.deadline && self.work.is_live();
        live() && self.assembly.read_accepted_local_memory_projection(self.port,self.work,&self.selected,
            |_|live()).is_some_and(|fresh|fresh.revision()==self.snapshot.revision())
            && live()
    }
}

impl RuntimeAssembly {
    /// Resolve a live local scope for the trusted host to compare against
    /// its separately selected policy. Merely reading this pin grants nothing.
    pub fn local_memory_feature_policy_scope(&self)->Option<ContentDigest> {
        self.local_context_ledger.as_ref()?;
        let source=self.local_project_fact_source_revision()?;
        let memory=&self.home_context.memory;
        memory.recheck_pinned_policy().ok()?;
        if !self.sandbox.permissions().contains(harw_authority::Permission::ReadWorkspace)
            || self.sandbox.workspace().canonical_root()!=memory.project_root() { return None; }
        let bytes=serde_json::to_vec(&("harw.memory.local-feature-policy-scope/v1",
            &self.spec.principal,memory.project_root(),memory.project()?.as_str(),memory.part()?.as_str(),
            memory.policy_revision()?)).ok()?;
        if self.local_project_fact_source_revision()?!=source { return None; }
        Some(ContentDigest::of(&bytes))
    }

    /// Host-only opt-in, after the actual root has been issued. The caller
    /// must select the policy independently of prompt/model arguments.
    /// No default, replacement, project-file override or new service.
    pub fn install_local_memory_feature_policy(&self,policy:LocalMemoryFeaturePolicy)
        ->Result<(),LocalMemoryFeatureRefusal> {
        if !policy.valid() || self.local_memory_feature_policy_scope()!=Some(policy.scope) {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        let gate=Arc::new(LocalMemoryFeatureGate::new(policy).ok_or(LocalMemoryFeatureRefusal::Denied)?);
        self.local_memory_feature_gate.set(Some(Arc::clone(&gate))).map_err(|_|LocalMemoryFeatureRefusal::Denied)?;
        // A root close or policy change racing installation cannot revive it.
        if !gate.live() || self.local_memory_feature_policy_scope()!=Some(policy.scope) {
            gate.revoke();
            return Err(LocalMemoryFeatureRefusal::Stale);
        }
        Ok(())
    }

    /// Terminal for this assembly, including any outstanding permits.
    pub fn revoke_local_memory_feature_policy(&self) {
        // Sealing an empty slot is terminal too; installation racing a
        // close cannot create a fresh pool after this call.
        let _=self.local_memory_feature_gate.set(None);
        if let Some(Some(gate))=self.local_memory_feature_gate.get() { gate.revoke(); }
    }

    /// The shared mailbox owner reads only an independently installed,
    /// currently valid product window. No source read or reservation.
    #[cfg(unix)]
    pub(super) fn local_memory_response_window(&self,product:LocalMemoryProductPin)
        ->Result<Duration,LocalMemoryFeatureRefusal> {
        let gate=self.local_memory_feature_gate.get().and_then(Option::as_ref)
            .ok_or(LocalMemoryFeatureRefusal::Disabled)?;
        let scope=self.local_memory_feature_policy_scope().ok_or(LocalMemoryFeatureRefusal::Stale)?;
        if !gate.live() || gate.policy.product!=product || gate.policy.scope!=scope {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        Ok(Duration::from_millis(u64::from(gate.policy.max_millis)).min(Duration::from_secs(60)))
    }

    /// The independent host first installs a local Memory policy. Only its
    /// actual issued root can create a response mailbox for a selected
    /// product. Defaults remain off; the host wires this into TurnControl.
    pub fn open_local_memory_response_port(&self,product:LocalMemoryProductPin,
        max_offers:u32)->Result<(LocalMemoryResponsePort,tokio::sync::mpsc::Receiver<AcceptedContextWork>),
            LocalMemoryFeatureRefusal> {
        let gate=self.local_memory_feature_gate.get().and_then(Option::as_ref)
            .ok_or(LocalMemoryFeatureRefusal::Disabled)?;
        let scope=self.local_memory_feature_policy_scope().ok_or(LocalMemoryFeatureRefusal::Stale)?;
        if !gate.live() || gate.policy.product!=product || gate.policy.scope!=scope {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        let (core,receiver)=self.local_accepted_mailbox.open(&self.root_session_id,
            Duration::from_millis(u64::from(gate.policy.max_millis)).min(Duration::from_secs(60)),max_offers)
            .map_err(|why|match why {
                super::local_accepted_observation::MailboxRefusal::Busy=>LocalMemoryFeatureRefusal::Busy,
                super::local_accepted_observation::MailboxRefusal::Closed=>LocalMemoryFeatureRefusal::Stale,
                super::local_accepted_observation::MailboxRefusal::Invalid=>LocalMemoryFeatureRefusal::Denied,
            })?;
        match self.bind_local_memory_response_port(product,&core) {
            Ok(port)=>Ok((port,receiver)),
            Err(error)=>{core.close();Err(error)}
        }
    }

    /// Join an already opened original-root mailbox without creating a
    /// second queue/ticket. The host still needs this independent Memory
    /// policy and exact source; a Workbench grant or mailbox is not enough.
    pub fn bind_local_memory_response_port(&self,product:LocalMemoryProductPin,
        core:&Arc<AcceptedContextPort>)->Result<LocalMemoryResponsePort,LocalMemoryFeatureRefusal> {
        let gate=self.local_memory_feature_gate.get().and_then(Option::as_ref)
            .ok_or(LocalMemoryFeatureRefusal::Disabled)?;
        let scope=self.local_memory_feature_policy_scope().ok_or(LocalMemoryFeatureRefusal::Stale)?;
        let source_revision=self.local_project_fact_source_revision().ok_or(LocalMemoryFeatureRefusal::Stale)?;
        if !gate.live() || gate.policy.product!=product || gate.policy.scope!=scope
            || !self.local_accepted_mailbox.owns(core) { return Err(LocalMemoryFeatureRefusal::Denied); }
        if !gate.live() || self.local_memory_feature_policy_scope()!=Some(scope)
            || self.local_project_fact_source_revision()!=Some(source_revision)
            || !self.local_accepted_mailbox.owns(core) { return Err(LocalMemoryFeatureRefusal::Stale); }
        Ok(LocalMemoryResponsePort { core:Arc::clone(core),gate:Arc::clone(gate),scope,source_revision })
    }

    fn accepted_memory_turn_snapshot(&self,port:&LocalMemoryResponsePort,work:&AcceptedContextWork)
        ->Option<(ContentDigest,TurnActivity)> {
        let gate=self.local_memory_feature_gate.get()?.as_ref()?;
        let live=|| Arc::ptr_eq(gate,&port.gate) && gate.live() && self.local_accepted_mailbox.owns(&port.core) && port.core.owns(work)
            && work.session_id()==&self.root_session_id
            && work.deadline_within(Duration::from_millis(u64::from(gate.policy.max_millis))).is_some()
            && gate.policy.scope==port.scope && self.local_memory_feature_policy_scope()==Some(port.scope)
            && self.local_project_fact_source_revision()==Some(port.source_revision);
        self.local_context_ledger.as_ref()?;
        if !live() { return None; }
        let ledger=self.context_ledger.as_ref()?;
        let (activity,sequence)=work.snapshot_for(ledger)?;
        // Distinct origin from a synchronous manually selected root turn.
        // Includes the exact observed response ID and physical sink fence.
        let bytes=serde_json::to_vec(&("harw.memory.accepted-root-turn-observation/v1",
            port.source_revision,work.session_id(),work.turn_id(),work.round_id(),sequence.get(),
            activity.offered_records,activity.omitted_records,activity.used_records)).ok()?;
        if !live() || work.snapshot_for(ledger)!=Some((activity,sequence)) || !live() { return None; }
        Some((ContentDigest::of(&bytes),activity))
    }

    /// The actual accepted response ticket is the only input to automatic
    /// source selection. A bounded tracker returns only exact own-project
    /// fact revisions. All data remains in the trusted local owner.
    pub fn select_accepted_local_memory_features(&self,port:&LocalMemoryResponsePort,work:&AcceptedContextWork)
        ->Option<Vec<LocalMemoryDeliveredSelection>> {
        let (turn_revision,_)=self.accepted_memory_turn_snapshot(port,work)?;
        let tracker=self.feedback_tracker.as_ref()?;
        let rows=tracker.delivered_project_revisions(work.session_id().as_str(),work.turn_id(),work.round_id())?;
        let reference_time=OffsetDateTime::now_utc();
        if self.accepted_memory_turn_snapshot(port,work).map(|(revision,_)|revision)!=Some(turn_revision)
            || tracker.delivered_project_revisions(work.session_id().as_str(),work.turn_id(),work.round_id()).as_ref()!=Some(&rows)
            || self.accepted_memory_turn_snapshot(port,work).map(|(revision,_)|revision)!=Some(turn_revision) {
            return None;
        }
        Some(rows.into_iter().map(|(name,revision)|LocalMemoryDeliveredSelection {
            product:port.gate.policy.product,name,fact:LocalMemoryFactSelection {
                revision,feedback:port.gate.policy.allow_revision_feedback },
            source_revision:port.source_revision,turn_revision,delivery_round:work.round_id().clone(),
            include_context:port.gate.policy.allow_turn_context,reference_time,
        }).collect())
    }

    fn read_accepted_local_memory_projection(&self,port:&LocalMemoryResponsePort,work:&AcceptedContextWork,
        selected:&LocalMemoryFeatureSelection<'_>,mut current:impl FnMut(&LocalMemoryFeatureSelection<'_>)->bool)
        ->Option<LocalMemoryFeatureSnapshot> {
        if selected.delivery_round!=Some(work.round_id()) || selected.source_revision!=port.source_revision
            || !port.gate.policy.admits(selected,port.scope) { return None; }
        self.read_local_memory_projection(work.session_id(),work.turn_id(),selected,
            ||self.accepted_memory_turn_snapshot(port,work),|selection|port.gate.live() && current(selection))
    }

    /// Revalidate an already computed result against its original live
    /// accepted event and exact source observation. The caller still owns
    /// the event; this performs no inference, scheduling or persistence.
    pub fn accepted_local_memory_observation_current(&self,port:&LocalMemoryResponsePort,
        work:&AcceptedContextWork,selected:&LocalMemoryFeatureSelection<'_>,expected:ContentDigest)->bool {
        self.read_accepted_local_memory_projection(port,work,selected,|_|work.is_live())
            .is_some_and(|snapshot|snapshot.revision()==expected) && work.is_live()
    }

    /// Reserve actual compute before projection, under the exact product
    /// policy, original response ticket, source generation and deadline.
    /// No duplicate or detached AgentSession construction.
    pub fn reserve_accepted_local_memory_features<'a>(&'a self,port:&'a LocalMemoryResponsePort,
        work:&'a AcceptedContextWork,selected:LocalMemoryFeatureSelection<'a>,
        reviewed_slots:u16,reviewed_millis:u32)->Result<AcceptedLocalMemoryReservation<'a>,LocalMemoryFeatureRefusal> {
        if !port.gate.policy.admits(&selected,port.scope) || selected.delivery_round!=Some(work.round_id())
            || selected.source_revision!=port.source_revision { return Err(LocalMemoryFeatureRefusal::Denied); }
        if self.accepted_memory_turn_snapshot(port,work).map(|(revision,_)|revision)!=Some(selected.turn_revision) {
            return Err(LocalMemoryFeatureRefusal::Stale);
        }
        let deadline=work.deadline_within(Duration::from_millis(u64::from(port.gate.policy.max_millis)))
            .ok_or(LocalMemoryFeatureRefusal::Stale)?;
        let permit=port.gate.hold(reviewed_slots,reviewed_millis)?;
        let live=|| port.gate.live() && work.is_live() && Instant::now()<deadline;
        let snapshot=self.read_accepted_local_memory_projection(port,work,&selected,|_|live())
            .ok_or(LocalMemoryFeatureRefusal::Stale)?;
        if !live() { return Err(LocalMemoryFeatureRefusal::Stale); }
        Ok(AcceptedLocalMemoryReservation { assembly:self,port,work,selected,deadline,snapshot,_permit:permit })
    }

    /// Discover only selected project revisions from the actual current
    /// feedback tracker's accepted model response. This is a source-selection
    /// step, not compute admission, truth, learning or automatic dispatch.
    /// The installed policy selects optional lanes; no prompt or raw text
    /// is needed to reconstruct the accepted facts.
    pub fn select_delivered_local_memory_features(&self,session:&AgentSession,handle:&TurnHandle,
        round:&ItemId)->Option<Vec<LocalMemoryDeliveredSelection>> {
        let gate=self.local_memory_feature_gate.get()?.as_ref()?;
        let scope=self.local_memory_feature_policy_scope()?;
        let source_revision=self.local_project_fact_source_revision()?;
        let turn_revision=self.local_project_fact_turn_revision(session,handle)?;
        let live=|| gate.live() && gate.policy.scope==scope
            && self.local_memory_feature_policy_scope()==Some(scope)
            && self.local_project_fact_source_revision()==Some(source_revision)
            && self.local_project_fact_turn_revision(session,handle)==Some(turn_revision)
            && session.native_optional_remaining_wall(handle).is_some();
        if !live() { return None; }
        let tracker=self.feedback_tracker.as_ref()?;
        let rows=tracker.delivered_project_revisions(session.id().as_str(),&handle.turn_id,round)?;
        let reference_time=OffsetDateTime::now_utc();
        if !live() || tracker.delivered_project_revisions(session.id().as_str(),&handle.turn_id,round).as_ref()!=Some(&rows)
            || !live() { return None; }
        Some(rows.into_iter().map(|(name,revision)|LocalMemoryDeliveredSelection {
            product:gate.policy.product,name,fact:LocalMemoryFactSelection {
                revision,feedback:gate.policy.allow_revision_feedback },
            source_revision,turn_revision,delivery_round:round.clone(),
            include_context:gate.policy.allow_turn_context,reference_time,
        }).collect())
    }

    /// Admit a real optional operation under the original local control and
    /// installed policy. The reviewed package ceilings come from the trusted
    /// typed linker. No raw fact transfer, Dream, learning or provider call.
    pub fn reserve_local_memory_features<'a>(&'a self,session:&'a AgentSession,handle:&'a TurnHandle,
        selected:LocalMemoryFeatureSelection<'a>,reviewed_slots:u16,reviewed_millis:u32)
        ->Result<LocalMemoryFeatureReservation<'a>,LocalMemoryFeatureRefusal> {
        let gate=self.local_memory_feature_gate.get().and_then(Option::as_ref).ok_or(LocalMemoryFeatureRefusal::Disabled)?;
        let scope=self.local_memory_feature_policy_scope().ok_or(LocalMemoryFeatureRefusal::Stale)?;
        if !gate.policy.admits(&selected,scope) { return Err(LocalMemoryFeatureRefusal::Denied); }
        let started=Instant::now();
        let remaining=session.native_optional_remaining_wall(handle).ok_or(LocalMemoryFeatureRefusal::Stale)?;
        let deadline=started.checked_add(remaining.min(Duration::from_millis(u64::from(gate.policy.max_millis))))
            .ok_or(LocalMemoryFeatureRefusal::Stale)?;
        let permit=gate.hold(reviewed_slots,reviewed_millis)?;
        let live=|| gate.live() && Instant::now()<deadline
            && self.local_memory_feature_policy_scope()==Some(scope)
            && session.native_optional_remaining_wall(handle).is_some();
        let snapshot=self.read_local_memory_feature_snapshot(session,handle,&selected,
            |_|live()).ok_or(LocalMemoryFeatureRefusal::Stale)?;
        if !live() { return Err(LocalMemoryFeatureRefusal::Stale); }
        Ok(LocalMemoryFeatureReservation { assembly:self,session,handle,selected,gate:Arc::clone(gate),
            deadline,snapshot,_permit:permit })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy()->LocalMemoryFeaturePolicy {
        let digest=|s:&[u8]|ContentDigest::of(s);
        LocalMemoryFeaturePolicy { scope:digest(b"scope"),product:LocalMemoryProductPin {
            owner:digest(b"owner"),release:digest(b"release"),partition:digest(b"partition") },
            allow_revision_feedback:false,allow_turn_context:true,slots:1,max_millis:100 }
    }

    #[test]
    fn installed_pool_is_bounded_and_revocation_does_not_replace_a_holder() {
        let p=policy();
        let gate=LocalMemoryFeatureGate::new(p).unwrap();
        assert!(matches!(gate.hold(1,99),Err(LocalMemoryFeatureRefusal::Denied)));
        assert!(matches!(gate.hold(0,100),Err(LocalMemoryFeatureRefusal::Denied)));
        let permit=gate.hold(2,200).unwrap();
        assert!(matches!(gate.hold(1,100),Err(LocalMemoryFeatureRefusal::Busy)));
        gate.revoke();
        assert_eq!(gate.slots.available_permits(),0);
        assert!(matches!(gate.hold(1,100),Err(LocalMemoryFeatureRefusal::Stale)));
        drop(permit);
        assert_eq!(gate.slots.available_permits(),1);
        assert!(matches!(gate.hold(1,100),Err(LocalMemoryFeatureRefusal::Stale)));
    }

    #[test]
    fn policy_does_not_admit_other_product_scope_or_optional_channels() {
        let p=policy();
        let mut s=LocalMemoryFeatureSelection { product:p.product,name:"fixture",
            fact:LocalMemoryFactSelection { revision:ContentDigest::of(b"fact"),feedback:false },
            source_revision:ContentDigest::of(b"source"),turn_revision:ContentDigest::of(b"turn"),delivery_round:None,
            include_context:true,reference_time:OffsetDateTime::UNIX_EPOCH };
        assert!(p.admits(&s,p.scope));
        assert!(!p.admits(&s,ContentDigest::of(b"other scope")));
        s.fact.feedback=true;
        assert!(!p.admits(&s,p.scope));
        s.fact.feedback=false;
        s.product.release=ContentDigest::of(b"other release");
        assert!(!p.admits(&s,p.scope));
    }
}
