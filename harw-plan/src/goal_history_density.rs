//! Host-only source projection of the durable current Goal cohort. The
//! file-store journal is not itself a commit log: an append can survive a
//! failed snapshot publication. Only the exact sealed predecessor chain
//! and transition replay may contribute. Prior Set cohorts never enter
//! the projection, even if a later Set reuses the same GoalId.
//!
//! The caller owns an independently admitted, pinned directory and live
//! local-source gate. The anonymous projection never returns source text,
//! identifiers, timestamps, paths or permissions. A separate host-only
//! current-source wrapper may retain the validated Goal object; neither
//! path discovers or authenticates a caller.
//! Seals are unkeyed integrity checks, not signatures or evidence of
//! goal achievement. Recorded action categories are journal observations,
//! not cryptographic proof of an actor or a unique cause of a state change.

use crate::file_store::{RootLock,seal};
use crate::goal::{Goal,GoalAction,GoalEvent,GoalId,GoalStatus,apply_goal_action,validate_goal_action};
use harw_fsutil::{OpenMode,ensure_owned_directory,open_beneath,same_file_at};
use harw_types::{ContentDigest,TenantId};
use serde::Deserialize;
use std::{collections::{BTreeMap,BTreeSet},fs::File,os::fd::AsFd,path::Path};

pub use crate::history_source::{HistoryLimits as GoalHistoryLimits,HistoryRefusal as GoalHistoryRefusal};
/// Exact independently selected current cohort. None is the literal
/// unscoped owner, never a wildcard for all tenants.
#[derive(Clone,Copy)]
pub struct GoalHistorySelection<'a> {
    pub id:&'a GoalId,
    pub tenant:Option<&'a TenantId>,
    pub revision:u64,
    pub snapshot:ContentDigest,
}

/// Exact selection from a live job's admitted scope and revision. No
/// caller-supplied snapshot or catalog metadata is accepted on this path.
#[derive(Clone,Copy)]
pub struct GoalCurrentSelection<'a> {
    pub id:&'a GoalId,
    pub tenant:Option<&'a TenantId>,
    pub revision:u64,
}

/// Host-only current object returned by the same validated history read.
/// Not serializable, not a model input and not authorization to mutate.
pub struct GoalCurrentSource {
    goal:Goal,
    observation:GoalHistoryObservation,
}
impl GoalCurrentSource {
    pub fn goal(&self)->&Goal {&self.goal}
    pub fn observation(&self)->&GoalHistoryObservation {&self.observation}
}

pub fn goal_snapshot_digest(goal:&Goal)->Option<ContentDigest> {
    serde_json::to_vec(goal).ok().map(|bytes|ContentDigest::of(&bytes))
}

/// Anonymous numerical observations for only the most recent committed Set
/// cohort. Diagonal status cells are same-status committed events. A gap
/// is an absent revision number between two chain-linked commits; it does
/// not identify an error, a skipped task or its actor.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct GoalHistoryFeatures {
    pub committed_rows:u16,
    pub skipped_revision_slots:u16,
    /// A subset of skipped slots with a retained uncommitted journal row.
    /// No action, actor or text from those rows is decoded.
    pub skipped_with_journal_record:u16,
    /// Set, Refine, AddCriterion, AddInvariant, AttachEvidence, BindPlan,
    /// SetStatus, Condense, Inspect. Observational categories only.
    pub recorded_actions:[u16;9],
    /// Draft, Active, Blocked, Achieved, Abandoned, Superseded, row-major.
    pub status_edges:[u16;36],
    pub current_status:u8,
    /// Criteria, invariants, constraints, open questions, evidence,
    /// non-goals, bound-plan ID present, bound-plan revision present. Counts are not verification verdicts.
    pub current_counts:[u16;8],
}

pub struct GoalHistoryObservation {
    source_commitment:ContentDigest,
    features:GoalHistoryFeatures,
}
impl GoalHistoryObservation {
    /// Host-only exact selected cohort commitment, not a model feature.
    pub fn source_commitment(&self)->ContentDigest { self.source_commitment }
    pub fn features(&self)->&GoalHistoryFeatures { &self.features }
}

use crate::history_source::{Reader,R,private,io_error};
use GoalHistoryRefusal as E;

struct Frame {
    goal:Goal,
    seal:seal::SnapshotSeal,
    raw:ContentDigest,
}
fn read_seal(reader:&mut Reader<'_>,revision:u64)->R<seal::SnapshotSeal> {
    let bytes=reader.read(&format!("rev-{revision}.seal")).map_err(|e|
        if e==E::Missing { E::Unsealed } else { e })?;
    let frame:seal::SnapshotSeal=serde_json::from_slice(&bytes).map_err(|_|E::Inconsistent)?;
    if frame.version!=seal::SEAL_VERSION || frame.revision!=revision
        || frame.chain!=seal::chain_value(frame.prev_chain.as_deref(),revision,&frame.digest) {
        return Err(E::Inconsistent);
    }
    match (frame.prev_revision,frame.prev_chain.as_deref()) {
        (None,None)=>{},
        (Some(previous),Some(_)) if previous>0 && previous<revision=>{},
        _=>return Err(E::Inconsistent),
    }
    Ok(frame)
}
fn frame(reader:&mut Reader<'_>,revision:u64)->R<Frame> {
    let bytes=reader.read(&format!("rev-{revision}.json"))?;
    let seal=read_seal(reader,revision)?;
    let raw=ContentDigest::of(&bytes);
    if raw.to_string()!=seal.digest { return Err(E::Inconsistent); }
    let goal:Goal=serde_json::from_slice(&bytes).map_err(|_|E::Inconsistent)?;
    if goal.revision!=revision { return Err(E::Inconsistent); }
    Ok(Frame {goal,seal,raw})
}
fn admitted(goal:&Goal,selection:GoalCurrentSelection<'_>)->bool {
    &goal.id==selection.id && goal.tenant.as_ref()==selection.tenant
}
fn status(status:GoalStatus)->usize {
    match status {GoalStatus::Draft=>0,GoalStatus::Active=>1,GoalStatus::Blocked=>2,
        GoalStatus::Achieved=>3,GoalStatus::Abandoned=>4,GoalStatus::Superseded=>5}
}
fn action(action:&GoalAction)->usize {
    match action {GoalAction::Set{..}=>0,GoalAction::Refine{..}=>1,GoalAction::AddCriterion{..}=>2,
        GoalAction::AddInvariant{..}=>3,GoalAction::AttachEvidence{..}=>4,GoalAction::BindPlan{..}=>5,
        GoalAction::SetStatus{..}=>6,GoalAction::Condense{..}=>7,GoalAction::Inspect=>8}
}
fn bump(count:&mut u16)->R<()> {
    *count=count.checked_add(1).ok_or(E::Budget)?;
    Ok(())
}
fn exact_replay(previous:Option<&Goal>,event:&GoalEvent,current:&Goal)->R<()> {
    validate_goal_action(previous,&event.action,&event.actor).map_err(|_|E::Inconsistent)?;
    let mut reconstructed=match &event.action {
        GoalAction::Set{goal}=>{
            // At the cohort boundary the previous tenant's snapshot is
            // deliberately not decoded. Creation time may be inherited;
            // it is not an output feature or journal attribution claim.
            let mut goal=goal.clone();
            goal.created_at=current.created_at;
            goal
        }
        action=>{
            let mut goal=previous.ok_or(E::Inconsistent)?.clone();
            apply_goal_action(&mut goal,action,event.applied_at);
            goal
        }
    };
    reconstructed.revision=event.revision;
    reconstructed.updated_at=event.applied_at;
    if goal_snapshot_digest(&reconstructed).ok_or(E::Inconsistent)?!=goal_snapshot_digest(current).ok_or(E::Inconsistent)? {
        return Err(E::Inconsistent);
    }
    Ok(())
}
#[derive(Deserialize)]
struct RevisionOnly {revision:u64}
fn journal<'a>(reader:&mut Reader<'_>,bytes:&'a [u8],limit:u16)->R<BTreeMap<u64,&'a [u8]>> {
    if !bytes.ends_with(b"\n") { return Err(E::Inconsistent); }
    let mut rows=BTreeMap::new();
    let mut previous=0;
    for line in bytes[..bytes.len()-1].split(|byte|*byte==b'\n') {
        reader.check()?;
        if rows.len()>=usize::from(limit) { return Err(E::Budget); }
        // Never deserialize a foreign or uncommitted event's content.
        let row:RevisionOnly=serde_json::from_slice(line).map_err(|_|E::Inconsistent)?;
        if row.revision<=previous { return Err(E::Inconsistent); }
        previous=row.revision;
        rows.insert(row.revision,line);
    }
    Ok(rows)
}

/// Read an independently pinned local store under its existing shared
/// lock. The descriptor must come from the original trusted owner; this
/// function is deliberately not a path-taking tool or model operation.
/// No new recovery, permission, storage, training or completion is implied.
pub fn observe_goal_history(root:&File,selection:GoalHistorySelection<'_>,limits:GoalHistoryLimits,
    live:impl FnMut()->bool)->R<GoalHistoryObservation> {
    if !limits.valid(){return Err(E::Denied);}
    let budget=harw_fsutil::bounded_source::SourceReadBudget::new(u64::from(limits.max_bytes)).ok_or(E::Budget)?;
    observe_goal_history_with_budget(root,selection,limits,&budget,live)
}

pub(crate) fn observe_goal_history_with_budget(root:&File,selection:GoalHistorySelection<'_>,limits:GoalHistoryLimits,
    budget:&harw_fsutil::bounded_source::SourceReadBudget,live:impl FnMut()->bool)->R<GoalHistoryObservation> {
    let exact=GoalCurrentSelection{id:selection.id,tenant:selection.tenant,revision:selection.revision};
    let result=observe_goal_history_inner(root,exact,limits,Some(selection.snapshot),budget,live).map(|source|source.observation);
    if result.is_err(){budget.retire();}
    result
}

pub(crate) fn observe_goal_current_with_budget(root:&File,selection:GoalCurrentSelection<'_>,
    limits:GoalHistoryLimits,budget:&harw_fsutil::bounded_source::SourceReadBudget,live:impl FnMut()->bool)->R<GoalCurrentSource> {
    let result=observe_goal_history_inner(root,selection,limits,None,budget,live);
    if result.is_err(){budget.retire();}
    result
}

fn observe_goal_history_inner(root:&File,selection:GoalCurrentSelection<'_>,limits:GoalHistoryLimits,
    expected:Option<ContentDigest>,budget:&harw_fsutil::bounded_source::SourceReadBudget,mut live:impl FnMut()->bool)->R<GoalCurrentSource> {
    if !limits.valid() || selection.revision==0 || expected.is_some_and(|pin|pin.as_bytes()==&[0;32]) {
        return Err(E::Denied);
    }
    if !live() { return Err(E::Denied); }
    budget.check(&mut live).map_err(|_|E::Denied)?;
    ensure_owned_directory(root).map_err(|_|E::Denied)?;
    let lock_name=Path::new(".goal-store.lock");
    let file=open_beneath(root.as_fd(),lock_name,OpenMode::read_only()).map_err(io_error)?;
    private(&file)?;
    let _lock=RootLock::observe_file(file.try_clone().map_err(io_error)?).map_err(|error|
        if matches!(error,crate::PlanError::StoreContended) { E::Busy } else { E::Unavailable })?;
    if !same_file_at(root.as_fd(),lock_name,&file).map_err(io_error)? { return Err(E::Stale); }
    let mut reader=Reader {root,remaining:u64::from(limits.max_bytes),budget,live:&mut live};
    let versions=reader.snapshots(limits.max_entries)?;
    if versions.is_empty() { return Err(E::Missing); }
    if versions.last().copied()!=Some(selection.revision) { return Err(E::Stale); }
    let current=frame(&mut reader,selection.revision)?;
    if !admitted(&current.goal,selection) { return Err(E::Denied); }
    let snapshot=goal_snapshot_digest(&current.goal).ok_or(E::Inconsistent)?;
    if expected.is_some_and(|pin|pin!=snapshot) { return Err(E::Stale); }
    let latest_raw=current.raw;
    let latest_chain=current.seal.chain.clone();
    let mut counts=[0_u16;8];
    for (out,value) in counts.iter_mut().zip([current.goal.acceptance_criteria.len(),current.goal.invariants.len(),
        current.goal.constraints.len(),current.goal.open_questions.len(),current.goal.evidence.len(),
        current.goal.non_goals.len(),usize::from(current.goal.plan_id.is_some()),usize::from(current.goal.plan_revision.is_some())]) {
        *out=u16::try_from(value).map_err(|_|E::Budget)?;
    }
    let mut features=GoalHistoryFeatures {committed_rows:0,skipped_revision_slots:0,
        skipped_with_journal_record:0,recorded_actions:[0;9],status_edges:[0;36],
        current_status:status(current.goal.status) as u8,current_counts:counts};
    let bytes=reader.read("history.jsonl")?;
    let journal_digest=ContentDigest::of(&bytes);
    let rows=journal(&mut reader,&bytes,limits.max_events)?;
    if rows.last_key_value().is_some_and(|(r,_)|*r>selection.revision) {
        return Err(E::UncommittedTail);
    }
    let mut current=current;
    let mut commitments=Vec::new();
    let mut visited=BTreeSet::new();
    loop {
        reader.check()?;
        let revision=current.goal.revision;
        if !admitted(&current.goal,selection) || !visited.insert(revision) { return Err(E::Denied); }
        let line=rows.get(&revision).ok_or(E::Inconsistent)?;
        let event:GoalEvent=serde_json::from_slice(line).map_err(|_|E::Inconsistent)?;
        if event.revision!=revision || event.applied_at!=current.goal.updated_at { return Err(E::Inconsistent); }
        bump(&mut features.committed_rows)?;
        bump(&mut features.recorded_actions[action(&event.action)])?;
        commitments.push((revision,current.raw,ContentDigest::of(line)));
        if matches!(&event.action,GoalAction::Set{..}) {
            exact_replay(None,&event,&current.goal)?;
            // Verify predecessor seal only, without decoding another cohort.
            if let Some(previous)=current.seal.prev_revision {
                let prior=read_seal(&mut reader,previous)?;
                if current.seal.prev_chain.as_deref()!=Some(prior.chain.as_str()) { return Err(E::Inconsistent); }
            }
            break;
        }
        let prior_revision=current.seal.prev_revision.ok_or(E::Unsealed)?;
        if versions.range((std::ops::Bound::Excluded(prior_revision),std::ops::Bound::Excluded(revision))).next().is_some() {
            return Err(E::Inconsistent);
        }
        let gap=revision-prior_revision-1;
        features.skipped_revision_slots=features.skipped_revision_slots.checked_add(u16::try_from(gap).map_err(|_|E::Budget)?)
            .ok_or(E::Budget)?;
        if features.skipped_revision_slots>limits.max_events { return Err(E::Budget); }
        let retained=rows.range((std::ops::Bound::Excluded(prior_revision),std::ops::Bound::Excluded(revision))).count();
        features.skipped_with_journal_record=features.skipped_with_journal_record
            .checked_add(u16::try_from(retained).map_err(|_|E::Budget)?).ok_or(E::Budget)?;
        let prior=frame(&mut reader,prior_revision)?;
        if !admitted(&prior.goal,selection) { return Err(E::Denied); }
        if current.seal.prev_chain.as_deref()!=Some(prior.seal.chain.as_str()) { return Err(E::Inconsistent); }
        exact_replay(Some(&prior.goal),&event,&current.goal)?;
        bump(&mut features.status_edges[status(prior.goal.status)*6+status(current.goal.status)])?;
        current=prior;
    }
    // Same cooperative store lock, exact selected latest and journal
    // readback. This is not a guarantee against a malicious store writer
    // with arbitrary ability to replace all files and forge unkeyed seals.
    let latest=frame(&mut reader,selection.revision)?;
    if latest.raw!=latest_raw || latest.seal.chain!=latest_chain
        || reader.snapshots(limits.max_entries)?!=versions
        || ContentDigest::of(&reader.read("history.jsonl")?)!=journal_digest
        || !same_file_at(root.as_fd(),lock_name,&file).map_err(io_error)? {
        return Err(E::Stale);
    }
    reader.check()?;
    let commitment=ContentDigest::of_domain_stream("harw.goal.history-density/v1",|writer|
        serde_json::to_writer(writer,&(snapshot,commitments,features.skipped_revision_slots,features.skipped_with_journal_record))).map_err(|_|E::Inconsistent)?;
    reader.check()?;
    Ok(GoalCurrentSource {goal:latest.goal,observation:GoalHistoryObservation {source_commitment:commitment,features}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileGoalStore,GoalStore,goal::GoalPatch};
    use std::{io::Write,os::unix::fs::PermissionsExt};

    const LIMITS:GoalHistoryLimits=GoalHistoryLimits {max_events:32,max_entries:128,max_bytes:2*1024*1024};
    fn source<'a>(goal:&'a Goal)->GoalHistorySelection<'a> {
        GoalHistorySelection {id:&goal.id,tenant:goal.tenant.as_ref(),revision:goal.revision,
            snapshot:goal_snapshot_digest(goal).unwrap_or(ContentDigest::of(b"invalid"))}
    }
    fn observe(root:&File,goal:&Goal)->R<GoalHistoryObservation> {
        observe_goal_history(root,source(goal),LIMITS,||true)
    }
    fn root(path:&Path)->std::io::Result<File> {
        Ok(File::from(harw_fsutil::open_dir_nofollow(path)?))
    }

    #[test]
    fn original_goal_store_projection_does_not_follow_replaced_root_or_foreign_scope()
        ->Result<(),Box<dyn std::error::Error>> {
        use crate::tenant_scope::ScopedGoalStore;
        let temp=tempfile::tempdir()?;
        let path=temp.path().join("original");
        let store=FileGoalStore::new(&path)?;
        let a=TenantId::from_str("fixture-a");
        let b=TenantId::from_str("fixture-b");
        store.apply(GoalAction::Set{goal:Goal::draft(GoalId::new("one"),"synthetic".into(),Some(a.clone()))},"human:fixture")?;
        let goal=store.current()?;
        let own=ScopedGoalStore::new(&store,Some(a));
        let foreign=ScopedGoalStore::new(&store,Some(b));
        let erased:&dyn GoalStore=&own;
        assert!(erased.observe_local_history(source(&goal),LIMITS,&mut ||true).is_ok());
        assert_eq!(foreign.observe_local_history(source(&goal),LIMITS,&mut ||panic!("foreign scope read")).err(),Some(E::Denied));
        let nested=ScopedGoalStore::new(&foreign,None);
        assert_eq!(nested.observe_local_history(source(&goal),LIMITS,&mut ||true).err(),Some(E::Denied));
        let empty=crate::InMemoryGoalStore::new();
        assert_eq!(empty.observe_local_history(source(&goal),LIMITS,&mut ||true).err(),Some(E::Unavailable));
        assert_eq!(erased.observe_local_history(source(&goal),LIMITS,&mut ||false).err(),Some(E::Denied));
        // Even a byte-identical copied source is not the original directory.
        let retired=temp.path().join("retired");
        std::fs::rename(&path,&retired)?;
        std::fs::create_dir(&path)?;
        for entry in std::fs::read_dir(&retired)? {
            let entry=entry?;
            std::fs::copy(entry.path(),path.join(entry.file_name()))?;
        }
        assert_eq!(erased.observe_local_history(source(&goal),LIMITS,&mut ||true).err(),Some(E::Stale));
        Ok(())
    }

    #[test]
    fn actual_goal_events_prior_set_and_uncommitted_tail()->Result<(),Box<dyn std::error::Error>> {
        let temp=tempfile::tempdir()?;
        let root=root(temp.path())?;
        let store=FileGoalStore::new(temp.path())?;
        let a=TenantId::from_str("fixture-a");
        let b=TenantId::from_str("fixture-b");
        store.apply(GoalAction::Set{goal:Goal::draft(GoalId::new("old"),"OLD_PRIVATE".into(),Some(a))},"human:fixture")?;
        store.apply(GoalAction::Inspect,"human:fixture")?;
        let old=store.current()?;
        store.apply(GoalAction::Set{goal:Goal::draft(GoalId::new("new"),"NEW_PRIVATE".into(),Some(b))},"human:fixture")?;
        store.apply(GoalAction::Refine{patch:GoalPatch {statement:Some("REVISED_PRIVATE".into()),..GoalPatch::default()}},"human:fixture")?;
        let current=store.current()?;
        let selected=observe(&root,&current).map_err(|why|format!("{why:?}"))?;
        assert_eq!(selected.features().committed_rows,2);
        assert_eq!(selected.features().recorded_actions,[1,1,0,0,0,0,0,0,0]);
        assert_eq!(selected.features().status_edges[0],1);
        assert_eq!(selected.features().skipped_revision_slots,0);
        assert_eq!(observe(&root,&old).err(),Some(E::Stale));
        let foreign=GoalHistorySelection {tenant:None,..source(&current)};
        assert_eq!(observe_goal_history(&root,foreign,LIMITS,||true).err(),Some(E::Denied));

        // Actual append-without-snapshot crash shape (no fabricated commit).
        let missing=GoalEvent {revision:current.revision+1,action:GoalAction::Inspect,
            actor:"human:fixture".into(),applied_at:current.updated_at};
        let journal=temp.path().join("history.jsonl");
        let mut f=std::fs::OpenOptions::new().append(true).open(&journal)?;
        writeln!(f,"{}",serde_json::to_string(&missing)?)?;
        f.sync_all()?;
        assert_eq!(observe(&root,&current).err(),Some(E::UncommittedTail));
        // A later actual commit reserves a fresh revision and links the
        // previous sealed snapshot, not the failed append. Gap is distinct.
        let committed=store.apply(GoalAction::Inspect,"human:fixture")?;
        assert_eq!(committed.revision,missing.revision+1);
        let fresh=store.current()?;
        let observed=observe(&root,&fresh).map_err(|why|format!("{why:?}"))?;
        assert_eq!(observed.features().committed_rows,3);
        assert_eq!(observed.features().recorded_actions[8],1);
        assert_eq!(observed.features().skipped_revision_slots,1);
        assert_eq!(observed.features().skipped_with_journal_record,1);
        assert_ne!(observed.source_commitment(),selected.source_commitment());
        assert_eq!(observe_goal_history(&root,source(&fresh),GoalHistoryLimits {max_bytes:4,..LIMITS},||true).err(),Some(E::Budget));
        assert_eq!(observe_goal_history(&root,source(&fresh),LIMITS,||false).err(),Some(E::Denied));
        Ok(())
    }

    #[test]
    fn sealed_source_rejects_journal_mismatch_and_insecure_modes()->Result<(),Box<dyn std::error::Error>> {
        let temp=tempfile::tempdir()?;
        let root=root(temp.path())?;
        let store=FileGoalStore::new(temp.path())?;
        store.apply(GoalAction::Set {goal:Goal::draft(GoalId::new("fixture"),"PRIVATE".into(),None)},"human:fixture")?;
        store.apply(GoalAction::Refine{patch:GoalPatch {statement:Some("REVISED".into()),..GoalPatch::default()}},"human:fixture")?;
        let goal=store.current()?;
        assert!(observe(&root,&goal).is_ok());
        let snapshot=temp.path().join(format!("rev-{}.json",goal.revision));
        std::fs::set_permissions(&snapshot,std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(observe(&root,&goal).err(),Some(E::Denied));
        std::fs::set_permissions(&snapshot,std::fs::Permissions::from_mode(0o600))?;

        let journal=temp.path().join("history.jsonl");
        let bytes=std::fs::read_to_string(&journal)?;
        std::fs::write(&journal,bytes.replace("REVISED","WRONG"))?;
        assert_eq!(observe(&root,&goal).err(),Some(E::Inconsistent));
        std::fs::write(&journal,bytes)?;
        let seal=snapshot.with_extension("seal");
        std::fs::remove_file(seal)?;
        assert_eq!(observe(&root,&goal).err(),Some(E::Unsealed));
        Ok(())
    }
}
