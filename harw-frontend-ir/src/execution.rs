//! Deterministic document translation task coordinator. It maps precompiled
//! budget batches to disjoint scopes; it does not grant model, browser, job,
//! memory, network or rendering authority. The calling runtime enforces those.
//! A one-batch document creates exactly one task. Out-of-order completions are
//! reassembled by their native scope, never by model-supplied target IDs.
use crate::{document::DocumentPlan,live::{Error,Patch,Snapshot}};
use std::{ops::Range,sync::Arc};

const MAX_PARALLEL:usize=8;

/// A runtime capacity ceiling, further narrowed by configured provider/model
/// limits. Actual request/token pacing remains the provider budget registry's
/// responsibility. Zero is invalid, not an instruction to dispatch unbounded.
pub fn bounded_parallelism(planned:usize,runtime:usize,provider:Option<usize>,
                           provider_budget:Option<usize>,model_budget:Option<usize>)->Result<usize,Error>{
    if planned==0||runtime==0||[provider,provider_budget,model_budget].into_iter().flatten().any(|v|v==0){
        return Err(Error::Coverage);
    }
    Ok([Some(planned),Some(runtime),Some(MAX_PARALLEL),provider,provider_budget,model_budget]
        .into_iter().flatten().min().ok_or(Error::Coverage)?)
}

#[derive(Clone,Debug)]
pub struct TaskRef{
    // Identity is process-local, not a remote grant. A ref from another
    // coordinator with the same numeric index cannot discharge this task.
    owner:Arc<()>,index:usize,range:Range<usize>,
}
impl TaskRef{
    pub fn index(&self)->usize{self.index}
    pub fn range(&self)->Range<usize>{self.range.clone()}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Progress{
    pub planned:usize,pub pending:usize,pub running:usize,pub completed:usize,pub retired:usize,pub failed:bool,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum TaskPhase{Pending,Running,Complete,Retired}
enum TaskState{Pending,Running,Complete(Vec<String>),Retired}

/// A local use-only graph over a single frozen document plan. Each worker
/// receives only its exact contiguous task and returns ordered text values.
/// The coordinator owns scheduling and merge; workers never write the DOM.
pub struct DocumentExecution{
    plan:DocumentPlan,owner:Arc<()>,tasks:Vec<TaskState>,width:usize,failed:bool,
}
impl DocumentExecution{
    pub fn new(plan:DocumentPlan,width:usize)->Result<Self,Error>{
        let width=bounded_parallelism(plan.batches().len(),width,None,None,None)?;
        let tasks=(0..plan.batches().len()).map(|_|TaskState::Pending).collect();
        Ok(Self{plan,owner:Arc::new(()),tasks,width,failed:false})
    }
    pub fn progress(&self)->Progress{
        let(mut pending,mut running,mut completed,mut retired)=(0,0,0,0);
        for state in &self.tasks{match state{TaskState::Pending=>pending+=1,TaskState::Running=>running+=1,
            TaskState::Complete(_)=>completed+=1,TaskState::Retired=>retired+=1}}
        Progress{planned:self.tasks.len(),pending,running,completed,retired,failed:self.failed}
    }
    /// Read-only, coordinate-free task status for orchestration UI; no literal
    /// strings or renderer identifiers in the progress projection.
    pub fn task_phases(&self)->Vec<TaskPhase>{
        self.tasks.iter().map(|state|match state{
            TaskState::Pending=>TaskPhase::Pending,TaskState::Running=>TaskPhase::Running,
            TaskState::Complete(_)=>TaskPhase::Complete,TaskState::Retired=>TaskPhase::Retired,
        }).collect()
    }
    pub fn issue_ready(&mut self)->Vec<TaskRef>{
        if self.failed{return Vec::new();}
        let capacity=self.width.saturating_sub(self.progress().running);
        let mut ready=Vec::new();
        for(index,state)in self.tasks.iter_mut().enumerate(){
            if ready.len()==capacity{break;}
            if matches!(state,TaskState::Pending){
                *state=TaskState::Running;
                ready.push(TaskRef{owner:Arc::clone(&self.owner),index,range:self.plan.batches()[index].range.clone()});
            }
        }
        ready
    }
    /// Reject duplicate, stale, cross-plan, malformed or incomplete worker
    /// output. Any ambiguous/corrupt receipt retires the whole graph. No partial
    /// result is exposed and no replacement attempt is generated.
    pub fn accept(&mut self,task:&TaskRef,current:&Snapshot,values:Vec<String>)->Result<(),Error>{
        let valid=!self.failed&&self.plan.snapshot()==current&&Arc::ptr_eq(&task.owner,&self.owner)&&
            self.plan.batches().get(task.index).is_some_and(|b|b.range==task.range)&&
            self.tasks.get(task.index).is_some_and(|s|matches!(s,TaskState::Running))&&
            values.len()==task.range.len()&&values.iter().all(|v|super::safe(v)&&!v.contains(['<','>']));
        if !valid{self.abort();return Err(Error::Coverage);}
        self.tasks[task.index]=TaskState::Complete(values);
        Ok(())
    }
    pub fn abort(&mut self){
        self.failed=true;
        // Retire all staged results and prohibit further task admissions.
        self.tasks.iter_mut().for_each(|state|*state=TaskState::Retired);
    }
    /// The caller still supplies a fresh renderer snapshot and an independent
    /// apply authority. Only the complete graph may become a compiler patch.
    pub fn finish(self,current:&Snapshot)->Result<Patch,Error>{
        if self.failed||self.tasks.iter().any(|s|!matches!(s,TaskState::Complete(_))){return Err(Error::Coverage);}
        let mut ordered=Vec::with_capacity(self.plan.snapshot().slots.len());
        for task in self.tasks{
            if let TaskState::Complete(mut values)=task{ordered.append(&mut values);}
        }
        self.plan.compile(current,ordered)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use crate::{document::{compile_document,Limits,Measure},live::{DocumentRevision,Slot,Role}};
    fn plan(count:usize,batch_size:usize)->DocumentPlan{
        let slots=(0..count).map(|i|Slot{id:i as u64+1,group:i as u64+1,role:Role::Prose,source_digest:[(i+1) as u8;32]}).collect();
        let s=Snapshot{document:DocumentRevision{surface:"fixture".into(),navigation:"visit".into(),epoch:1,revision:1},slots};
        compile_document(s,&vec![Measure{input:16,output:100};count],
            Limits{context_tokens:16384,output_tokens:batch_size*100+64}).unwrap()
    }
    #[test]
    fn one_budget_batch_stays_one_even_with_many_workers(){
        let p=plan(80,80);let snapshot=p.snapshot().clone();
        let mut graph=DocumentExecution::new(p,8).unwrap();
        let ready=graph.issue_ready();assert_eq!(ready.len(),1);
        assert!(graph.issue_ready().is_empty());
        graph.accept(&ready[0],&snapshot,vec!["translated".into();80]).unwrap();
        assert_eq!(graph.finish(&snapshot).unwrap().literals.len(),80);
    }
    #[test]
    fn bounded_out_of_order_receipts_merge_by_native_scope(){
        let p=plan(12,3);let snapshot=p.snapshot().clone();
        let width=bounded_parallelism(p.batches().len(),8,Some(3),Some(2),None).unwrap();
        assert_eq!(width,2);
        let mut graph=DocumentExecution::new(p,width).unwrap();
        let first=graph.issue_ready();assert_eq!(first.len(),2);
        let values=|t:&TaskRef|t.range().map(|n|format!("translated {n}")).collect();
        graph.accept(&first[1],&snapshot,values(&first[1])).unwrap();
        let next=graph.issue_ready();assert_eq!(next.len(),1);
        graph.accept(&next[0],&snapshot,values(&next[0])).unwrap();
        let last=graph.issue_ready();assert_eq!(last.len(),1);
        graph.accept(&last[0],&snapshot,values(&last[0])).unwrap();
        graph.accept(&first[0],&snapshot,values(&first[0])).unwrap();
        let patch=graph.finish(&snapshot).unwrap();
        assert_eq!(patch.literals[0].value,"translated 0");
        assert_eq!(patch.literals[11].value,"translated 11");
    }
    #[test]
    fn stale_cross_graph_and_duplicate_do_not_release_partial_patch(){
        let p=plan(4,2);let snapshot=p.snapshot().clone();
        let mut graph=DocumentExecution::new(p.clone(),2).unwrap();
        let mut other=DocumentExecution::new(p.clone(),2).unwrap();
        let foreign=other.issue_ready().remove(0);let _=graph.issue_ready();
        assert!(graph.accept(&foreign,&snapshot,vec!["x".into();2]).is_err());
        assert!(graph.issue_ready().is_empty());assert_eq!(graph.progress().retired,2);assert!(graph.finish(&snapshot).is_err());
        let mut graph=DocumentExecution::new(p.clone(),2).unwrap();let tasks=graph.issue_ready();
        graph.accept(&tasks[0],&snapshot,vec!["a".into();2]).unwrap();
        assert!(graph.accept(&tasks[0],&snapshot,vec!["a".into();2]).is_err());
        assert!(graph.finish(&snapshot).is_err());
        let mut graph=DocumentExecution::new(p,2).unwrap();let tasks=graph.issue_ready();
        let mut stale=snapshot.clone();stale.document.revision+=1;
        assert!(graph.accept(&tasks[0],&stale,vec!["a".into();2]).is_err());
        assert!(graph.finish(&snapshot).is_err());
        assert!(bounded_parallelism(4,8,Some(0),None,None).is_err());
    }
}
