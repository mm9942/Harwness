//! Shared bounded descriptor-relative history custody. No data or
//! authority is returned by these primitives outside the local store owner.
use harw_fsutil::{EntryType,ensure_private_regular,entry_type_at};
use harw_fsutil::bounded_source::{SourceReadBudget,SourceReadRefusal};
use std::{collections::BTreeSet,fs::File,os::{fd::AsFd,unix::fs::MetadataExt},path::Path};

const MAX_EVENTS:u16=512;
const MAX_ENTRIES:u16=2048;
const MAX_BYTES:u32=64*1024*1024;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct HistoryLimits {
    pub max_events:u16,
    pub max_entries:u16,
    /// Total bytes read, including explicit final readback.
    pub max_bytes:u32,
}
impl HistoryLimits {
    pub const fn valid(self)->bool {
        self.max_events>0 && self.max_events<=MAX_EVENTS && self.max_entries>0
            && self.max_entries<=MAX_ENTRIES && self.max_bytes>0 && self.max_bytes<=MAX_BYTES
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum HistoryRefusal {
    Denied, Busy, Stale, Missing, Unsealed, UncommittedTail, Inconsistent, Budget, Unavailable,
}

pub(crate) type R<T>=Result<T,HistoryRefusal>;
use HistoryRefusal as E;

pub(crate) struct Reader<'a> {
    pub(crate) root:&'a File,
    pub(crate) remaining:u64,
    pub(crate) budget:&'a SourceReadBudget,
    pub(crate) live:&'a mut dyn FnMut()->bool,
}
pub(crate) fn io_error(error:std::io::Error)->E {
    match error.kind() {
        std::io::ErrorKind::NotFound=>E::Missing,
        std::io::ErrorKind::PermissionDenied=>E::Denied,
        _=>E::Unavailable,
    }
}
pub(crate) fn private(file:&File)->R<std::fs::Metadata> {
    ensure_private_regular(file).map_err(|_|E::Denied)?;
    let meta=file.metadata().map_err(io_error)?;
    if meta.nlink()!=1 { return Err(E::Denied); }
    Ok(meta)
}
fn source_error(error:SourceReadRefusal)->E {
    match error {
        SourceReadRefusal::Denied=>E::Denied,
        SourceReadRefusal::Budget=>E::Budget,
        SourceReadRefusal::Changed=>E::Stale,
        SourceReadRefusal::Invalid=>E::Inconsistent,
        SourceReadRefusal::Busy=>E::Busy,
        SourceReadRefusal::Io=>E::Unavailable,
    }
}
impl Reader<'_> {
    pub(crate) fn check(&mut self)->R<()> {
        self.budget.check(self.live).map_err(source_error)
    }
    pub(crate) fn read(&mut self,name:&str)->R<Vec<u8>> {
        let root=self.root;
        self.read_at(root,name)
    }
    pub(crate) fn read_at(&mut self,root:&File,name:&str)->R<Vec<u8>> {
        let before=self.budget.used_bytes();
        let result=self.budget.read_at(root.as_fd(),Path::new(name),self.remaining,self.remaining,self.live);
        let consumed=self.budget.used_bytes()-before;
        let Some(left)=self.remaining.checked_sub(consumed) else {self.budget.retire();return Err(E::Budget);};
        self.remaining=left;
        match result.map_err(source_error)? {
            Some(bytes)=>Ok(bytes),
            None=>{self.budget.retire();Err(E::Missing)}
        }
    }

    pub(crate) fn snapshots(&mut self,limit:u16)->R<BTreeSet<u64>> {
        let root=self.root;
        self.snapshots_at(root,limit)
    }
    pub(crate) fn snapshots_at(&mut self,root:&File,limit:u16)->R<BTreeSet<u64>> {
        self.check()?;
        let mut result=BTreeSet::new();
        let mut count=0_u16;
        for entry in rustix::fs::Dir::read_from(root.as_fd()).map_err(|e|io_error(e.into()))? {
            self.check()?;
            let entry=entry.map_err(|e|io_error(e.into()))?;
            let raw=entry.file_name().to_bytes();
            if raw==b"." || raw==b".." { continue; }
            count=count.checked_add(1).ok_or(E::Budget)?;
            if count>limit { return Err(E::Budget); }
            let Ok(name)=std::str::from_utf8(raw) else { continue; };
            let Some(number)=name.strip_prefix("rev-").and_then(|s|s.strip_suffix(".json")) else { continue; };
            let revision=number.parse::<u64>().map_err(|_|E::Inconsistent)?;
            if revision==0 || name!=format!("rev-{revision}.json")
                || entry_type_at(root.as_fd(),Path::new(name)).map_err(io_error)?!=Some(EntryType::File)
                || !result.insert(revision) { return Err(E::Inconsistent); }
        }
        self.check()?;
        Ok(result)
    }
}

/// A root captured while the ordinary persistent store is opened. Existing
/// path-oriented writers are unchanged. The optional reader never follows
/// a newly substituted root or repairs an absent mount. The descriptor is
/// retained for the store lifetime; no history bytes are read here.
#[derive(Debug)]
pub(crate) struct HistoryAnchor {
    path:std::path::PathBuf,
    root:File,
}
impl HistoryAnchor {
    pub(crate) fn capture(path:&Path)->Option<Self> {
        if !path.is_absolute() { return None; }
        let root=File::from(harw_fsutil::open_dir_nofollow(path).ok()?);
        harw_fsutil::ensure_owned_directory(&root).ok()?;
        let anchor=Self {path:path.to_path_buf(),root};
        anchor.current().then_some(anchor)
    }
    pub(crate) fn current(&self)->bool {
        let Ok(current)=harw_fsutil::open_dir_nofollow(&self.path).map(File::from) else {return false;};
        if harw_fsutil::ensure_owned_directory(&current).is_err()
            || harw_fsutil::ensure_owned_directory(&self.root).is_err() {return false;}
        match (self.root.metadata(),current.metadata()) {
            (Ok(a),Ok(b))=>(a.dev(),a.ino())==(b.dev(),b.ino()),
            _=>false,
        }
    }
    pub(crate) fn root(&self)->&File {&self.root}
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::{fs::OpenOptions,io::Write,os::unix::fs::OpenOptionsExt,cell::Cell};
    #[test]
    fn source_growth_cannot_read_past_remaining_allowance()->crate::test_support::TestResult{
        let temp=tempfile::tempdir()?;
        let path=temp.path().join("payload");
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(b"abc")?;
        let root=File::from(harw_fsutil::open_dir_nofollow(temp.path())?);
        let mut live=||true;
        let exact_budget=SourceReadBudget::new(3).ok_or(crate::test_support::TestError::Missing("budget"))?;
        let mut exact=Reader{root:&root,remaining:3,budget:&exact_budget,live:&mut live};
        assert_eq!(exact.read("payload"),Err(E::Budget));
        assert_eq!(exact.remaining,3);
        let good_budget=SourceReadBudget::new(4).ok_or(crate::test_support::TestError::Missing("budget"))?;
        let mut one_more=Reader{root:&root,remaining:4,budget:&good_budget,live:&mut live};
        assert_eq!(one_more.read("payload"),Ok(b"abc".to_vec()));
        assert_eq!(one_more.remaining,1);
        // Initial size fits. Grow after the first real read, at the
        // live gate before the next syscall. Exactly one further byte
        // fits; the second growth byte must not be read.
        let calls=Cell::new(0);
        let mut grow=||{
            calls.set(calls.get()+1);
            calls.get()!=3 || OpenOptions::new().append(true).open(&path)
                .and_then(|mut file|file.write_all(b"de")).is_ok()
        };
        let grow_budget=SourceReadBudget::new(9).ok_or(crate::test_support::TestError::Missing("budget"))?;
        let mut reader=Reader{root:&root,remaining:4,budget:&grow_budget,live:&mut grow};
        assert_eq!(reader.read("payload"),Err(E::Budget));
        assert_eq!(reader.remaining,0);
        assert_eq!(grow_budget.used_bytes(),4);
        assert!(!grow_budget.available());
        assert_eq!(std::fs::metadata(&path)?.len(),5);
        Ok(())
    }
    #[test]
    fn separate_readers_borrow_one_monotone_budget()->crate::test_support::TestResult{
        let first=tempfile::tempdir()?;
        let second=tempfile::tempdir()?;
        for dir in [&first,&second] {
            OpenOptions::new().write(true).create_new(true).mode(0o600)
                .open(dir.path().join("payload"))?.write_all(b"abc")?;
        }
        let a=File::from(harw_fsutil::open_dir_nofollow(first.path())?);
        let b=File::from(harw_fsutil::open_dir_nofollow(second.path())?);
        let budget=SourceReadBudget::new(8).ok_or(crate::test_support::TestError::Missing("budget"))?;
        let mark=budget.mark();
        let mut live=||true;
        let mut left=Reader{root:&a,remaining:4,budget:&budget,live:&mut live};
        assert_eq!(left.read("payload"),Ok(b"abc".to_vec()));
        assert!(mark.advanced(&budget));
        let mut right=Reader{root:&b,remaining:5,budget:&budget,live:&mut live};
        assert_eq!(right.read("payload"),Ok(b"abc".to_vec()));
        assert_eq!(budget.used_bytes(),6);
        assert_eq!(budget.remaining_bytes(),2);
        // Renewing only the history-local allowance grants no new source bytes.
        let mut fresh=Reader{root:&a,remaining:64,budget:&budget,live:&mut live};
        assert_eq!(fresh.read("payload"),Err(E::Budget));
        assert_eq!(budget.used_bytes(),6);
        assert!(!budget.available());
        assert!(!mark.same_budget(&budget));
        Ok(())
    }
    #[test]
    fn actual_goal_and_plan_stores_share_one_budget()->Result<(),Box<dyn std::error::Error>>{
        use crate::{FileGoalStore,GoalStore,FilePlanStore,PlanStore,Goal,GoalAction,GoalId,PlanId,PlanToolConfig};
        use crate::goal_history_density::{GoalHistorySelection,goal_snapshot_digest};
        use crate::plan_history_density::{PlanHistorySelection,plan_snapshot_digest};
        use crate::tenant_scope::{ScopedGoalStore,ScopedPlanStore};
        let temp=tempfile::tempdir()?;
        let goal_store=FileGoalStore::new(&temp.path().join("goal"))?;
        goal_store.apply(GoalAction::Set{goal:Goal::draft(GoalId::new("one"),"synthetic".into(),None)},"human:fixture")?;
        let goal=goal_store.current()?;
        let mut config=PlanToolConfig::enabled_defaults();config.persist=true;
        let plan_store=FilePlanStore::with_config(&temp.path().join("plan"),config)?;
        plan_store.create_for_tenant(PlanId::new("one"),"synthetic".into(),None,"human:fixture")?;
        let plan=plan_store.current()?;
        let gs=GoalHistorySelection{id:&goal.id,tenant:None,revision:goal.revision,
            snapshot:goal_snapshot_digest(&goal).ok_or("goal digest")?};
        let ps=PlanHistorySelection{id:&plan.id,tenant:None,revision:plan.revision,
            snapshot:plan_snapshot_digest(&plan).ok_or("plan digest")?,meta:plan_store.plan_meta(&plan.id)?};
        let limits=HistoryLimits{max_events:32,max_entries:128,max_bytes:2*1024*1024};
        let scoped_goal=ScopedGoalStore::new(&goal_store,None);
        let scoped_plan=ScopedPlanStore::new(&plan_store,None);
        let g:&dyn GoalStore=&scoped_goal;
        let p:&dyn PlanStore=&scoped_plan;
        // First establish the actual full source byte cost, including readback.
        let measure=SourceReadBudget::new(4*1024*1024).ok_or("budget")?;
        let first=g.observe_local_history_with_budget(gs,limits,&measure,&mut ||true).map_err(|why|format!("{why:?}"))?;
        let goal_bytes=measure.used_bytes();
        let second=p.observe_local_history_with_budget(ps,limits,&measure,&mut ||true).map_err(|why|format!("{why:?}"))?;
        let both=measure.used_bytes();
        assert!(goal_bytes>0 && both>goal_bytes);
        let replay=SourceReadBudget::new(both+1).ok_or("budget")?;
        assert_eq!(g.observe_local_history_with_budget(gs,limits,&replay,&mut ||true).map_err(|why|format!("{why:?}"))?.source_commitment(),first.source_commitment());
        assert_eq!(p.observe_local_history_with_budget(ps,limits,&replay,&mut ||true).map_err(|why|format!("{why:?}"))?.source_commitment(),second.source_commitment());
        assert_eq!(replay.used_bytes(),both);
        // Each local limit independently admits the reads, but the
        // shared cap is insufficient for the second complete history.
        let short=SourceReadBudget::new(both).ok_or("budget")?;
        assert!(g.observe_local_history_with_budget(gs,limits,&short,&mut ||true).is_ok());
        assert_eq!(p.observe_local_history_with_budget(ps,limits,&short,&mut ||true).err(),Some(E::Budget));
        assert!(short.used_bytes()<=both);
        assert!(!short.available());
        let before=short.used_bytes();
        assert!(g.observe_local_history_with_budget(gs,limits,&short,&mut ||true).is_err());
        assert_eq!(short.used_bytes(),before);
        // Unsupported trait implementation cannot silently replace the budget.
        let empty=crate::InMemoryGoalStore::new();
        let absent=SourceReadBudget::new(both+1).ok_or("budget")?;
        assert_eq!(empty.observe_local_history_with_budget(gs,limits,&absent,&mut ||true).err(),Some(E::Unavailable));
        assert!(!absent.available());
        Ok(())
    }
    #[test]
    fn current_goal_and_plan_are_derived_from_exact_sealed_sources()->Result<(),Box<dyn std::error::Error>>{
        use crate::{FileGoalStore,GoalStore,FilePlanStore,PlanStore,Goal,GoalAction,GoalId,GoalPatch,PlanAction,PlanId,PlanToolConfig};
        use crate::goal_history_density::{GoalCurrentSelection,GoalHistorySelection,goal_snapshot_digest};
        use crate::plan_history_density::{PlanCurrentSelection,PlanHistorySelection,plan_snapshot_digest};
        use crate::tenant_scope::{ScopedGoalStore,ScopedPlanStore};
        use crate::testing::base_node;
        use harw_types::TenantId;
        let temp=tempfile::tempdir()?;
        let tenant=TenantId::from_str("fixture-a");
        let alien=TenantId::from_str("fixture-b");
        let goal_store=FileGoalStore::new(&temp.path().join("goal"))?;
        goal_store.apply(GoalAction::Set{goal:Goal::draft(GoalId::new("one"),"synthetic".into(),Some(tenant.clone()))},"human:fixture")?;
        goal_store.apply(GoalAction::Refine{patch:GoalPatch{statement:Some("revised".into()),..GoalPatch::default()}},"human:fixture")?;
        let goal=goal_store.current()?;
        let mut config=PlanToolConfig::enabled_defaults();config.persist=true;
        let plan_store=FilePlanStore::with_config(&temp.path().join("plan"),config)?;
        plan_store.create_for_tenant(PlanId::new("one"),"synthetic".into(),Some(tenant.clone()),"human:fixture")?;
        plan_store.apply(PlanAction::AddNode{node:base_node("new")},"human:fixture")?;
        plan_store.apply(PlanAction::Inspect,"human:fixture")?;
        let plan=plan_store.current()?;
        let gs=GoalCurrentSelection{id:&goal.id,tenant:Some(&tenant),revision:goal.revision};
        let ps=PlanCurrentSelection{id:&plan.id,tenant:Some(&tenant),revision:plan.revision};
        let limits=HistoryLimits{max_events:32,max_entries:128,max_bytes:2*1024*1024};
        let scoped_goal=ScopedGoalStore::new(&goal_store,Some(tenant.clone()));
        let scoped_plan=ScopedPlanStore::new(&plan_store,Some(tenant.clone()));
        let g:&dyn GoalStore=&scoped_goal;
        let p:&dyn PlanStore=&scoped_plan;
        let allocation=||SourceReadBudget::new(4*1024*1024).ok_or("budget");
        let shared=allocation()?;
        let actual_g=g.observe_current_with_budget(gs,limits,&shared,&mut ||true).map_err(|why|format!("{why:?}"))?;
        let actual_p=p.observe_current_with_budget(ps,limits,&shared,&mut ||true).map_err(|why|format!("{why:?}"))?;
        assert_eq!(goal_snapshot_digest(actual_g.goal()),goal_snapshot_digest(&goal));
        assert_eq!(plan_snapshot_digest(actual_p.plan()),plan_snapshot_digest(&plan));
        assert_eq!(actual_p.meta(),plan_store.plan_meta(&plan.id)?);
        let pinned_g=GoalHistorySelection{id:gs.id,tenant:gs.tenant,revision:gs.revision,
            snapshot:goal_snapshot_digest(&goal).ok_or("goal digest")?};
        let pinned_p=PlanHistorySelection{id:ps.id,tenant:ps.tenant,revision:ps.revision,
            snapshot:plan_snapshot_digest(&plan).ok_or("plan digest")?,meta:actual_p.meta()};
        let check=allocation()?;
        assert_eq!(g.observe_local_history_with_budget(pinned_g,limits,&check,&mut ||true)
            .map_err(|why|format!("{why:?}"))?.source_commitment(),actual_g.observation().source_commitment());
        assert_eq!(p.observe_local_history_with_budget(pinned_p,limits,&check,&mut ||true)
            .map_err(|why|format!("{why:?}"))?.source_commitment(),actual_p.observation().source_commitment());
        assert_eq!(shared.used_bytes(),check.used_bytes());

        let foreign=allocation()?;
        assert_eq!(g.observe_current_with_budget(GoalCurrentSelection{tenant:Some(&alien),..gs},limits,&foreign,&mut ||panic!("foreign scope read")).err(),Some(E::Denied));
        assert_eq!(foreign.used_bytes(),0);assert!(!foreign.available());
        let foreign=allocation()?;
        assert_eq!(p.observe_current_with_budget(PlanCurrentSelection{tenant:Some(&alien),..ps},limits,&foreign,&mut ||panic!("foreign scope read")).err(),Some(E::Denied));
        assert_eq!(foreign.used_bytes(),0);assert!(!foreign.available());

        // The same scope/ID cannot borrow a now historical revision.
        goal_store.apply(GoalAction::Inspect,"human:fixture")?;
        plan_store.apply(PlanAction::Inspect,"human:fixture")?;
        let stale=allocation()?;
        assert_eq!(g.observe_current_with_budget(gs,limits,&stale,&mut ||true).err(),Some(E::Stale));
        assert!(!stale.available());
        let stale=allocation()?;
        assert_eq!(p.observe_current_with_budget(ps,limits,&stale,&mut ||true).err(),Some(E::Stale));
        assert!(!stale.available());
        let absent=allocation()?;
        assert_eq!(crate::InMemoryGoalStore::new().observe_current_with_budget(gs,limits,&absent,&mut ||true).err(),Some(E::Unavailable));
        assert!(!absent.available());
        Ok(())
    }
}
