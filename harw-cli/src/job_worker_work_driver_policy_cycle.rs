//! Per-direct-claim deterministic command policy trigger. No raw command,
//! output, source text, model choice or additional work authority enters
//! this latch. The actual journal append and original Gate must admit the
//! event first. This only retains one optional human review request.
use crate::native_advisory::job_owned_command::{ApprovedCommandPolicy,CommandPolicyNomination};
use harw_plan_bridge::verify_exec::{NativeCommandObservation,NativeExpectation};
use harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal;
use harw_types::ContentDigest;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Reason{
    ExpectationViolated,
    OutputTruncated,
    Both,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Trigger{
    pub event:ContentDigest,
    pub reason:Reason,
    pub round:u32,
}
impl Trigger{
    /// A merely returned verifier report cannot trigger anything. Require
    /// the digest of the successfully appended exact observation. Normal
    /// successful, untruncated commands deliberately do not request a model.
    pub(super) fn committed(event:Option<ContentDigest>,
        observation:&NativeCommandObservation,round:u32)->Option<Self>{
        let event=event?;
        let reason=match (observation.expectation,observation.output_truncated){
            (NativeExpectation::Violated,true)=>Reason::Both,
            (NativeExpectation::Violated,false)=>Reason::ExpectationViolated,
            (NativeExpectation::Met,true)=>Reason::OutputTruncated,
            (NativeExpectation::Met,false)=>return None,
        };
        Some(Self{event,reason,round})
    }
}

/// One nomination per direct attempt. It is never a job pause and never
/// waits for a decision. A later safe lifecycle step may poll Waiting.
/// Retired cases are not retried implicitly on repeated commands or waves.
#[allow(dead_code)] // waiting/retired projections consumed by the follow-up pump
#[derive(Default)]
pub(super) enum Cycle{
    #[default]
    Idle,
    Preparing(Trigger),
    Waiting{trigger:Trigger,nomination:CommandPolicyNomination},
    Retired{trigger:Trigger,refusal:JobOwnedPolicyRefusal},
    Running(Trigger),
    Finished{trigger:Trigger,outcome:Outcome},
    Closed,
}
#[derive(Debug)]
pub(super) enum Outcome{
    ConsumerUnavailable,PolicyRefused(JobOwnedPolicyRefusal),ModelFailed,SourceChanged,Stopped,Queued,
}
impl Cycle{
    pub(super) fn finish_run(&mut self,trigger:Trigger,outcome:Outcome){
        if matches!(self,Self::Running(current) if *current==trigger){
            *self=Self::Finished{trigger,outcome};
        }
    }
    pub(super) fn close(&mut self){*self=Self::Closed;}
    pub(super) fn take_approved(&mut self)->Option<(Trigger,ApprovedCommandPolicy)>{
        let Self::Waiting{trigger,nomination}=self else{return None;};
        let trigger=*trigger;
        match nomination.try_take(){
            Ok(None)=>None,
            Ok(Some(approved))=>{*self=Self::Running(trigger);Some((trigger,approved))},
            Err(refusal)=>{*self=Self::Retired{trigger,refusal};None},
        }
    }
    pub(super) fn idle(&self)->bool{matches!(self,Self::Idle)}
    pub(super) fn begin(&mut self,trigger:Trigger)->bool{
        if !self.idle(){return false;}
        *self=Self::Preparing(trigger);
        true
    }

    pub(super) fn finish_prepare(&mut self,trigger:Trigger,
        result:Result<CommandPolicyNomination,JobOwnedPolicyRefusal>){
        if !matches!(self,Self::Preparing(current) if *current==trigger){return;}
        *self=match result{
            Ok(nomination)=>Self::Waiting{trigger,nomination},
            Err(refusal)=>Self::Retired{trigger,refusal},
        };
    }
}

use std::sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}};
#[derive(Default)]
pub(super) struct Lifetime {
    stopped:AtomicBool,
    publish:Mutex<()>,
}
impl Lifetime {
    fn stop(&self){
        let _guard=self.publish.lock().unwrap_or_else(|poison|poison.into_inner());
        self.stopped.store(true,Ordering::Release);
    }
    pub(super) fn abort_probe(self:&Arc<Self>)->Arc<dyn Fn()->bool+Send+Sync>{
        let lifetime=self.clone();
        Arc::new(move||lifetime.stopped.load(Ordering::Acquire))
    }
    pub(super) fn publish_if_live(&self,live:impl FnOnce()->bool,send:impl FnOnce())->bool{
        let Ok(_guard)=self.publish.lock() else{return false;};
        if self.stopped.load(Ordering::Acquire) || !live(){return false;}
        send();
        true
    }
}
/// One owned blocking task per verifier/attempt; never awaited during a
/// work round. Normal teardown signals stop and joins before ledger finish.
/// Drop also cancels if the enclosing future is unexpectedly dropped.
#[derive(Default)]
pub(super) struct Pump{
    lifetime:Arc<Lifetime>,
    task:Mutex<Option<Arc<crate::job_worker::job_policy_owner::CommandTask>>>,
}
impl Pump{
    pub(super) fn busy_or_stopped(&self)->bool{
        self.lifetime.stopped.load(Ordering::Acquire)
            || self.task.lock().map_or(true,|task|task.is_some())
    }
    pub(super) fn start(&self,
        spawn:impl FnOnce(Box<dyn FnOnce()+Send>)->Option<Arc<crate::job_worker::job_policy_owner::CommandTask>>,
        run:impl FnOnce(Arc<Lifetime>)+Send+'static)->bool{
        let Ok(mut task)=self.task.lock() else{return false;};
        if task.is_some() || self.lifetime.stopped.load(Ordering::Acquire){return false;}
        let lifetime=self.lifetime.clone();
        *task=spawn(Box::new(move||{
            if !lifetime.stopped.load(Ordering::Acquire){run(lifetime);}
        }));
        task.is_some()
    }
    pub(super) fn stop(&self){self.lifetime.stop();}
    pub(super) async fn join(&self){
        let task=self.task.lock().unwrap_or_else(|poison|poison.into_inner()).clone();
        if let Some(task)=task{task.join().await;}
    }
}
impl Drop for Pump{fn drop(&mut self){self.stop();}}

#[cfg(test)]
mod tests{
    use super::*;
    #[tokio::test]
    async fn terminal_cycle_ignores_later_triggers(){
        let trigger=Trigger{event:ContentDigest::of(b"fixture"),reason:Reason::Both,round:2};
        let mut cycle=Cycle::default();
        assert!(cycle.begin(trigger));
        cycle.close();
        cycle.finish_prepare(trigger,Err(JobOwnedPolicyRefusal::Revoked));
        assert!(matches!(cycle,Cycle::Closed));
        assert!(!cycle.begin(trigger));
        assert!(cycle.take_approved().is_none());
        let mut running=Cycle::Running(trigger);
        running.finish_run(trigger,Outcome::ConsumerUnavailable);
        assert!(matches!(running,Cycle::Finished{outcome:Outcome::ConsumerUnavailable,..}));
        assert!(!running.begin(trigger));
        let lifetime=Arc::new(Lifetime::default());
        let mut count=0;
        lifetime.publish_if_live(||true,||count+=1);
        assert_eq!(count,1);
        lifetime.stop();
        assert!(lifetime.abort_probe()());
        lifetime.publish_if_live(||true,||count+=1);
        assert_eq!(count,1);
        let pump=Pump::default();
        let (entered_tx,entered_rx)=tokio::sync::oneshot::channel();
        let exited=Arc::new(AtomicBool::new(false));
        let check=exited.clone();
        let group=crate::job_worker::job_policy_owner::CommandTaskGroup::default();
        assert!(pump.start(|run|group.spawn(run),move|lifetime|{
            let _=entered_tx.send(());
            let abort=lifetime.abort_probe();
            while !abort(){std::thread::sleep(std::time::Duration::from_millis(1));}
            check.store(true,Ordering::Release);
        }));
        entered_rx.await.unwrap();
        assert!(pump.busy_or_stopped());
        assert!(!pump.start(|run|group.spawn(run),|_|panic!("second blocking task must not start")));
        pump.stop();
        pump.join().await;
        assert!(exited.load(Ordering::Acquire));
        assert!(pump.busy_or_stopped());
    }
    #[test]
    fn committed_anomalies_arm_only_once(){
        let event=ContentDigest::of(b"committed journal fixture");
        let mut observation=NativeCommandObservation{
            step_index:0,evidence:ContentDigest::of(b"synthetic evidence"),
            step:ContentDigest::of(b"synthetic obligation"),expectation:NativeExpectation::Met,
            expected_exit:0,actual_exit:0,output_truncated:false,
        };
        assert!(Trigger::committed(None,&observation,1).is_none());
        assert!(Trigger::committed(Some(event),&observation,1).is_none());
        observation.output_truncated=true;
        let truncated=Trigger::committed(Some(event),&observation,1).unwrap();
        assert_eq!(truncated.reason,Reason::OutputTruncated);
        observation.expectation=NativeExpectation::Violated;
        observation.actual_exit=1;
        assert!(Trigger::committed(None,&observation,1).is_none());
        assert_eq!(Trigger::committed(Some(event),&observation,1).unwrap().reason,Reason::Both);
        observation.output_truncated=false;
        let violation=Trigger::committed(Some(event),&observation,1).unwrap();
        assert_eq!(violation.reason,Reason::ExpectationViolated);
        let mut cycle=Cycle::default();
        assert!(cycle.begin(violation));
        assert!(!cycle.begin(violation));
        assert!(!cycle.begin(truncated));
        cycle.finish_prepare(violation,Err(JobOwnedPolicyRefusal::Revoked));
        assert!(matches!(cycle,Cycle::Retired{trigger,refusal:JobOwnedPolicyRefusal::Revoked} if trigger==violation));
        assert!(!cycle.begin(truncated));
    }
}
