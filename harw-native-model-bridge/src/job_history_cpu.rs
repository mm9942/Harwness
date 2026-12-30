//! Optional numeric coordinator attempt-history encoding. Distinct from
//! command evidence and from the governance record's current disposition.
//! Missing fence observations are not manufactured attempt/stop events.
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};
use super::history_cpu_layers::{WIDTH,count,flag,sum,decode,layer,live,fuse};

pub const JOB_HISTORY_INTERFACE_V1:&[u8]=
    b"harwness.local-job-history/v1:JobHistoryInput->JobHistoryEmbeddings;factory/v1:VerifiedPackage->JobHistoryCpu";
const MAGIC:&[u8;8]=b"HWJOBH01";
const COVER_END:usize=7*WIDTH;
const GOVERNANCE_END:usize=COVER_END+19*WIDTH;
const FENCE_END:usize=GOVERNANCE_END+39*WIDTH;
const PRIOR_END:usize=FENCE_END+39*WIDTH;
const COUNT:usize=PRIOR_END+33*WIDTH;

#[derive(Clone,Copy,PartialEq,Eq)]
pub struct JobHistoryBandInput {
    rows:u16,states:[u16;10],events:[u16;11],exits:[u16;5],cancellations:[u16;7],presence:[u16;4],
}
impl JobHistoryBandInput {
    /// Presence counts: Spawned transition, start timestamp, sandbox
    /// report, recovery marker. Each is independently recorded.
    pub fn new(rows:u16,states:[u16;10],events:[u16;11],exits:[u16;5],cancellations:[u16;7],presence:[u16;4])->Option<Self> {
        if !(1..=512).contains(&rows) || sum(&states)!=u32::from(rows)
            || sum(&exits)!=u32::from(rows) || sum(&cancellations)!=u32::from(rows)
            || events[1]!=rows || events[10]>rows || events[4]!=presence[0]
            || presence.iter().any(|&v|v>rows) || sum(&events)>32*u32::from(rows) {
            return None;
        }
        Some(Self {rows,states,events,exits,cancellations,presence})
    }
    fn vector(self)->[f64;38] {
        let mut v=[0.;38];v[0]=count(self.rows);
        v[1..11].copy_from_slice(&self.states.map(count));
        v[11..22].copy_from_slice(&self.events.map(count));
        v[22..27].copy_from_slice(&self.exits.map(count));
        v[27..34].copy_from_slice(&self.cancellations.map(count));
        v[34..].copy_from_slice(&self.presence.map(count));
        v
    }
}
#[derive(Clone,Copy,PartialEq,Eq)]
pub struct JobHistoryInput {
    at_fence:Option<JobHistoryBandInput>,before_fence:Option<JobHistoryBandInput>,
    directory:bool,possible:u16,unobserved:u16,epochs:u16,state:u8,completion:Option<u8>,
    disagreement:bool,lease:bool,failed:u32,terminal_relation:Option<bool>,
}
impl JobHistoryInput {
    #[cfg(all(unix,feature="local-job-history-source"))]
    pub fn from_observation(observation:&harw_job_runtime::coordinator::attempt_history::JobHistoryObservation)->Option<Self> {
        use harw_job_runtime::coordinator::attempt_history::AttemptHistoryBand;
        let f=observation.features();
        let band=|b:&AttemptHistoryBand|->Option<Option<JobHistoryBandInput>> {
            if b.observed==0 {
                return (b==&AttemptHistoryBand::default()).then_some(None);
            }
            Some(Some(JobHistoryBandInput::new(b.observed,b.recorded_states,b.recorded_events,
                b.exit_observations,b.cancellation_observations,[b.spawn_recorded,b.start_timestamp_present,
                    b.sandbox_report_present,b.recovery_recorded])?))
        };
        Self::new(band(&f.at_fence)?,band(&f.before_fence)?,f.attempt_directory_present,f.possible_slots,
            f.unobserved_slots,f.epochs_with_observations,f.governance_state,f.recorded_completion,
            f.completion_state_disagrees,f.lease_present,f.recorded_failed_attempts,f.terminal_record_agrees)
    }

    pub fn new(at_fence:Option<JobHistoryBandInput>,before_fence:Option<JobHistoryBandInput>,
        directory:bool,possible:u16,unobserved:u16,epochs:u16,state:u8,completion:Option<u8>,
        disagreement:bool,lease:bool,failed:u32,terminal_relation:Option<bool>)->Option<Self> {
        let observed=u32::from(at_fence.map_or(0,|b|b.rows))+u32::from(before_fence.map_or(0,|b|b.rows));
        if possible>512 || u32::from(possible)!=observed+u32::from(unobserved)
            || (!directory && observed!=0) || u32::from(epochs)>observed || (epochs==0)!=(observed==0)
            || state>=7 || (state==2)!=lease || completion.is_some_and(|x|!(1..=5).contains(&x)) {
            return None;
        }
        let expected_disagreement=completion.is_some_and(|x|match x {1=>state!=3,2|3=>state!=5,
            4=>state!=6,5=>state!=4,_=>true});
        if disagreement!=expected_disagreement || terminal_relation.is_some() && (completion.is_none() || at_fence.is_none())
            || terminal_relation==Some(true) && (disagreement || lease) { return None; }
        Some(Self {at_fence,before_fence,directory,possible,unobserved,epochs,state,completion,
            disagreement,lease,failed,terminal_relation})
    }
}
pub struct JobHistoryCpu {weights:[f32;COUNT]}
#[derive(Clone,PartialEq)]
pub struct JobHistoryEmbeddings { coverage:[f64;WIDTH],governance:[f64;WIDTH],at_fence:[f64;WIDTH],before_fence:[f64;WIDTH],fused:[f64;WIDTH] }
impl JobHistoryEmbeddings {
    pub fn coverage(&self)->&[f64;WIDTH] {&self.coverage}
    pub fn governance(&self)->&[f64;WIDTH] {&self.governance}
    pub fn at_fence(&self)->&[f64;WIDTH] {&self.at_fence}
    pub fn before_fence(&self)->&[f64;WIDTH] {&self.before_fence}
    pub fn fused(&self)->&[f64;WIDTH] {&self.fused}
}
pub fn job_history_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<JobHistoryCpu,Error> {
    if package.interface()!=JOB_HISTORY_INTERFACE_V1 {return Err(Error::PackageMismatch);}
    Ok(JobHistoryCpu {weights:decode(package.weights(),MAGIC)?})
}
impl Engine for JobHistoryCpu {
    type Request=JobHistoryInput;
    type Response=JobHistoryEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        live(cancel)?;
        let coverage=layer(&self.weights[..COVER_END],[flag(input.directory),count(input.possible),
            count(input.unobserved),count(input.epochs),flag(input.at_fence.is_some()),flag(input.before_fence.is_some())]);
        live(cancel)?;
        let mut gov=[0.;18];
        gov[usize::from(input.state)]=1.;
        if let Some(outcome)=input.completion {gov[6+usize::from(outcome)]=1.;}
        gov[12..].copy_from_slice(&[flag(input.completion.is_some()),flag(input.disagreement),flag(input.lease),
            f64::from(input.failed).ln_1p(),flag(input.terminal_relation.is_some()),flag(input.terminal_relation==Some(true))]);
        let governance=layer(&self.weights[COVER_END..GOVERNANCE_END],gov);
        live(cancel)?;
        let at_fence=input.at_fence.map_or([0.;WIDTH],|b|layer(&self.weights[GOVERNANCE_END..FENCE_END],b.vector()));
        live(cancel)?;
        let before_fence=input.before_fence.map_or([0.;WIDTH],|b|layer(&self.weights[FENCE_END..PRIOR_END],b.vector()));
        let fused=fuse(&self.weights[PRIOR_END..],[coverage,governance,at_fence,before_fence],cancel)?;
        Ok(JobHistoryEmbeddings{coverage,governance,at_fence,before_fence,fused})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel,PackagePin};
    #[test]
    fn cancellation_without_current_fence_record_never_fabricates_one() {
        let mut weights=[0.0_f32;COUNT];weights[GOVERNANCE_END]=3.;weights[FENCE_END]=2.;weights[FENCE_END+1]=1.;
        for i in [1,9,17,25] {weights[PRIOR_END+i]=1.;}
        let mut bytes=MAGIC.to_vec();for w in weights {bytes.extend_from_slice(&w.to_le_bytes());}
        assert_eq!(bytes.len(),4392);
        let scope=ContentDigest::of(b"synthetic-job-history");
        let pin=PackagePin{interface:ContentDigest::of(JOB_HISTORY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let model=NativeModel::<JobHistoryCpu>::default();
        model.start(pin,JOB_HISTORY_INTERFACE_V1,&bytes,scope,job_history_cpu_v1_factory).unwrap();
        let prior=JobHistoryBandInput::new(1,[0,0,0,0,1,0,0,0,0,0],[0,1,0,1,1,0,0,0,0,0,0],
            [1,0,0,0,0],[1,0,0,0,0,0,0],[1,1,0,0]).unwrap();
        let input=JobHistoryInput::new(None,Some(prior),true,4,3,1,6,Some(4),false,false,0,None).unwrap();
        let result=model.infer_pinned(scope,pin,input).unwrap();
        assert_eq!(result.at_fence(),&[0.;8]);assert!((result.fused()[0]-(2.+2f64.ln())).abs()<1e-12);
        assert!(JobHistoryInput::new(None,Some(prior),true,4,3,1,6,Some(4),false,false,0,Some(true)).is_none());
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,input,||true),Err(Error::Cancelled)));
        model.stop().unwrap();
    }
}
