//! Optional physical pool for the second direct-job cognition stage.
//! It only accepts a correlated genuine encoder signal and the independent
//! move-only follow-up allowance. No default consumer, generic inference,
//! source reads, tool grants or domain effects are introduced.
use super::{job_owned_command::{CommandPolicyError,CommandPolicySignal},
    LinkedAdvice,LinkedCommandCognitionJunction};
use harw_native_model::{NativeModel,Error,Status};
use harw_native_model_bridge::work_state::{command_evidence_cpu::{CommandEvidenceCpu,CommandEvidenceCognitionInput},
    command_cognition_cpu::{CommandCognitionCpu,CommandCognitionReviews}};
use harw_session_store::{JobStore,job_store::{IssuedWorkerClaim,job_owned_policy::{
    BoundedJobOwnedPolicyReservation,PreparedCognitionFollowup,JobOwnedPolicyRefusal as E}}};
use harw_types::{ContentDigest,job_owned_review::{JobOwnedCognitionFollowup,JobOwnedCognitionRequest}};
use std::sync::{Arc,Weak};
use tokio::sync::{Semaphore,OwnedSemaphorePermit};

/// Explicit local limits for this independent model pool. May only narrow
/// the checked cognitive product and the separate projection row ceiling.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CommandCognitionLimits{
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
}

/// Exact linked products, checked junction and independent slots. No
/// factory construction or inference occurs when this object is built.
#[allow(dead_code)]
pub(crate) struct CommandCognitionPool{
    linked:Arc<LinkedCommandCognitionJunction>,
    limits:CommandCognitionLimits,
    slots:Arc<Semaphore>,
}

/// The exact physical pool allocation owns its permit before consuming the
/// store follow-up. Neither a different pool with identical bytes nor a
/// substituted request can use this handle. Non-cloneable.
#[must_use]
pub(crate) struct PreparedCommandCognition{
    pool:Weak<CommandCognitionPool>,
    owner:PreparedCognitionFollowup,
    _slot:OwnedSemaphorePermit,
}

/// An advisory only. Numeric output is still bound to the exact paired
/// request and original review source; it is not acceptance or an effect.
pub struct CommandCognitionAdvisory{
    request:JobOwnedCognitionRequest,
    reviews:CommandCognitionReviews,
}
impl CommandCognitionAdvisory{
    pub fn request(&self)->&JobOwnedCognitionRequest{&self.request}
    pub fn reviews(&self)->&CommandCognitionReviews{&self.reviews}
}

fn content(value:harw_agent_artifact::ArtifactDigest)->Option<ContentDigest>{value.to_hex().parse().ok()}

#[allow(dead_code)]
impl CommandCognitionPool{
    pub(crate) fn new(linked:Arc<LinkedCommandCognitionJunction>,limits:CommandCognitionLimits)->Option<Arc<Self>>{
        let compiled=linked.cognition.command_cognition_budget()?;
        if !compiled.valid() || !(1..=compiled.slots).contains(&limits.slots)
            || !(1..=compiled.max_millis).contains(&limits.max_millis)
            || !(1..=compiled.max_rows.min(linked.checked.spec().max_rows)).contains(&limits.max_rows){
            return None;
        }
        let pool=Arc::new(Self{linked,limits,slots:Arc::new(Semaphore::new(usize::from(limits.slots)))});
        pool.declaration()?;
        Some(pool)
    }
    pub(crate) fn matches_encoder(&self,encoder:&Arc<LinkedAdvice<CommandEvidenceCpu>>)->bool{
        Arc::ptr_eq(&self.linked.encoder,encoder)
    }
    pub(crate) fn declaration(&self)->Option<JobOwnedCognitionFollowup>{
        Some(JobOwnedCognitionFollowup{
            asset:content(self.linked.cognition.owner())?,release:content(self.linked.cognition.release())?,
            partition:content(self.linked.cognition.partition())?,junction_spec:content(self.linked.checked.spec_digest())?,
            program:content(self.linked.checked.program().digest())?,max_millis:self.limits.max_millis,
            max_rows:self.limits.max_rows,
        })
    }

    /// The physical host must already own a free downstream advisory
    /// delivery slot before calling this method. No waiting. A busy pool
    /// cannot consume the independently approved follow-up.
    pub(crate) fn prepare(self:&Arc<Self>,encoder:&Arc<LinkedAdvice<CommandEvidenceCpu>>,
        signal:&CommandPolicySignal,reservation:&mut BoundedJobOwnedPolicyReservation<'_>,
        jobs:&JobStore,issued:&IssuedWorkerClaim,mut live:impl FnMut()->bool)
        ->Result<PreparedCommandCognition,CommandPolicyError>{
        if !self.matches_encoder(encoder) || !live(){return Err(E::Revoked.into());}
        let request=signal.cognition_request(&self.linked.checked,self.limits.max_millis)
            .map_err(|_|E::ReviewMismatch)?;
        if request.rows>self.limits.max_rows{return Err(E::InvalidSource.into());}
        let slot=self.slots.clone().try_acquire_owned().map_err(|_|Error::Busy)?;
        let owner=reservation.take_cognition_followup(jobs,issued,request,&mut live)?;
        if !live(){return Err(E::Revoked.into());}
        Ok(PreparedCommandCognition{pool:Arc::downgrade(self),owner,_slot:slot})
    }

    /// Call on the same scoped blocking job lane as the original encoder,
    /// not a reactor or detached task. The held slot remains occupied
    /// through the second engine's cleanup and exact final control readback.
    pub(crate) fn review(self:&Arc<Self>,encoder:&Arc<LinkedAdvice<CommandEvidenceCpu>>,
        signal:&CommandPolicySignal,prepared:PreparedCommandCognition,
        jobs:&JobStore,issued:&IssuedWorkerClaim,external_abort:Arc<dyn Fn()->bool+Send+Sync>)
        ->Result<CommandCognitionAdvisory,CommandPolicyError>{
        let PreparedCommandCognition{pool,owner,_slot}=prepared;
        if !pool.ptr_eq(&Arc::downgrade(self)) || !self.matches_encoder(encoder)
            || external_abort(){return Err(E::Revoked.into());}
        let request=signal.cognition_request(&self.linked.checked,self.limits.max_millis)
            .map_err(|_|E::ReviewMismatch)?;
        if owner.request()!=&request || request.rows>self.limits.max_rows{return Err(E::ReviewMismatch.into());}
        let reservation=owner.reserve(jobs,issued,&request,||!external_abort())?;
        // Pure copy of the exact anonymous paired rows; never reopen the
        // source. The transport scope is the reviewed host descriptor, not
        // data visible to the cognitive model.
        let input=CommandEvidenceCognitionInput::from_rechecked_projection(
            signal.cognition().facts().clone(),signal.cognition().facts(),
            signal.output().clone())?;
        let scope=ContentDigest::of_domain_stream("harw.job-owned-command-cognition/v1",|writer|
            serde_json::to_writer(writer,&request)).map_err(|_|E::InvalidDeclaration)?;
        let probe=reservation.abort_probe();
        let other=external_abort.clone();
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(move||probe()||other());
        if abort(){return Err(E::Revoked.into());}
        let product=&self.linked.cognition;
        let pin=product.package_pin();
        let factory=product.factory();
        let model=NativeModel::<CommandCognitionCpu>::default();
        let started=model.start(pin,factory.interface,product.weights(),scope,|package|{
            if abort(){return Err(Error::Cancelled);}
            let engine=(factory.construct)(package)?;
            if abort(){return Err(Error::Cancelled);}
            Ok(engine)
        });
        let result=started.and_then(|()|{
            if abort(){return Err(Error::Cancelled);}
            let stop=abort.clone();
            model.infer_pinned_cancellable(scope,pin,input,move||stop())
        });
        let stopped=model.stop();
        let cleaned=model.status()==Status::Stopped;
        drop(model);
        stopped?;
        if !cleaned{return Err(Error::Unavailable.into());}
        let reviews=result?;
        if abort() || reviews.rows().len()!=usize::from(request.rows){return Err(E::Revoked.into());}
        let current=signal.cognition_request(&self.linked.checked,self.limits.max_millis)
            .map_err(|_|E::ReviewMismatch)?;
        if current!=request{return Err(E::ReviewMismatch.into());}
        reservation.finish(jobs,issued,&current,||!external_abort())?;
        if external_abort(){return Err(E::Revoked.into());}
        Ok(CommandCognitionAdvisory{request,reviews})
    }

    #[cfg(test)]
    pub(crate) fn available_slots(&self)->usize{self.slots.available_permits()}
}
