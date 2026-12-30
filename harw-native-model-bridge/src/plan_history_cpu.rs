//! Independent current and previous strategy epoch strands, not an
//! execution decision. Neither a recorded state nor receipt count proves
//! actual completion. Missing prior epochs are structurally absent.
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};
use super::history_cpu_layers::{WIDTH,count,flag,sum,decode,layer,live,fuse};

pub const PLAN_HISTORY_INTERFACE_V1:&[u8]=
    b"harwness.local-plan-history/v1:PlanHistoryInput->PlanHistoryEmbeddings;factory/v1:VerifiedPackage->PlanHistoryCpu";
const MAGIC:&[u8;8]=b"HWPLAN01";
const COVER_END:usize=5*WIDTH;
const STATE_END:usize=COVER_END+14*WIDTH;
const CURRENT_END:usize=STATE_END+65*WIDTH;
const PRIOR_END:usize=CURRENT_END+65*WIDTH;
const COUNT:usize=PRIOR_END+33*WIDTH;

#[derive(Clone,Copy,PartialEq,Eq)]
pub struct PlanHistoryBandInput { rows:u16,actions:[u16;13],changes:[u16;49],introduced:u16 }
impl PlanHistoryBandInput {
    pub fn new(rows:u16,actions:[u16;13],changes:[u16;49],introduced:u16)->Option<Self> {
        if !(1..=512).contains(&rows) || sum(&actions)!=u32::from(rows) || introduced>1024
            || (0..7).any(|i|changes[i*7+i]!=0) || sum(&changes)>u32::from(rows)*1024 {return None;}
        Some(Self{rows,actions,changes,introduced})
    }
    fn vector(self)->[f64;64] {
        let mut v=[0.;64];v[0]=count(self.rows);
        v[1..14].copy_from_slice(&self.actions.map(count));
        v[14..63].copy_from_slice(&self.changes.map(count));v[63]=count(self.introduced);v
    }
}
#[derive(Clone,Copy,PartialEq,Eq)]
pub struct PlanHistoryInput {
    current:PlanHistoryBandInput,prior:Option<PlanHistoryBandInput>,prior_epochs:u16,
    transactions:u16,receipts:u16,approved:bool,bound:bool,statuses:[u16;7],
    inherited:u16,introduced:u16,dependencies:u16,evidence:u16,
}
impl PlanHistoryInput {
    #[cfg(all(unix,feature="local-plan-history-source"))]
    pub fn from_observation(observation:&harw_plan::plan_history_density::PlanHistoryObservation)->Option<Self> {
        use harw_plan::plan_history_density::PlanHistoryBand;
        let f=observation.features();
        let band=|b:&PlanHistoryBand|PlanHistoryBandInput::new(b.rows,b.recorded_actions,b.status_changes,b.introduced_nodes);
        let current=band(&f.current_epoch)?;
        let prior=if f.prior_epoch_count==0 {
            // An absent epoch isn't a request to execute a biased zero
            // layer; contradictory nonempty prior coverage is refused.
            if f.prior_epochs!=PlanHistoryBand::default() {return None;}
            None
        } else {Some(band(&f.prior_epochs)?)};
        Self::new(current,prior,f.prior_epoch_count,f.committed_transactions,f.recorded_progress_receipts,
            f.approval_confirmed,f.bound_goal_present,f.current_statuses,f.inherited_nodes,
            f.introduced_current_nodes,f.current_dependencies,f.current_evidence_references)
    }

    /// Epoch bands come from the same exact committed WAL. Prior is
    /// optional only when no preceding strategy epoch exists, not when
    /// history was denied, truncated or unavailable.
    pub fn new(current:PlanHistoryBandInput,prior:Option<PlanHistoryBandInput>,prior_epochs:u16,
        transactions:u16,receipts:u16,approved:bool,bound:bool,statuses:[u16;7],
        inherited:u16,introduced:u16,dependencies:u16,evidence:u16)->Option<Self> {
        let total_rows=u32::from(current.rows)+prior.map_or(0,|p|u32::from(p.rows));
        let boundary=|band:PlanHistoryBandInput|u32::from(band.actions[7])+u32::from(band.actions[11]);
        if total_rows>512 || transactions==0 || u32::from(transactions)>total_rows || receipts>transactions
            || sum(&statuses)!=u32::from(inherited)+u32::from(introduced) || sum(&statuses)>1024
            || current.introduced!=introduced {
            return None;
        }
        match prior {
            None if prior_epochs==0 && inherited==0 && current.actions[0]==1 && boundary(current)==0=>{},
            Some(p) if prior_epochs>0 && prior_epochs<=p.rows && p.actions[0]==1 && current.actions[0]==0
                && boundary(current)==1 && boundary(p)==u32::from(prior_epochs)-1 && p.introduced==inherited=>{},
            _=>return None,
        }
        Some(Self {current,prior,prior_epochs,transactions,receipts,approved,bound,statuses,
            inherited,introduced,dependencies,evidence})
    }
}
pub struct PlanHistoryCpu {weights:[f32;COUNT]}
#[derive(Clone,PartialEq)]
pub struct PlanHistoryEmbeddings { coverage:[f64;WIDTH],state:[f64;WIDTH],current:[f64;WIDTH],prior:[f64;WIDTH],fused:[f64;WIDTH] }
impl PlanHistoryEmbeddings {
    pub fn coverage(&self)->&[f64;WIDTH] {&self.coverage}
    pub fn state(&self)->&[f64;WIDTH] {&self.state}
    pub fn current(&self)->&[f64;WIDTH] {&self.current}
    pub fn prior(&self)->&[f64;WIDTH] {&self.prior}
    pub fn fused(&self)->&[f64;WIDTH] {&self.fused}
}
pub fn plan_history_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<PlanHistoryCpu,Error> {
    if package.interface()!=PLAN_HISTORY_INTERFACE_V1 {return Err(Error::PackageMismatch);}
    Ok(PlanHistoryCpu {weights:decode(package.weights(),MAGIC)?})
}
impl Engine for PlanHistoryCpu {
    type Request=PlanHistoryInput;
    type Response=PlanHistoryEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        live(cancel)?;
        let coverage=layer(&self.weights[..COVER_END],[flag(input.prior.is_some()),count(input.prior_epochs),
            count(input.transactions),count(input.receipts)]);
        live(cancel)?;
        let mut state_in=[0.;13];state_in[..7].copy_from_slice(&input.statuses.map(count));
        state_in[7..].copy_from_slice(&[count(input.inherited),count(input.introduced),count(input.dependencies),
            count(input.evidence),flag(input.approved),flag(input.bound)]);
        let state=layer(&self.weights[COVER_END..STATE_END],state_in);
        live(cancel)?;
        let current=layer(&self.weights[STATE_END..CURRENT_END],input.current.vector());
        live(cancel)?;
        let prior=input.prior.map_or([0.;WIDTH],|band|layer(&self.weights[CURRENT_END..PRIOR_END],band.vector()));
        let fused=fuse(&self.weights[PRIOR_END..],[coverage,state,current,prior],cancel)?;
        Ok(PlanHistoryEmbeddings{coverage,state,current,prior,fused})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel,PackagePin};
    fn band(indices:&[usize],introduced:u16)->PlanHistoryBandInput {
        let mut actions=[0;13];for &index in indices {actions[index]+=1;}
        PlanHistoryBandInput::new(indices.len() as u16,actions,[0;49],introduced).unwrap()
    }
    #[cfg(all(unix,feature="local-plan-history-source"))]
    #[test]
    fn actual_plan_wal_epoch_bands_reach_own_cpu_abi()->Result<(),Box<dyn std::error::Error>> {
        use harw_plan::{FilePlanStore,PlanStore,PlanAction,PlanId,PlanToolConfig,
            tenant_scope::ScopedPlanStore,plan_history_density::{PlanHistoryLimits,PlanHistorySelection,plan_snapshot_digest}};
        let temp=tempfile::tempdir()?;
        let mut config=PlanToolConfig::enabled_defaults();config.persist=true;
        let store=FilePlanStore::with_config(temp.path(),config)?;
        let id=PlanId::new("fixture");
        store.create_for_tenant(id,"synthetic".into(),None,"human:fixture")?;
        store.apply(PlanAction::BindGoal{goal_id:"goal-1".into()},"human:fixture")?;
        store.apply(PlanAction::Inspect,"human:fixture")?;
        let scoped=ScopedPlanStore::new(&store,None);
        let plan=scoped.current()?;
        let selection=PlanHistorySelection {id:&plan.id,tenant:plan.tenant.as_ref(),revision:plan.revision,
            snapshot:plan_snapshot_digest(&plan).ok_or("snapshot")?,meta:scoped.plan_meta(&plan.id)?};
        let limits=PlanHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
        let observation=scoped.observe_local_history(selection,limits,&mut ||true).map_err(|why|format!("{why:?}"))?;
        assert_eq!(observation.features().prior_epochs.rows,1);
        assert_eq!(observation.features().current_epoch.rows,2);
        let actual=PlanHistoryInput::from_observation(&observation).ok_or("source mapping")?;
        let mut weights=[0.0_f32;COUNT];
        weights[STATE_END+1]=1.;weights[CURRENT_END+1]=2.;
        let mut bytes=MAGIC.to_vec();for w in weights {bytes.extend_from_slice(&w.to_le_bytes());}
        let scope=ContentDigest::of(b"synthetic-plan-encoding");
        let pin=PackagePin{interface:ContentDigest::of(PLAN_HISTORY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let model=NativeModel::<PlanHistoryCpu>::default();
        model.start(pin,PLAN_HISTORY_INTERFACE_V1,&bytes,scope,plan_history_cpu_v1_factory)?;
        let output=model.infer_pinned(scope,pin,actual)?;
        assert!((output.current()[0]-3f64.ln()).abs()<1e-12);
        assert!((output.prior()[0]-2.*2f64.ln()).abs()<1e-12);
        model.stop()?;
        let repeated=scoped.observe_local_history(selection,limits,&mut ||true).map_err(|why|format!("{why:?}"))?;
        assert_eq!(observation.source_commitment(),repeated.source_commitment());
        assert!(PlanHistoryInput::from_observation(&repeated).as_ref()==Some(&actual));
        Ok(())
    }

    #[test]
    fn prior_absence_skips_positive_bias_and_keeps_current_independent() {
        let mut weights=[0.0_f32;COUNT];
        weights[1]=1.;weights[STATE_END]=2.;weights[CURRENT_END]=3.;weights[CURRENT_END+1]=4.;
        for i in [1,9,17,25] {weights[PRIOR_END+i]=1.;}
        let mut bytes=MAGIC.to_vec();for w in weights {bytes.extend_from_slice(&w.to_le_bytes());}
        assert_eq!(bytes.len(),5832);
        let scope=ContentDigest::of(b"synthetic-plan-history");
        let pin=PackagePin{interface:ContentDigest::of(PLAN_HISTORY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let model=NativeModel::<PlanHistoryCpu>::default();
        model.start(pin,PLAN_HISTORY_INTERFACE_V1,&bytes,scope,plan_history_cpu_v1_factory).unwrap();
        let current=PlanHistoryInput::new(band(&[0,1],1),None,0,2,0,true,false,[1,0,0,0,0,0,0],0,1,0,0).unwrap();
        let output=model.infer_pinned(scope,pin,current).unwrap();
        assert_eq!(output.prior(),&[0.;8]);assert_eq!(output.fused()[0],2.);
        let revised=PlanHistoryInput::new(band(&[11,1],1),Some(band(&[0,1],1)),1,4,0,true,true,[2,0,0,0,0,0,0],1,1,0,0).unwrap();
        let output=model.infer_pinned(scope,pin,revised).unwrap();
        assert!((output.fused()[0]-(6.+4.*3f64.ln())).abs()<1e-12);
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,revised,||true),Err(Error::Cancelled)));
        assert!(PlanHistoryInput::new(band(&[11,1],1),None,1,4,0,true,true,[2,0,0,0,0,0,0],1,1,0,0).is_none());
        model.stop().unwrap();
    }
}
