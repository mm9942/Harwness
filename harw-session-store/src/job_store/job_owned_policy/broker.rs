//! An explicit, process-local rendezvous for an independently authenticated
//! local TUI and the original worker. This is not a persisted approval,
//! a job pause/unblock, a generic tool, or a model grant. A remote or separate
//! process requires a separate authenticated transport, never a forged
//! principal reconstructed from a response file. Calls that inspect a
//! current job row must run on the host's blocking executor, not a UI or
//! Tokio reactor, and never while holding a job mutation lock.
use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Mutex,TryLockError,mpsc::{self,Receiver,SyncSender,TryRecvError}};

/// Only the exact scoped operator can see this host review view. It holds
/// the actual pending notice and its immutable policy, not source contents,
/// an executable grant or any lease credential.
#[derive(Clone)]
pub struct JobOwnedPolicyNotice {
    pub request:ItemId,
    pub digest:ContentDigest,
    pub policy:JobOwnedReviewPolicy,
    pub notice:String,
}
struct Entry {
    pending:PendingJobOwnedPolicy,
    deliver:SyncSender<R<ApprovedJobOwnedPolicy>>,
    cancelled:Arc<AtomicBool>,
}
struct BrokerInner {
    store:Weak<JobStore>,
    max_pending:usize,
    in_flight:AtomicUsize,
    entries:Mutex<BTreeMap<String,Entry>>,
}
impl BrokerInner{
    // Cheap lifecycle pruning only. No raw job reads or source IO from
    // worker polling; exact live row checks occur on publish/view/response.
    fn prune(entries:&mut BTreeMap<String,Entry>){
        entries.retain(|_,entry|{
            let binding=&entry.pending.binding;
            let refusal=if entry.cancelled.load(Ordering::Acquire) || binding.owner_live.upgrade().is_none_or(|live|!live.load(Ordering::Acquire)){
                Some(E::Revoked)
            }else if Timestamp::now()>=binding.policy.expires_at{Some(E::Expired)}else{None};
            if let Some(error)=refusal{let _=entry.deliver.try_send(Err(error));false}else{true}
        });
    }
}
/// Deliberately opt-in; the composition root retains this broker and hands
/// its trusted operator ingress a reference (not a serialized approval).
pub struct JobOwnedPolicyBroker {
    inner:Arc<BrokerInner>,
}
impl JobOwnedPolicyBroker {
    pub fn new(jobs:&Arc<JobStore>,max_pending:usize)->Option<Self>{
        (1..=32).contains(&max_pending).then(||Self{inner:Arc::new(BrokerInner{
            store:Arc::downgrade(jobs),max_pending,in_flight:AtomicUsize::new(0),entries:Mutex::new(BTreeMap::new()),
        })})
    }

    /// The actual pending object moves into the broker exactly once. A
    /// failed publication drops it; no implicit retry, new issuer or refund.
    pub fn publish(&self,pending:PendingJobOwnedPolicy)->R<JobOwnedPolicyTicket>{
        let jobs=self.inner.store.upgrade().ok_or(E::Revoked)?;
        pending.binding.check(&jobs)?;
        let mut entries=self.inner.entries.lock().map_err(|_|E::Revoked)?;
        BrokerInner::prune(&mut entries);
        if entries.len().saturating_add(self.inner.in_flight.load(Ordering::Acquire))>=self.inner.max_pending{return Err(E::Exhausted);}
        if entries.values().any(|e|e.pending.binding.policy.work==pending.binding.policy.work){
            return Err(E::AlreadyPrepared);
        }
        let request=pending.request().clone();
        let key=request.as_str().to_owned();
        if entries.contains_key(&key){return Err(E::AlreadyPrepared);}
        let (deliver,receive)=mpsc::sync_channel(1);
        let cancelled=Arc::new(AtomicBool::new(false));
        entries.insert(key,Entry{pending,deliver,cancelled:cancelled.clone()});
        Ok(JobOwnedPolicyTicket{broker:Arc::downgrade(&self.inner),request,receive,cancelled,finished:false})
    }

    /// Exact human/scope-filtered projection. No generic enumeration or
    /// model principal may see this. Current row checks are cooperative and
    /// non-renewing; a displayed notice still requires exact response.
    pub fn pending_for(&self,principal:&Principal,tenant:&TenantId,workspace:&WorkspaceId)
        ->R<Vec<JobOwnedPolicyNotice>>{
        if !authenticated_local_tui(principal){return Err(E::Denied);}
        let jobs=self.inner.store.upgrade().ok_or(E::Revoked)?;
        let mut entries=self.inner.entries.lock().map_err(|_|E::Revoked)?;
        BrokerInner::prune(&mut entries);
        let mut stale=Vec::new();
        let mut result=Vec::new();
        for (key,entry) in entries.iter(){
            let pending=&entry.pending;
            if !pending.binding.allows_human(principal,tenant,workspace){continue;}
            if let Err(error)=pending.binding.check(&jobs){
                stale.push((key.clone(),error));
                continue;
            }
            if entry.cancelled.load(Ordering::Acquire){stale.push((key.clone(),E::Revoked));continue;}
            let Some(notice)=pending.notice() else{stale.push((key.clone(),E::InvalidDeclaration));continue;};
            result.push(JobOwnedPolicyNotice{request:pending.request.clone(),digest:pending.digest,
                policy:pending.binding.policy.clone(),notice});
        }
        for (key,error) in stale{
            if let Some(entry)=entries.remove(&key){let _=entry.deliver.try_send(Err(error));}
        }
        Ok(result)
    }

    /// Trusted ingress provides the actual authenticated local TUI
    /// Principal. A wrong actor/scope/request cannot consume another
    /// operator's pending object. Only ApprovedOnce or explicit rejection
    /// can remove the exact reviewed request. Preparing is not delivery. No approved owner goes back
    /// to the decision surface: only the original worker ticket receives it.
    pub fn prepare_response(&self,response:JobOwnedPolicyResponse<'_>)->R<PreparedJobPolicyDecision>{
        if !authenticated_local_tui(response.principal){return Err(E::Denied);}
        let jobs=self.inner.store.upgrade().ok_or(E::Revoked)?;
        let entry={
            let mut entries=self.inner.entries.lock().map_err(|_|E::Revoked)?;
            BrokerInner::prune(&mut entries);
            let key=response.request.as_str();
            let pending=&entries.get(key).ok_or(E::Denied)?.pending;
            if !pending.binding.allows_human(response.principal,response.tenant,response.workspace){
                return Err(E::Denied);
            }
            if pending.digest!=response.digest{return Err(E::ReviewMismatch);}
            if !matches!(response.decision,ReviewDecision::ApprovedOnce|ReviewDecision::Rejected){
                return Err(E::Denied);
            }
            let entry=entries.remove(key).ok_or(E::Denied)?;
            self.inner.in_flight.fetch_add(1,Ordering::AcqRel);
            entry
        };
        let slot=DecisionSlot(Arc::downgrade(&self.inner));
        // Recheck the live original owner outside the broker mutex. The
        // removal is one-way, including when a worker drops its receiver
        // concurrently or a lease changes while an operator answers.
        if entry.cancelled.load(Ordering::Acquire){return Err(E::Revoked);}
        let principal=(*response.principal).clone();
        let owner_live=entry.pending.binding.owner_live.clone();
        let expiry=entry.pending.binding.policy.expires_at;
        let rejected=response.decision==ReviewDecision::Rejected;
        let result=if rejected {
            entry.pending.binding.check(&jobs).and(Err(E::Denied))
        }else{entry.pending.resolve(&jobs,response)};
        let status=match &result{
            Ok(_)=>Ok(()),
            Err(E::Denied) if rejected=>Ok(()),
            Err(error)=>Err(*error),
        };
        if entry.cancelled.load(Ordering::Acquire){return Err(E::Revoked);}
        Ok(PreparedJobPolicyDecision{slot,principal,owner_live,expiry,
            cancelled:entry.cancelled, deliver:entry.deliver, result:Some(result),status})
    }

    #[cfg(test)]
    fn respond(&self,response:JobOwnedPolicyResponse<'_>)->R<()>{
        let principal=response.principal;
        self.prepare_response(response)?.commit(principal)
    }
}

/// A reserved slot stays charged while a prepared response waits at the
/// independent host decision fence. No unbounded set of in-flight notices.
struct DecisionSlot(Weak<BrokerInner>);
impl Drop for DecisionSlot{
    fn drop(&mut self){
        if let Some(broker)=self.0.upgrade(){broker.in_flight.fetch_sub(1,Ordering::AcqRel);}
    }
}

/// The exact response was checked against the original job row, but has not
/// been delivered or committed as a human decision yet. Move-only, not
/// serializable; dropping it refuses the ticket via channel closure. Only
/// trusted composition may commit within its authenticated decision fence.
#[must_use]
pub struct PreparedJobPolicyDecision{
    slot:DecisionSlot,
    principal:Principal,
    owner_live:Weak<AtomicBool>,
    expiry:Timestamp,
    cancelled:Arc<AtomicBool>,
    deliver:SyncSender<R<ApprovedJobOwnedPolicy>>,
    result:Option<R<ApprovedJobOwnedPolicy>>,
    status:R<()>,
}
impl PreparedJobPolicyDecision{
    /// Final delivery does no job-store I/O. The original owner is checked
    /// again by the worker at each reservation; this is not a lease renewal.
    pub fn commit(mut self,principal:&Principal)->R<()>{
        if &self.principal!=principal{return Err(E::Denied);}
        let _broker=self.slot.0.upgrade().ok_or(E::Revoked)?;
        if self.cancelled.load(Ordering::Acquire)
            || self.owner_live.upgrade().is_none_or(|live|!live.load(Ordering::Acquire)){
            return Err(E::Revoked);
        }
        if Timestamp::now()>=self.expiry{return Err(E::Expired);}
        let result=self.result.take().ok_or(E::AlreadySelected)?;
        self.deliver.try_send(result).map_err(|_|E::Revoked)?;
        self.status
    }
}

/// Nonblocking result for the original worker. Dropping this handle
/// removes the pending entry and retires the rendezvous. No synthetic
/// approval, indefinite wait, or retry after first response.
#[must_use]
pub struct JobOwnedPolicyTicket {
    broker:Weak<BrokerInner>,
    request:ItemId,
    receive:Receiver<R<ApprovedJobOwnedPolicy>>,
    cancelled:Arc<AtomicBool>,
    finished:bool,
}
impl JobOwnedPolicyTicket {
    pub fn request(&self)->&ItemId{&self.request}
    pub fn try_take(&mut self)->R<Option<ApprovedJobOwnedPolicy>>{
        if self.finished{return Err(E::AlreadySelected);}
        if let Some(broker)=self.broker.upgrade(){
            match broker.entries.try_lock(){
                Ok(mut entries)=>BrokerInner::prune(&mut entries),
                Err(TryLockError::WouldBlock)=>{},
                Err(TryLockError::Poisoned(_))=>{self.finished=true;return Err(E::Revoked);}
            };
        }
        match self.receive.try_recv(){
            Ok(result)=>{self.finished=true;result.map(Some)}
            Err(TryRecvError::Empty)=>Ok(None),
            Err(TryRecvError::Disconnected)=>{self.finished=true;Err(E::Revoked)}
        }
    }
}
impl Drop for JobOwnedPolicyTicket{
    fn drop(&mut self){
        self.cancelled.store(true,Ordering::Release);
        if let Some(broker)=self.broker.upgrade(){
            // Never wait behind a scoped operator listing. The cancellation
            // flag is already visible; the next broker operation prunes it.
            if let Ok(mut entries)=broker.entries.try_lock(){
                entries.remove(self.request.as_str());
            };
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use harw_job_core::{Budget,Job,JobKind,JobScope,RetryPolicy};
    use harw_types::{WorkId,job_owned_review::JobOwnedReviewPurpose};

    #[test]
    fn real_pending_policy_broker_is_scoped_one_shot_and_nonblocking()->Result<(),Box<dyn std::error::Error>>{
        let human=Principal::trusted_ingress(PrincipalKind::Human,"owner",IngressSurface::Tui,PermissionTier::Operator);
        let other=Principal::trusted_ingress(PrincipalKind::Human,"other",IngressSurface::Tui,PermissionTier::Operator);
        let model=Principal::trusted_ingress(PrincipalKind::Model,"owner",IngressSurface::Tui,PermissionTier::Operator);
        let not_tui=Principal::trusted_ingress(PrincipalKind::Human,"owner",IngressSurface::Mcp,PermissionTier::Operator);
        let tenant=TenantId::from_str("tenant");
        let workspace=WorkspaceId::from_str("workspace");
        let foreign=WorkspaceId::from_str("foreign");
        let digest=ContentDigest::of(b"synthetic release");
        for case in ["approved","rejected","retired","ticket-drop","broker-drop","foreign-broker","prepared-drop","prepared-retired","prepared-approved"]{
            let temp=tempfile::tempdir()?;
            let jobs=Arc::new(JobStore::new(temp.path()));
            let now=Timestamp::now();
            let mut job=Job::new(WorkId::new(),JobKind::Custom("work_driver".into()),Budget::unbounded(),
                RetryPolicy{max_attempts:1,base_delay:SignedDuration::from_secs(1),factor:1.0,
                    max_delay:SignedDuration::from_secs(1),jitter:0.0},now);
            job.mark_ready(now)?;
            let row=StoredJob{job,scope:JobScope::new(tenant.clone(),workspace.clone(),ApprovalActor::Operator{id:"owner".into()}),
                input:serde_json::json!({"goal_id":"g","plan_id":"p","requested_by":"owner","tenant":"tenant"}),
                submitted_at:now,not_before:now,lease:None,lease_epoch:0,completion:None,
                cancellation:None,revision:0,trace:None};
            jobs.admit(&row)?;
            let issued=jobs.claim_worker_exact_issued(&row,&ClaimRequest{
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
            let pending=jobs.prepare_job_owned_policy(&issued,policy.clone())?;
            if case=="foreign-broker"{
                let reopened=Arc::new(JobStore::new(temp.path()));
                let broker=JobOwnedPolicyBroker::new(&reopened,2).ok_or("broker")?;
                assert!(matches!(broker.publish(pending),Err(E::ForeignOwner)));
                assert_eq!(jobs.get(&row.job.id)?,before);
                continue;
            }
            assert!(JobOwnedPolicyBroker::new(&jobs,0).is_none());
            assert!(JobOwnedPolicyBroker::new(&jobs,33).is_none());
            let broker=JobOwnedPolicyBroker::new(&jobs,2).ok_or("broker")?;
            let mut ticket=broker.publish(pending)?;
            {let _busy=broker.inner.entries.lock().map_err(|_|E::Revoked)?;assert!(ticket.try_take()?.is_none());}
            assert!(broker.pending_for(&model,&tenant,&workspace).is_err());
            assert!(broker.pending_for(&not_tui,&tenant,&workspace).is_err());
            assert!(broker.pending_for(&other,&tenant,&workspace)?.is_empty());
            assert!(broker.pending_for(&human,&tenant,&foreign)?.is_empty());
            let notices=broker.pending_for(&human,&tenant,&workspace)?;
            assert_eq!(notices.len(),1);
            let notice=&notices[0];
            assert_eq!(&notice.request,ticket.request());
            assert_eq!(notice.policy,policy);
            if case=="broker-drop"{
                drop(broker);
                assert!(matches!(ticket.try_take(),Err(E::Revoked)));
                assert_eq!(jobs.get(&row.job.id)?,before);
                continue;
            }
            let respond=|principal:&Principal,workspace:&WorkspaceId,decision,digest|
                broker.respond(JobOwnedPolicyResponse{request:&notice.request,digest,decision,principal,tenant:&tenant,workspace});
            assert!(matches!(respond(&model,&workspace,ReviewDecision::ApprovedOnce,notice.digest),Err(E::Denied)));
            assert!(matches!(respond(&other,&workspace,ReviewDecision::ApprovedOnce,notice.digest),Err(E::Denied)));
            assert!(matches!(respond(&human,&foreign,ReviewDecision::ApprovedOnce,notice.digest),Err(E::Denied)));
            assert!(matches!(respond(&human,&workspace,ReviewDecision::ApprovedOnce,digest),Err(E::ReviewMismatch)));
            assert!(matches!(respond(&human,&workspace,ReviewDecision::Approved,notice.digest),Err(E::Denied)));
            assert_eq!(broker.pending_for(&human,&tenant,&workspace)?.len(),1);
            match case{
                "approved"=>{
                    respond(&human,&workspace,ReviewDecision::ApprovedOnce,notice.digest)?;
                    let approved=ticket.try_take()?.ok_or("approved")?;
                    assert_eq!(approved.remaining(),(2,1500));
                    assert_eq!(approved.review_digest(),notice.digest);
                    assert!(matches!(ticket.try_take(),Err(E::AlreadySelected)));
                    assert!(respond(&human,&workspace,ReviewDecision::ApprovedOnce,notice.digest).is_err());
                }
                "rejected"=>{
                    respond(&human,&workspace,ReviewDecision::Rejected,notice.digest)?;
                    assert!(matches!(ticket.try_take(),Err(E::Denied)));
                }
                "prepared-drop"|"prepared-retired"|"prepared-approved"=>{
                    let prepared=broker.prepare_response(JobOwnedPolicyResponse{
                        request:&notice.request,digest:notice.digest,decision:ReviewDecision::ApprovedOnce,
                        principal:&human,tenant:&tenant,workspace:&workspace,
                    })?;
                    assert!(ticket.try_take()?.is_none());
                    assert!(broker.pending_for(&human,&tenant,&workspace)?.is_empty());
                    assert_eq!(broker.inner.in_flight.load(Ordering::Acquire),1);
                    match case {
                        "prepared-drop"=>{drop(prepared);assert!(matches!(ticket.try_take(),Err(E::Revoked)));}
                        "prepared-retired"=>{
                            issued.retire_worker_source();
                            assert!(matches!(prepared.commit(&human),Err(E::Revoked)));
                            assert!(matches!(ticket.try_take(),Err(E::Revoked)));
                        }
                        "prepared-approved"=>{
                            prepared.commit(&human)?;
                            assert_eq!(ticket.try_take()?.ok_or("prepared")?.remaining(),(2,1500));
                        }
                        _=>unreachable!(),
                    }
                    assert_eq!(broker.inner.in_flight.load(Ordering::Acquire),0);
                }
                "retired"=>{
                    issued.retire_worker_source();
                    assert!(broker.pending_for(&human,&tenant,&workspace)?.is_empty());
                    assert!(matches!(ticket.try_take(),Err(E::Revoked)));
                }
                "ticket-drop"=>{
                    {let _busy=broker.inner.entries.lock().map_err(|_|E::Revoked)?;drop(ticket);}
                    assert!(broker.pending_for(&human,&tenant,&workspace)?.is_empty());
                    assert!(respond(&human,&workspace,ReviewDecision::ApprovedOnce,notice.digest).is_err());
                }
                _=>return Err("unknown fixture mode".into()),
            }
            assert_eq!(jobs.get(&row.job.id)?,before);
        }
        Ok(())
    }
}
