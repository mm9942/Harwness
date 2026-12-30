//! Independently packaged current Goal cohort encoding. No GoalId, tenant,
//! statement, evidence text, prior Set cohort, or verified-success claim.
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};
use super::history_cpu_layers::{WIDTH,count,flag,sum,decode,layer,live,fuse};

pub const GOAL_HISTORY_INTERFACE_V1:&[u8]=
    b"harwness.local-goal-history/v1:GoalHistoryInput->GoalHistoryEmbeddings;factory/v1:VerifiedPackage->GoalHistoryCpu";
const MAGIC:&[u8;8]=b"HWGOAL01";
const COVER_END:usize=4*WIDTH;
const CURRENT_END:usize=COVER_END+15*WIDTH;
const ACTION_END:usize=CURRENT_END+10*WIDTH;
const EDGE_END:usize=ACTION_END+37*WIDTH;
const COUNT:usize=EDGE_END+33*WIDTH;

#[derive(Clone,Copy,PartialEq,Eq)]
pub struct GoalHistoryInput {
    coverage:[u16;3],current_status:u8,current_counts:[u16;8],actions:[u16;9],edges:[u16;36],
}
impl GoalHistoryInput {
    /// The optional host link consumes an actual verified store projection.
    /// No source commitment, goal identity, text or authority enters the
    /// model request. The live owner must still revalidate before use.
    #[cfg(all(unix,feature="local-goal-history-source"))]
    pub fn from_observation(observation:&harw_plan::goal_history_density::GoalHistoryObservation)->Option<Self> {
        let f=observation.features();
        Self::new([f.committed_rows,f.skipped_revision_slots,f.skipped_with_journal_record],
            f.current_status,f.current_counts,f.recorded_actions,f.status_edges)
    }

    /// Coverage = committed rows, skipped revision slots, skipped slots
    /// with a journal row. Edges include same-state committed events. A
    /// missing or unverified history cannot be represented as zero rows.
    pub fn new(coverage:[u16;3],current_status:u8,current_counts:[u16;8],actions:[u16;9],edges:[u16;36])->Option<Self> {
        let [rows,skipped,retained]=coverage;
        if !(1..=512).contains(&rows) || skipped>512 || retained>skipped || current_status>=6
            || current_counts[6]>1 || current_counts[7]>1
            || actions[0]!=1 || sum(&actions)!=u32::from(rows)
            || sum(&edges)!=u32::from(rows)-1 {
            return None;
        }
        Some(Self {coverage,current_status,current_counts,actions,edges})
    }
}
pub struct GoalHistoryCpu {weights:[f32;COUNT]}
#[derive(Clone,PartialEq)]
pub struct GoalHistoryEmbeddings { coverage:[f64;WIDTH],current:[f64;WIDTH],actions:[f64;WIDTH],edges:[f64;WIDTH],fused:[f64;WIDTH] }
impl GoalHistoryEmbeddings {
    pub fn coverage(&self)->&[f64;WIDTH] {&self.coverage}
    pub fn current(&self)->&[f64;WIDTH] {&self.current}
    pub fn actions(&self)->&[f64;WIDTH] {&self.actions}
    pub fn edges(&self)->&[f64;WIDTH] {&self.edges}
    pub fn fused(&self)->&[f64;WIDTH] {&self.fused}
}
pub fn goal_history_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<GoalHistoryCpu,Error> {
    if package.interface()!=GOAL_HISTORY_INTERFACE_V1 {return Err(Error::PackageMismatch);}
    Ok(GoalHistoryCpu {weights:decode(package.weights(),MAGIC)?})
}
impl Engine for GoalHistoryCpu {
    type Request=GoalHistoryInput;
    type Response=GoalHistoryEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        live(cancel)?;
        let coverage=layer(&self.weights[..COVER_END],input.coverage.map(count));
        live(cancel)?;
        let mut current_in=[0.;14];
        current_in[usize::from(input.current_status)]=1.;
        for (i,c) in input.current_counts.into_iter().enumerate() {
            current_in[6+i]=if i<6 {count(c)} else {flag(c==1)};
        }
        let current=layer(&self.weights[COVER_END..CURRENT_END],current_in);
        live(cancel)?;
        let actions=layer(&self.weights[CURRENT_END..ACTION_END],input.actions.map(count));
        live(cancel)?;
        let edges=layer(&self.weights[ACTION_END..EDGE_END],input.edges.map(count));
        let fused=fuse(&self.weights[EDGE_END..],[coverage,current,actions,edges],cancel)?;
        Ok(GoalHistoryEmbeddings{coverage,current,actions,edges,fused})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel,PackagePin};
    #[cfg(all(unix,feature="local-goal-history-source"))]
    #[test]
    fn actual_scoped_goal_history_reaches_its_own_cpu_abi()->Result<(),Box<dyn std::error::Error>> {
        use harw_plan::{FileGoalStore,GoalStore,Goal,GoalId,GoalAction,goal::GoalPatch,
            tenant_scope::ScopedGoalStore,goal_history_density::{GoalHistoryLimits,GoalHistorySelection,goal_snapshot_digest}};
        let temp=tempfile::tempdir()?;
        let store=FileGoalStore::new(temp.path())?;
        let draft=harw_plan::goal::Goal::draft(GoalId::new("synthetic"),"fixture".into(),None);
        // Same scope selected explicitly, with a second recorded revision.
        store.apply(GoalAction::Set{goal:draft},"human:fixture")?;
        store.apply(GoalAction::Refine{patch:GoalPatch {statement:Some("revised".into()),..GoalPatch::default()}},"human:fixture")?;
        let scoped=ScopedGoalStore::new(&store,None);
        let goal=scoped.current()?;
        let selection=GoalHistorySelection {id:&goal.id,tenant:goal.tenant.as_ref(),revision:goal.revision,
            snapshot:goal_snapshot_digest(&goal).ok_or("snapshot")?};
        let limits=GoalHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
        let observation=scoped.observe_local_history(selection,limits,&mut ||true).map_err(|why|format!("{why:?}"))?;
        let actual=GoalHistoryInput::from_observation(&observation).ok_or("source mapping")?;
        assert_eq!(observation.features().committed_rows,2);
        let mut weights=[0.0_f32;COUNT];
        weights[CURRENT_END+1]=2.;
        let mut bytes=MAGIC.to_vec();for w in weights {bytes.extend_from_slice(&w.to_le_bytes());}
        let pin=PackagePin{interface:ContentDigest::of(GOAL_HISTORY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let scope=ContentDigest::of(b"synthetic-goal-encoding");
        let model=NativeModel::<GoalHistoryCpu>::default();
        model.start(pin,GOAL_HISTORY_INTERFACE_V1,&bytes,scope,goal_history_cpu_v1_factory)?;
        let output=model.infer_pinned(scope,pin,actual)?;
        assert!((output.actions()[0]-2.*2f64.ln()).abs()<1e-12);
        model.stop()?;
        let repeated=scoped.observe_local_history(selection,limits,&mut ||true).map_err(|why|format!("{why:?}"))?;
        assert_eq!(observation.source_commitment(),repeated.source_commitment());
        assert!(GoalHistoryInput::from_observation(&repeated).as_ref()==Some(&actual));
        Ok(())
    }

    #[test]
    fn exact_package_and_independent_inputs() {
        let mut weights=[0.0_f32;COUNT];
        weights[1]=1.;weights[COVER_END+2]=2.;weights[CURRENT_END+1]=3.;weights[ACTION_END+2]=4.;
        for i in [1,9,17,25] {weights[EDGE_END+i]=1.;}
        let mut bytes=MAGIC.to_vec();for w in weights {bytes.extend_from_slice(&w.to_le_bytes());}
        assert_eq!(bytes.len(),3176);
        let scope=ContentDigest::of(b"synthetic-goal-history");
        let pin=PackagePin{interface:ContentDigest::of(GOAL_HISTORY_INTERFACE_V1),weights:ContentDigest::of(&bytes)};
        let model=NativeModel::<GoalHistoryCpu>::default();
        model.start(pin,GOAL_HISTORY_INTERFACE_V1,&bytes,scope,goal_history_cpu_v1_factory).unwrap();
        let mut edges=[0;36];edges[1]=1;
        let input=GoalHistoryInput::new([2,0,0],1,[1,0,0,0,0,0,0,0],[1,0,0,0,0,0,1,0,0],edges).unwrap();
        let output=model.infer_pinned(scope,pin,input).unwrap();
        assert!((output.fused()[0]-(3f64.ln()+2.+7.*2f64.ln())).abs()<1e-12);
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,input,||true),Err(Error::Cancelled)));
        assert!(GoalHistoryInput::new([0,0,0],0,[0;8],[0;9],[0;36]).is_none());
        assert!(GoalHistoryInput::new([2,0,1],1,[0;8],[1,0,0,0,0,0,1,0,0],edges).is_none());
        model.stop().unwrap();
    }
}
