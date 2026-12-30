//! Independent anonymous Plan-history lane. The original source is the
//! active exact Plan's transaction-framed WAL under the catalog lock, not
//! a generic PlanStore::history() response or a different active Plan.
//! Snapshots are sealed checkpoints, not the commit authority for WAL.
//! Recorded states/receipts are observations, never completion evidence.

use crate::{Plan,PlanAction,PlanId,RevisionId,PlanNodeStatus,config::PlanToolConfig,
    catalog::{PlanIndex,PlanMeta,PlanApproval,PLAN_INDEX_FILE,PLAN_INDEX_VERSION},
    file_store::{RootLock,seal},file_wal,mutation::apply_mutation,validate::validate_with};
use crate::history_source::{Reader,R,private,io_error};
pub use crate::history_source::{HistoryLimits as PlanHistoryLimits,HistoryRefusal as PlanHistoryRefusal};
use PlanHistoryRefusal as E;
use harw_types::{ContentDigest,TenantId};
use harw_fsutil::{OpenMode,ensure_owned_directory,open_beneath,open_dir_at,same_file_at};
use std::{collections::{BTreeMap,BTreeSet},fs::File,io::Cursor,os::fd::AsFd,path::Path};

#[derive(Clone,Copy)]
pub struct PlanHistorySelection<'a> {
    pub id:&'a PlanId,
    pub tenant:Option<&'a TenantId>,
    pub revision:RevisionId,
    pub snapshot:ContentDigest,
    pub meta:PlanMeta,
}
/// Exact selection from a live job's admitted scope and revision. No
/// caller-supplied snapshot or catalog metadata is accepted on this path.
#[derive(Clone,Copy)]
pub struct PlanCurrentSelection<'a> {
    pub id:&'a PlanId,
    pub tenant:Option<&'a TenantId>,
    pub revision:RevisionId,
}

/// Host-only current object returned by the same validated history read.
/// Not serializable, not a model input and not authorization to mutate.
pub struct PlanCurrentSource {
    plan:Plan,
    meta:PlanMeta,
    observation:PlanHistoryObservation,
}
impl PlanCurrentSource {
    pub fn plan(&self)->&Plan {&self.plan}
    pub fn meta(&self)->PlanMeta {self.meta}
    pub fn observation(&self)->&PlanHistoryObservation {&self.observation}
}

pub fn plan_snapshot_digest(plan:&Plan)->Option<ContentDigest> {
    serde_json::to_vec(plan).ok().map(|bytes|ContentDigest::of(&bytes))
}

/// Current strategy epoch and preceding epochs are separate, even when
/// the same PlanId is retained. BindGoal and Supersede start new epochs.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct PlanHistoryBand {
    pub rows:u16,
    /// Create, AddNode, UpdateNode, AddDependency, SetStatus,
    /// AttachEvidence, Invalidate, Supersede, Expand, Condense,
    /// Reopen, BindGoal, Inspect.
    pub recorded_actions:[u16;13],
    /// Draft, Ready, InProgress, Blocked, Completed, Superseded,
    /// Invalidated. Only actual status changes, not repeated no-op events.
    pub status_changes:[u16;49],
    pub introduced_nodes:u16,
}
impl Default for PlanHistoryBand {
    fn default()->Self { Self {rows:0,recorded_actions:[0;13],status_changes:[0;49],introduced_nodes:0} }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct PlanHistoryFeatures {
    pub current_epoch:PlanHistoryBand,
    pub prior_epochs:PlanHistoryBand,
    pub prior_epoch_count:u16,
    /// Number of observed committed WAL transaction boundaries. A batch
    /// can contain several events. Neither count is a count of jobs.
    pub committed_transactions:u16,
    pub recorded_progress_receipts:u16,
    pub approval_confirmed:bool,
    pub current_statuses:[u16;7],
    pub inherited_nodes:u16,
    pub introduced_current_nodes:u16,
    pub current_dependencies:u16,
    pub current_evidence_references:u16,
    pub bound_goal_present:bool,
}
pub struct PlanHistoryObservation { source_commitment:ContentDigest,features:PlanHistoryFeatures }
impl PlanHistoryObservation {
    pub fn source_commitment(&self)->ContentDigest { self.source_commitment }
    pub fn features(&self)->&PlanHistoryFeatures { &self.features }
}

fn action(action:&PlanAction)->usize {
    match action {
        PlanAction::Create{..}=>0,PlanAction::AddNode{..}=>1,PlanAction::UpdateNode{..}=>2,
        PlanAction::AddDependency{..}=>3,PlanAction::SetStatus{..}=>4,PlanAction::AttachEvidence{..}=>5,
        PlanAction::Invalidate{..}=>6,PlanAction::Supersede{..}=>7,PlanAction::Expand{..}=>8,
        PlanAction::Condense{..}=>9,PlanAction::Reopen{..}=>10,PlanAction::BindGoal{..}=>11,PlanAction::Inspect=>12,
    }
}
fn status(status:PlanNodeStatus)->usize {
    match status { PlanNodeStatus::Draft=>0,PlanNodeStatus::Ready=>1,PlanNodeStatus::InProgress=>2,
        PlanNodeStatus::Blocked=>3,PlanNodeStatus::Completed=>4,PlanNodeStatus::Superseded=>5,PlanNodeStatus::Invalidated=>6 }
}
fn add(out:&mut u16,n:usize)->R<()> {
    *out=out.checked_add(u16::try_from(n).map_err(|_|E::Budget)?).ok_or(E::Budget)?;
    Ok(())
}
fn fold_band(target:&mut PlanHistoryBand,source:&PlanHistoryBand)->R<()> {
    add(&mut target.rows,usize::from(source.rows))?;
    add(&mut target.introduced_nodes,usize::from(source.introduced_nodes))?;
    for (a,b) in target.recorded_actions.iter_mut().zip(source.recorded_actions) { add(a,usize::from(b))?; }
    for (a,b) in target.status_changes.iter_mut().zip(source.status_changes) { add(a,usize::from(b))?; }
    Ok(())
}
fn exact_owner(plan:&Plan,selection:PlanCurrentSelection<'_>)->bool {
    &plan.id==selection.id && plan.tenant.as_ref()==selection.tenant
}
fn checkpoint(reader:&mut Reader<'_>,dir:&File,revision:u64)->R<Plan> {
    let bytes=reader.read_at(dir,&format!("rev-{revision}.json"))?;
    let seal_bytes=reader.read_at(dir,&format!("rev-{revision}.seal")).map_err(|why|
        if why==E::Missing { E::Unsealed } else { why })?;
    let pin:seal::SnapshotSeal=serde_json::from_slice(&seal_bytes).map_err(|_|E::Inconsistent)?;
    let digest=ContentDigest::of(&bytes).to_string();
    // Current FilePlanStore checkpoints begin a new integrity chain.
    if pin.version!=seal::SEAL_VERSION || pin.revision!=revision
        || pin.digest!=digest || pin.prev_chain.is_some() || pin.prev_revision.is_some()
        || pin.chain!=seal::chain_value(None,revision,&digest) {
        return Err(E::Inconsistent);
    }
    let plan:Plan=serde_json::from_slice(&bytes).map_err(|_|E::Inconsistent)?;
    if plan.revision.value()!=revision { return Err(E::Inconsistent); }
    Ok(plan)
}
fn strict_frames(reader:&mut Reader<'_>,bytes:&[u8],limit:u16)->R<()> {
    if !bytes.ends_with(b"\n") { return Err(E::UncommittedTail); }
    let mut events=0;
    for line in bytes[..bytes.len()-1].split(|byte|*byte==b'\n') {
        reader.check()?;
        if line.len()>=file_wal::MAX_RECORD_BYTES { return Err(E::Budget); }
        let value=serde_json::from_slice::<serde_json::Value>(line);
        reader.check()?;
        let value=value.map_err(|_|E::Inconsistent)?;
        let batch=value.get("batch").ok_or(E::Unsealed)?;
        let rows=batch.get("events").and_then(serde_json::Value::as_array).ok_or(E::Inconsistent)?;
        if rows.is_empty() { return Err(E::Inconsistent); }
        add(&mut events,rows.len())?;
        if events>limit { return Err(E::Budget); }
    }
    Ok(())
}

/// Read only the currently active, explicitly selected plan under the
/// original store root lock. No catalog fallback, other plan WAL, WAL
/// recovery or permission escalation. The caller must independently own
/// the anchored descriptor and keep its live authorization current.
pub fn observe_plan_history(root:&File,selection:PlanHistorySelection<'_>,config:&PlanToolConfig,
    limits:PlanHistoryLimits,live:impl FnMut()->bool)->R<PlanHistoryObservation> {
    if !limits.valid(){return Err(E::Denied);}
    let budget=harw_fsutil::bounded_source::SourceReadBudget::new(u64::from(limits.max_bytes)).ok_or(E::Budget)?;
    observe_plan_history_with_budget(root,selection,config,limits,&budget,live)
}

pub(crate) fn observe_plan_history_with_budget(root:&File,selection:PlanHistorySelection<'_>,config:&PlanToolConfig,
    limits:PlanHistoryLimits,budget:&harw_fsutil::bounded_source::SourceReadBudget,live:impl FnMut()->bool)->R<PlanHistoryObservation> {
    let exact=PlanCurrentSelection{id:selection.id,tenant:selection.tenant,revision:selection.revision};
    let result=observe_plan_history_inner(root,exact,config,limits,Some((selection.snapshot,selection.meta)),budget,live).map(|source|source.observation);
    if result.is_err(){budget.retire();}
    result
}

pub(crate) fn observe_plan_current_with_budget(root:&File,selection:PlanCurrentSelection<'_>,config:&PlanToolConfig,
    limits:PlanHistoryLimits,budget:&harw_fsutil::bounded_source::SourceReadBudget,live:impl FnMut()->bool)->R<PlanCurrentSource> {
    let result=observe_plan_history_inner(root,selection,config,limits,None,budget,live);
    if result.is_err(){budget.retire();}
    result
}

fn observe_plan_history_inner(root:&File,selection:PlanCurrentSelection<'_>,config:&PlanToolConfig,
    limits:PlanHistoryLimits,expected:Option<(ContentDigest,PlanMeta)>,budget:&harw_fsutil::bounded_source::SourceReadBudget,mut live:impl FnMut()->bool)->R<PlanCurrentSource> {
    if !limits.valid() || !config.persist || config.require_enabled().is_err()
        || selection.revision.value()==0 || expected.is_some_and(|(pin,_)|pin.as_bytes()==&[0;32])
        || PlanId::parse(selection.id.as_str()).is_err() || !live() {
        return Err(E::Denied);
    }
    budget.check(&mut live).map_err(|_|E::Denied)?;
    ensure_owned_directory(root).map_err(|_|E::Denied)?;
    let lock_name=Path::new(".plan-store.lock");
    let file=open_beneath(root.as_fd(),lock_name,OpenMode::read_only()).map_err(io_error)?;
    private(&file)?;
    let _lock=RootLock::observe_file(file.try_clone().map_err(io_error)?).map_err(|error|
        if matches!(error,crate::PlanError::StoreContended) { E::Busy } else { E::Unavailable })?;
    if !same_file_at(root.as_fd(),lock_name,&file).map_err(io_error)? { return Err(E::Stale); }
    let mut reader=Reader {root,remaining:u64::from(limits.max_bytes),budget,live:&mut live};
    let index_bytes=reader.read(PLAN_INDEX_FILE)?;
    let index_digest=ContentDigest::of(&index_bytes);
    let index:PlanIndex=serde_json::from_slice(&index_bytes).map_err(|_|E::Inconsistent)?;
    let meta=index.plans.get(selection.id.as_str()).copied().ok_or(E::Stale)?;
    if index.version!=PLAN_INDEX_VERSION || index.active_id().as_ref()!=Some(selection.id)
        || expected.is_some_and(|(_,pin)|pin!=meta) || meta.archived {
        return Err(E::Stale);
    }
    reader.check()?;
    let plans=open_dir_at(root.as_fd(),Path::new("plans")).map_err(io_error)?;
    ensure_owned_directory(&plans).map_err(|_|E::Denied)?;
    let plan_name=Path::new(selection.id.as_str());
    let dir=open_dir_at(plans.as_fd(),plan_name).map_err(io_error)?;
    ensure_owned_directory(&dir).map_err(|_|E::Denied)?;
    let versions=reader.snapshots_at(&dir,limits.max_entries)?;
    let latest=versions.last().copied().ok_or(E::Missing)?;
    if latest>selection.revision.value() { return Err(E::Stale); }
    let checkpoint_plan=checkpoint(&mut reader,&dir,latest)?;
    // Establish exact tenant from the sealed checkpoint before reading
    // selected WAL. A generic active-plan check is not sufficient.
    if !exact_owner(&checkpoint_plan,selection) { return Err(E::Denied); }
    let checkpoint_digest=plan_snapshot_digest(&checkpoint_plan).ok_or(E::Inconsistent)?;
    let bytes=reader.read_at(&dir,"history.jsonl")?;
    let wal_digest=ContentDigest::of(&bytes);
    strict_frames(&mut reader,&bytes,limits.max_events)?;
    reader.check()?;
    let wal=file_wal::read_guarded(Cursor::new(&bytes),selection.id,RevisionId::new(0),
        ||reader.check().is_ok()).map_err(|error|match error {
            crate::PlanError::Io(io) if io.kind()==std::io::ErrorKind::Interrupted=>E::Denied,
            _=>E::Inconsistent,
        })?;
    reader.check()?;
    if wal.torn_tail { return Err(E::UncommittedTail); }
    if wal.last_revision!=selection.revision || wal.valid_len!=bytes.len() as u64 { return Err(E::Stale); }
    if !wal.committed_revisions.contains(&checkpoint_plan.revision) || wal.events.len()>usize::from(limits.max_events) {
        return Err(E::Inconsistent);
    }
    let mut plan=wal.bootstrap.ok_or(E::Unsealed)?;
    if !exact_owner(&plan,selection) { return Err(E::Denied); }
    config.validate_plan(&plan).map_err(|_|E::Inconsistent)?;
    let mut current=PlanHistoryBand::default();
    let mut prior=PlanHistoryBand::default();
    let mut epochs=0_u16;
    let mut inherited=BTreeSet::new();
    let mut checkpoint_seen=false;
    for event in &wal.events {
        reader.check()?;
        if event.revision.value()==1 {
            file_wal::validate_create(&plan,event,selection.id,1).map_err(|_|E::Inconsistent)?;
        } else {
            if matches!(&event.action,PlanAction::BindGoal{..}|PlanAction::Supersede{..}) {
                fold_band(&mut prior,&current)?;
                current=PlanHistoryBand::default();
                add(&mut epochs,1)?;
                inherited=plan.nodes.iter().map(|node|node.id.clone()).collect();
            }
            config.validate_action(&event.action,plan.nodes.len()).map_err(|_|E::Budget)?;
            validate_with(&plan,&event.action,config,event.applied_at).map_err(|_|E::Inconsistent)?;
            let previous:BTreeMap<_,_>=plan.nodes.iter().map(|node|(node.id.clone(),node.status)).collect();
            apply_mutation(&mut plan,&event.action,&event.actor,event.applied_at);
            plan.revision=event.revision;
            plan.updated_at=event.applied_at;
            config.validate_plan(&plan).map_err(|_|E::Budget)?;
            for node in &plan.nodes {
                match previous.get(&node.id) {
                    None=>add(&mut current.introduced_nodes,1)?,
                    Some(before) if *before!=node.status=>add(&mut current.status_changes[status(*before)*7+status(node.status)],1)?,
                    _=>{},
                }
            }
        }
        add(&mut current.rows,1)?;
        add(&mut current.recorded_actions[action(&event.action)],1)?;
        if event.revision.value()==latest {
            if plan_snapshot_digest(&plan)!=Some(checkpoint_digest) { return Err(E::Inconsistent); }
            checkpoint_seen=true;
        }
    }
    let snapshot=plan_snapshot_digest(&plan).ok_or(E::Inconsistent)?;
    if !checkpoint_seen || plan.revision!=selection.revision || !exact_owner(&plan,selection)
        || expected.is_some_and(|(pin,_)|pin!=snapshot) {
        return Err(E::Stale);
    }
    let mut features=PlanHistoryFeatures {
        current_epoch:current,prior_epochs:prior,prior_epoch_count:epochs,
        committed_transactions:u16::try_from(wal.committed_revisions.len()).map_err(|_|E::Budget)?,
        recorded_progress_receipts:u16::try_from(wal.receipts.len()).map_err(|_|E::Budget)?,
        approval_confirmed:meta.approval==PlanApproval::Confirmed,
        current_statuses:[0;7],inherited_nodes:0,introduced_current_nodes:0,current_dependencies:0,
        current_evidence_references:0,bound_goal_present:plan.goal_id.is_some(),
    };
    for node in &plan.nodes {
        reader.check()?;
        add(&mut features.current_statuses[status(node.status)],1)?;
        if inherited.contains(&node.id) { add(&mut features.inherited_nodes,1)?; }
        else { add(&mut features.introduced_current_nodes,1)?; }
        add(&mut features.current_dependencies,node.dependencies.len())?;
        add(&mut features.current_evidence_references,node.evidence.len())?;
    }
    if reader.snapshots_at(&dir,limits.max_entries)?!=versions
        || plan_snapshot_digest(&checkpoint(&mut reader,&dir,latest)?)!=Some(checkpoint_digest)
        || ContentDigest::of(&reader.read_at(&dir,"history.jsonl")?)!=wal_digest
        || ContentDigest::of(&reader.read(PLAN_INDEX_FILE)?)!=index_digest
        || !same_file_at(root.as_fd(),lock_name,&file).map_err(io_error)?
        || !same_file_at(root.as_fd(),Path::new("plans"),&plans).map_err(io_error)?
        || !same_file_at(plans.as_fd(),plan_name,&dir).map_err(io_error)? {
        return Err(E::Stale);
    }
    reader.check()?;
    // Only the selected WAL and current plan, not the entire multi-tenant
    // catalog digest, contribute to the host-only source commitment.
    let commitment=ContentDigest::of_domain_stream("harw.plan.history-density/v1",|writer|
        serde_json::to_writer(writer,&(snapshot,wal_digest,checkpoint_digest,meta)))
        .map_err(|_|E::Inconsistent)?;
    reader.check()?;
    Ok(PlanCurrentSource {plan,meta,observation:PlanHistoryObservation {source_commitment:commitment,features}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FilePlanStore,PlanStore,testing::base_node};
    use std::io::Write;
    const LIMITS:PlanHistoryLimits=PlanHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
    fn select<'a>(plan:&'a Plan)->PlanHistorySelection<'a> {
        PlanHistorySelection {id:&plan.id,tenant:plan.tenant.as_ref(),revision:plan.revision,
            snapshot:plan_snapshot_digest(plan).unwrap_or(ContentDigest::of(b"invalid")),meta:PlanMeta::default()}
    }
    #[test]
    fn original_plan_store_projection_keeps_exact_owner_and_mount()
        ->Result<(),Box<dyn std::error::Error>> {
        use crate::tenant_scope::ScopedPlanStore;
        let temp=tempfile::tempdir()?;
        let path=temp.path().join("original");
        let mut config=PlanToolConfig::enabled_defaults();config.persist=true;
        let store=FilePlanStore::with_config(&path,config.clone())?;
        let a=TenantId::from_str("fixture-a");
        let b=TenantId::from_str("fixture-b");
        store.create_for_tenant(PlanId::new("one"),"synthetic".into(),Some(a.clone()),"human:fixture")?;
        let plan=store.current()?;
        let selection=PlanHistorySelection {meta:store.plan_meta(&plan.id)?,..select(&plan)};
        let own=ScopedPlanStore::new(&store,Some(a));
        let foreign=ScopedPlanStore::new(&store,Some(b));
        let erased:&dyn PlanStore=&own;
        assert!(erased.observe_local_history(selection,LIMITS,&mut ||true).is_ok());
        assert_eq!(foreign.observe_local_history(selection,LIMITS,&mut ||panic!("foreign scope read")).err(),Some(E::Denied));
        let nested=ScopedPlanStore::new(&foreign,None);
        assert_eq!(nested.observe_local_history(selection,LIMITS,&mut ||true).err(),Some(E::Denied));
        let empty=crate::InMemoryPlanStore::new();
        assert_eq!(empty.observe_local_history(selection,LIMITS,&mut ||true).err(),Some(E::Unavailable));
        assert_eq!(erased.observe_local_history(selection,LIMITS,&mut ||false).err(),Some(E::Denied));
        std::fs::rename(&path,temp.path().join("retired"))?;
        let replacement=FilePlanStore::with_config(&path,config)?;
        replacement.create_for_tenant(PlanId::new("one"),"synthetic".into(),plan.tenant.clone(),"human:fixture")?;
        assert_eq!(erased.observe_local_history(selection,LIMITS,&mut ||true).err(),Some(E::Stale));
        Ok(())
    }

    #[test]
    fn actual_wal_current_and_prior_epochs_are_separate()->Result<(),Box<dyn std::error::Error>> {
        let temp=tempfile::tempdir()?;
        let root=File::from(harw_fsutil::open_dir_nofollow(temp.path())?);
        let mut config=PlanToolConfig::enabled_defaults();config.persist=true;
        let store=FilePlanStore::with_config(temp.path(),config.clone())?;
        let tenant=TenantId::from_str("fixture-a");
        let first=store.create_for_tenant(PlanId::new("first"),"PRIVATE_PLAN".into(),Some(tenant.clone()),"human:fixture")?;
        store.apply(PlanAction::AddNode{node:base_node("old")},"human:fixture")?;
        store.apply(PlanAction::BindGoal{goal_id:"goal-1".into()},"human:fixture")?;
        store.apply(PlanAction::AddNode{node:base_node("new")},"human:fixture")?;
        store.apply(PlanAction::Inspect,"human:fixture")?;
        let plan=store.current()?;
        let selected=observe_plan_history(&root,select(&plan),&config,LIMITS,||true).map_err(|why|format!("{why:?}"))?;
        // A complete read determines the actual gate count for this source.
        // Withdrawal at any gate returns no observation, including the
        // framed parser's new inner checks. No file mutation or repair.
        let mut gates=0usize;
        let repeated=observe_plan_history(&root,select(&plan),&config,LIMITS,||{
            gates+=1;
            true
        }).map_err(|why|format!("{why:?}"))?;
        assert_eq!(repeated.source_commitment(),selected.source_commitment());
        for stop in 1..=gates {
            let mut observed=0usize;
            assert_eq!(observe_plan_history(&root,select(&plan),&config,LIMITS,||{
                observed+=1;
                observed<stop
            }).err(),Some(E::Denied),"withdraw at gate {stop}");
            assert_eq!(observed,stop);
        }
        let f=selected.features();
        assert_eq!(f.prior_epoch_count,1);
        assert_eq!(f.prior_epochs.rows,2);
        assert_eq!(f.current_epoch.rows,3);
        assert_eq!(f.prior_epochs.recorded_actions[0],1);
        assert_eq!(f.current_epoch.recorded_actions[11],1);
        assert_eq!(f.inherited_nodes,1);
        assert_eq!(f.introduced_current_nodes,1);
        assert_eq!(f.current_statuses[0],2);
        assert_eq!(f.committed_transactions,5);

        let alien=PlanHistorySelection {tenant:None,..select(&plan)};
        assert_eq!(observe_plan_history(&root,alien,&config,LIMITS,||true).err(),Some(E::Denied));
        let bad=PlanHistorySelection {revision:RevisionId::new(1),..select(&plan)};
        assert_eq!(observe_plan_history(&root,bad,&config,LIMITS,||true).err(),Some(E::Stale));
        assert_eq!(observe_plan_history(&root,select(&plan),&config,PlanHistoryLimits {max_events:2,..LIMITS},||true).err(),Some(E::Budget));

        let path=temp.path().join("plans/first/history.jsonl");
        let bytes=std::fs::read(&path)?;
        let mut file=std::fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"unterminated")?;file.sync_all()?;
        assert_eq!(observe_plan_history(&root,select(&plan),&config,LIMITS,||true).err(),Some(E::UncommittedTail));
        std::fs::write(&path,&bytes)?;
        // A legacy unframed row is historically readable by the store,
        // but not checksum-backed for the optional model projection.
        let mut legacy=serde_json::to_vec(&first)?;legacy.push(b'\n');
        std::fs::write(&path,legacy)?;
        assert_eq!(observe_plan_history(&root,select(&plan),&config,LIMITS,||true).err(),Some(E::Unsealed));
        std::fs::write(&path,&bytes)?;
        store.create_for_tenant(PlanId::new("second"),"FOREIGN_PRIVATE".into(),
            Some(TenantId::from_str("fixture-b")),"human:fixture")?;
        assert_eq!(observe_plan_history(&root,select(&plan),&config,LIMITS,||true).err(),Some(E::Stale));
        assert!(!selected.source_commitment().as_bytes().iter().all(|b|*b==0));
        Ok(())
    }
}
