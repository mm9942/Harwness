//! Host-only source projection of the durable current Goal cohort. The
//! file-store journal is not itself a commit log: an append can survive a
//! failed snapshot publication. Only the exact sealed predecessor chain
//! and transition replay may contribute. Prior Set cohorts never enter
//! the projection, even if a later Set reuses the same GoalId.
//!
//! The caller owns an independently admitted, pinned directory and live
//! local-source gate. This module neither discovers/authenticates a caller
//! nor returns source text, identifiers, timestamps, paths or permissions.
//! Seals are unkeyed integrity checks, not signatures or evidence of
//! goal achievement. Recorded action categories are journal observations,
//! not cryptographic proof of an actor or a unique cause of a state change.

use crate::file_store::{RootLock,seal};
use crate::goal::{Goal,GoalAction,GoalEvent,GoalId,GoalStatus,apply_goal_action,validate_goal_action};
use harw_fsutil::{OpenMode,EntryType,ensure_owned_directory,ensure_private_regular,entry_type_at,open_beneath,same_file_at};
use harw_types::{ContentDigest,TenantId};
use serde::Deserialize;
use std::{collections::{BTreeMap,BTreeSet},fs::File,io::Read,os::{fd::AsFd,unix::fs::MetadataExt},path::Path};

const MAX_EVENTS:u16=512;
const MAX_ENTRIES:u16=2048;
const MAX_BYTES:u32=64*1024*1024;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct GoalHistoryLimits {
    pub max_events:u16,
    pub max_entries:u16,
    /// Total bytes read, including explicit final readback.
    pub max_bytes:u32,
}
impl GoalHistoryLimits {
    pub const fn valid(self)->bool {
        self.max_events>0 && self.max_events<=MAX_EVENTS && self.max_entries>0
            && self.max_entries<=MAX_ENTRIES && self.max_bytes>0 && self.max_bytes<=MAX_BYTES
    }
}

/// Exact independently selected current cohort. None is the literal
/// unscoped owner, never a wildcard for all tenants.
#[derive(Clone,Copy)]
pub struct GoalHistorySelection<'a> {
    pub id:&'a GoalId,
    pub tenant:Option<&'a TenantId>,
    pub revision:u64,
    pub snapshot:ContentDigest,
}

pub fn goal_snapshot_digest(goal:&Goal)->Option<ContentDigest> {
    serde_json::to_vec(goal).ok().map(|bytes|ContentDigest::of(&bytes))
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum GoalHistoryRefusal {
    Denied, Busy, Stale, Missing, Unsealed, UncommittedTail, Inconsistent, Budget, Unavailable,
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

type R<T>=Result<T,GoalHistoryRefusal>;
use GoalHistoryRefusal as E;

struct Reader<'a> {
    root:&'a File,
    remaining:u64,
    live:&'a mut dyn FnMut()->bool,
}
fn io_error(error:std::io::Error)->E {
    match error.kind() {
        std::io::ErrorKind::NotFound=>E::Missing,
        std::io::ErrorKind::PermissionDenied=>E::Denied,
        _=>E::Unavailable,
    }
}
fn private(file:&File)->R<std::fs::Metadata> {
    ensure_private_regular(file).map_err(|_|E::Denied)?;
    let meta=file.metadata().map_err(io_error)?;
    if meta.nlink()!=1 { return Err(E::Denied); }
    Ok(meta)
}
fn same_version(a:&std::fs::Metadata,b:&std::fs::Metadata)->bool {
    (a.dev(),a.ino(),a.len(),a.mode(),a.uid(),a.nlink(),a.mtime(),a.mtime_nsec(),a.ctime(),a.ctime_nsec())
        ==(b.dev(),b.ino(),b.len(),b.mode(),b.uid(),b.nlink(),b.mtime(),b.mtime_nsec(),b.ctime(),b.ctime_nsec())
}
impl Reader<'_> {
    fn check(&mut self)->R<()> {
        if (self.live)() { Ok(()) } else { Err(E::Denied) }
    }
    fn read(&mut self,name:&str)->R<Vec<u8>> {
        self.check()?;
        let path=Path::new(name);
        let mut file=open_beneath(self.root.as_fd(),path,OpenMode::read_only()).map_err(io_error)?;
        let before=private(&file)?;
        if before.len()>self.remaining { return Err(E::Budget); }
        let mut bytes=Vec::new();
        let mut chunk=[0_u8;8192];
        loop {
            self.check()?;
            let width=(self.remaining+1).min(chunk.len() as u64) as usize;
            let n=file.read(&mut chunk[..width]).map_err(io_error)?;
            if n==0 { break; }
            self.remaining=self.remaining.checked_sub(n as u64).ok_or(E::Budget)?;
            bytes.extend_from_slice(&chunk[..n]);
        }
        let after=private(&file)?;
        if !same_version(&before,&after) || after.len()!=bytes.len() as u64
            || !same_file_at(self.root.as_fd(),path,&file).map_err(io_error)? {
            return Err(E::Stale);
        }
        self.check()?;
        Ok(bytes)
    }

    fn snapshots(&mut self,limit:u16)->R<BTreeSet<u64>> {
        self.check()?;
        let mut result=BTreeSet::new();
        let mut count=0_u16;
        for entry in rustix::fs::Dir::read_from(self.root.as_fd()).map_err(|e|io_error(e.into()))? {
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
                || entry_type_at(self.root.as_fd(),Path::new(name)).map_err(io_error)?!=Some(EntryType::File)
                || !result.insert(revision) { return Err(E::Inconsistent); }
        }
        self.check()?;
        Ok(result)
    }
}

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
fn admitted(goal:&Goal,selection:GoalHistorySelection<'_>)->bool {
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
    mut live:impl FnMut()->bool)->R<GoalHistoryObservation> {
    if !limits.valid() || selection.revision==0 || selection.snapshot.as_bytes()==&[0;32] {
        return Err(E::Denied);
    }
    if !live() { return Err(E::Denied); }
    ensure_owned_directory(root).map_err(|_|E::Denied)?;
    let lock_name=Path::new(".goal-store.lock");
    let file=open_beneath(root.as_fd(),lock_name,OpenMode::read_only()).map_err(io_error)?;
    private(&file)?;
    let _lock=RootLock::observe_file(file.try_clone().map_err(io_error)?).map_err(|error|
        if matches!(error,crate::PlanError::StoreContended) { E::Busy } else { E::Unavailable })?;
    if !same_file_at(root.as_fd(),lock_name,&file).map_err(io_error)? { return Err(E::Stale); }
    let mut reader=Reader {root,remaining:u64::from(limits.max_bytes),live:&mut live};
    let versions=reader.snapshots(limits.max_entries)?;
    if versions.is_empty() { return Err(E::Missing); }
    if versions.last().copied()!=Some(selection.revision) { return Err(E::Stale); }
    let current=frame(&mut reader,selection.revision)?;
    if !admitted(&current.goal,selection) { return Err(E::Denied); }
    if goal_snapshot_digest(&current.goal)!=Some(selection.snapshot) { return Err(E::Stale); }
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
        serde_json::to_writer(writer,&(selection.snapshot,commitments,features.skipped_revision_slots,features.skipped_with_journal_record))).map_err(|_|E::Inconsistent)?;
    Ok(GoalHistoryObservation {source_commitment:commitment,features})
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
