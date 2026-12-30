//! Per-direct-claim deterministic command policy trigger. No raw command,
//! output, source text, model choice or additional work authority enters
//! this latch. The actual journal append and original Gate must admit the
//! event first. This only retains one optional human review request.
use crate::native_advisory::job_owned_command::CommandPolicyNomination;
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
}
impl Cycle{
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

#[cfg(test)]
mod tests{
    use super::*;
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
