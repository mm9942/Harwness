//! Optional in-process history encoders. Goal and Plan are independently
//! reviewed, selected, resourced and linked. Nothing here starts a job,
//! promotes observations to evidence, persists tensors or trains a model.
use super::*;
use crate::native_advisory::LinkedAdvice;
use harw_agent_compiler::model_pack::advisory_pack::Purpose;
use harw_native_model::{Engine,NativeModel};
use harw_session_driver::bridge::ReservationRefusal;
use harw_types::hosted_work_review::HostedReview;
use std::time::{Duration,Instant};

#[cfg(feature="native-local-goal-history")]
use harw_native_model_bridge::goal_history_cpu::{
    GoalHistoryCpu,GoalHistoryInput,GoalHistoryEmbeddings};
#[cfg(feature="native-local-plan-history")]
use harw_native_model_bridge::plan_history_cpu::{
    PlanHistoryCpu,PlanHistoryInput,PlanHistoryEmbeddings};

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum HistoryEncodingRefusal {
    Work(WorkRefusal),
    GoalSource(harw_plan::goal_history_density::GoalHistoryRefusal),
    PlanSource(harw_plan::plan_history_density::PlanHistoryRefusal),
    SourceBudget,
    InvalidProjection,
}
use HistoryEncodingRefusal as H;
impl From<WorkRefusal> for HistoryEncodingRefusal {
    fn from(value:WorkRefusal)->Self {Self::Work(value)}
}
type R<T>=Result<T,H>;
type Permits=fn(&HostedReview,&[u8;32],&[u8;32],&[u8;32],u64)->bool;
type Spend=fn(&WorkTurn,&[u8;32],&[u8;32],&[u8;32],u64)->bool;
fn refused(why:ReservationRefusal)->H {
    H::Work(match why {
        ReservationRefusal::Disabled=>WorkRefusal::Model(Error::Disabled),
        ReservationRefusal::Busy=>WorkRefusal::Model(Error::Busy),
        ReservationRefusal::Stale=>WorkRefusal::Stale,
    })
}
/// Split actual host source byte cap across projection and final readback.
/// Each projection already includes its own complete readback. Ceilings
/// are not reset between model stages; the shared wall deadline is absolute.
fn source_budget(limits:(u16,u16,u32))->R<(u16,u16,u32)> {
    let (events,entries,bytes)=limits;
    if events==0 || entries==0 || bytes<2 {return Err(H::SourceBudget);}
    Ok((events,entries,bytes/2))
}

impl HostedTurnOwner<'_> {
    /// This typed route must be called on the original isolated work runtime.
    /// The product is linked and pinned by the host, never selected by a
    /// model-supplied path. The historical source has not yet been read.
    #[cfg(feature="native-local-goal-history")]
    pub fn encode_goal_history(&self,product:&LinkedAdvice<GoalHistoryCpu>)->R<GoalHistoryEmbeddings> {
        use harw_session_driver::bridge::GoalHistoryBudget;
        use harw_plan::goal_history_density::GoalHistoryLimits;
        let permits=HostedReview::permits_goal_history;
        let bound=self.history_binding(product,Purpose::LocalGoalHistoryEncoding,permits)?;
        let spec=product.goal_history_budget().ok_or(WorkRefusal::Denied)?;
        let reviewed=GoalHistoryBudget::new(spec.slots,spec.max_millis,spec.max_events,spec.max_entries,spec.max_bytes)
            .ok_or(WorkRefusal::Denied)?;
        let held=self.driver.reserve_goal_history(self.session,self.handle,&self.work,
            product.owner().as_bytes(),product.release().as_bytes(),product.partition().as_bytes(),
            bound.job_revision.get(),reviewed).map_err(refused)?;
        let (max_events,max_entries,max_bytes)=source_budget(held.source_limits())?;
        let limits=GoalHistoryLimits {max_events,max_entries,max_bytes};
        let result=self.encode_history(product,&bound,permits,WorkTurn::take_goal_history_advice,held.deadline(),|source,row,gate| {
            let observation=source.local_goal_history(self.issued,row,limits,gate).map_err(H::GoalSource)?;
            let input=GoalHistoryInput::from_observation(&observation).ok_or(H::InvalidProjection)?;
            Ok((observation.source_commitment(),input))
        });
        // The reservation survives all source/model errors and cleanup.
        drop(held);
        result
    }

    /// The corresponding Plan route cannot spend a Goal or Command grant.
    #[cfg(feature="native-local-plan-history")]
    pub fn encode_plan_history(&self,product:&LinkedAdvice<PlanHistoryCpu>)->R<PlanHistoryEmbeddings> {
        use harw_session_driver::bridge::PlanHistoryBudget;
        use harw_plan::plan_history_density::PlanHistoryLimits;
        let permits=HostedReview::permits_plan_history;
        let bound=self.history_binding(product,Purpose::LocalPlanHistoryEncoding,permits)?;
        let spec=product.plan_history_budget().ok_or(WorkRefusal::Denied)?;
        let reviewed=PlanHistoryBudget::new(spec.slots,spec.max_millis,spec.max_events,spec.max_entries,spec.max_bytes)
            .ok_or(WorkRefusal::Denied)?;
        let held=self.driver.reserve_plan_history(self.session,self.handle,&self.work,
            product.owner().as_bytes(),product.release().as_bytes(),product.partition().as_bytes(),
            bound.job_revision.get(),reviewed).map_err(refused)?;
        let (max_events,max_entries,max_bytes)=source_budget(held.source_limits())?;
        let limits=PlanHistoryLimits {max_events,max_entries,max_bytes};
        let result=self.encode_history(product,&bound,permits,WorkTurn::take_plan_history_advice,held.deadline(),|source,row,gate| {
            let observation=source.local_plan_history(self.issued,row,limits,gate).map_err(H::PlanSource)?;
            let input=PlanHistoryInput::from_observation(&observation).ok_or(H::InvalidProjection)?;
            Ok((observation.source_commitment(),input))
        });
        drop(held);
        result
    }

    fn history_binding<E:Engine>(&self,product:&LinkedAdvice<E>,purpose:Purpose,permits:Permits)->R<TurnBinding> {
        if product.purpose()!=purpose || self.artifact()!=Some(product.owner()) {
            return Err(WorkRefusal::Denied.into());
        }
        let bound=self.current().ok_or(WorkRefusal::Stale)?;
        if !self.history_gate(product,&bound,permits) || self.current().as_ref()!=Some(&bound) {
            return Err(WorkRefusal::Stale.into());
        }
        Ok(bound)
    }
    // Safe to call from within the original store's projection lock: no
    // planning store re-entry, no generic src path, only host/turn/grant.
    fn history_gate<E:Engine>(&self,product:&LinkedAdvice<E>,bound:&TurnBinding,permits:Permits)->bool {
        self.current_control().is_some() && self.artifact()==Some(product.owner())
            && self.approval().is_some_and(|grant|permits(&grant,product.owner().as_bytes(),
                product.release().as_bytes(),product.partition().as_bytes(),bound.job_revision.get()))
            && self.current_control().is_some()
    }

    /// Private common mechanics, never a public polymorphic grant. Both
    /// entrypoints have distinct typed products, pools and source readers.
    fn encode_history<E:Engine>(&self,product:&LinkedAdvice<E>,bound:&TurnBinding,permits:Permits,spend:Spend,
        reserved_until:Instant,mut read:impl FnMut(&ApprovedWork,&StoredJob,&mut dyn FnMut()->bool)
            ->R<(ContentDigest,E::Request)>)->R<E::Response>
        where E::Request:Clone+PartialEq
    {
        let started=Instant::now();
        let now=Timestamp::now();
        let row=bound.live_job(self.jobs,&self.claim.token).ok_or(WorkRefusal::Stale)?;
        let expires=bound.expires_at.min(row.lease.as_ref().ok_or(WorkRefusal::Stale)?.expires_at);
        let allowed=Duration::try_from(expires.duration_since(now)).map_err(|_|WorkRefusal::Stale)?
            .min(harw_ops::work_driver::remaining_wall_at(&row,now));
        if allowed.is_zero() {return Err(WorkRefusal::Stale.into());}
        let deadline=reserved_until.min(started.checked_add(allowed).ok_or(WorkRefusal::Stale)?);
        let turn=self.session.native_turn_abort_probe(self.handle).ok_or(WorkRefusal::Stale)?;
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(move ||
            Instant::now()>=deadline || Timestamp::now()>=expires || turn());
        let current=|| !abort() && self.history_gate(product,bound,permits)
            && bound.live_job(self.jobs,&self.claim.token).as_ref()==Some(&row)
            && self.current().as_ref()==Some(bound) && !abort();
        let (source,..)=self.work.observation::<ApprovedWork>(self.session,self.handle).ok_or(WorkRefusal::Stale)?;
        if !source.owns_store(self.jobs) || !current() {return Err(WorkRefusal::Stale.into());}
        let mut gate=|| !abort() && self.history_gate(product,bound,permits) && !abort();
        let (commitment,request)=read(source,&row,&mut gate)?;
        if !current() {return Err(WorkRefusal::Stale.into());}
        // One admitted original turn only. A model startup failure cannot
        // be retried under the same token; no detached worker fallback.
        if !spend(&self.work,product.owner().as_bytes(),product.release().as_bytes(),
            product.partition().as_bytes(),bound.job_revision.get()) {return Err(WorkRefusal::Denied.into());}
        let scope=bound.admission.scope();
        let pin=product.package_pin();
        let factory=product.factory();
        let model=NativeModel::<E>::default();
        model.start(pin,factory.interface,product.weights(),scope,|package| {
            if abort() {return Err(Error::Cancelled);}
            let engine=(factory.construct)(package)?;
            if abort() {return Err(Error::Cancelled);}
            Ok(engine)
        }).map_err(WorkRefusal::Model)?;
        let result=if current() {
            let stop=Arc::clone(&abort);
            model.infer_pinned_cancellable(scope,pin,request.clone(),move ||stop())
                .map_err(WorkRefusal::Model)
        } else {Err(WorkRefusal::Stale)};
        let stopped=model.stop().map_err(WorkRefusal::Model);
        drop(model);
        stopped?;
        let output=result?;
        if !current() {return Err(WorkRefusal::Stale.into());}
        // No release until readback of that exact source and its typed
        // request after model destruction. Commitment stays host-local.
        let (after,after_request)=read(source,&row,&mut gate)?;
        if after!=commitment || after_request!=request || !current() {
            return Err(WorkRefusal::Stale.into());
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readback_shares_original_source_byte_ceiling() {
        assert_eq!(source_budget((8,32,65537)),Ok((8,32,32768)));
        assert_eq!(source_budget((1,1,1)),Err(H::SourceBudget));
        assert_eq!(source_budget((0,1,4)),Err(H::SourceBudget));
        assert_eq!(source_budget((1,0,4)),Err(H::SourceBudget));
    }
}
