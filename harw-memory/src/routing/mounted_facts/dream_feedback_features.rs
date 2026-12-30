//! Bounded anonymous local feedback cohort for a separately admitted Dream
//! job, not the live single-fact Memory turn or a human history review.
//! Only observed counters and explicit coverage are neural input.
use super::LocalFactMountCustody;
use crate::{FactScope,FactType,revision_feedback::{self,RevisionObservationSnapshot}};
use harw_types::ContentDigest;
use serde::Serialize;

pub const DREAM_FEEDBACK_MAX_ROWS:usize=256;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DreamFeedbackRefusal { Denied,Budget,Changed,Unavailable,Overflow }

/// Coverage lane: historical, current, superseded, missing, not recallable,
/// unavailable, represented current names without a revision row.
/// Category rows: Fact, Decision, Preference, Pitfall, Reference.
/// Per category: current rows, delivered, mention, correction hint,
/// tool success, tool error. File omission differs from observed zero.
/// No fact identity, literal, timestamp, path, revision, or credential.
#[derive(Clone,Debug,PartialEq,Eq,Serialize)]
pub struct DreamFeedbackFeatures {
    file_present:bool,
    coverage:[u64;7],
    categories:[[u64;6];5],
}
impl DreamFeedbackFeatures {
    /// Construct a validated anonymous feature row. This is a data shape,
    /// not a source observation or authorization. A real job still needs
    /// the exact mount/feedback commitment and independently admitted owner.
    pub fn new(file_present:bool,coverage:[u64;7],categories:[[u64;6];5])->Option<Self> {
        if coverage[0]>DREAM_FEEDBACK_MAX_ROWS as u64
            || coverage[1..6].iter().try_fold(0u64,|sum,n|sum.checked_add(*n))!=Some(coverage[0])
            || coverage[6]>coverage[2]
            || categories.iter().try_fold(0u64,|sum,row|sum.checked_add(row[0]))!=Some(coverage[1])
            || categories.iter().any(|row|row[1]<row[0] || (row[0]==0 && row[1..].iter().any(|n|*n!=0)))
            || (!file_present && (coverage.iter().any(|n|*n!=0) || categories.iter().flatten().any(|n|*n!=0))) {
            return None;
        }
        Some(Self { file_present,coverage,categories })
    }
    pub fn file_present(&self)->bool { self.file_present }
    pub fn coverage(&self)->&[u64;7] { &self.coverage }
    pub fn categories(&self)->&[[u64;6];5] { &self.categories }
}

/// Host-only commitment to the actual exact cohort and physical source.
pub struct DreamFeedbackObservation {
    revision:ContentDigest,
    features:DreamFeedbackFeatures,
}
impl DreamFeedbackObservation {
    pub fn revision(&self)->ContentDigest { self.revision }
    pub fn features(&self)->&DreamFeedbackFeatures { &self.features }
}

fn category(kind:FactType)->usize {
    match kind { FactType::Fact=>0,FactType::Decision=>1,FactType::Preference=>2,
        FactType::Pitfall=>3,FactType::Reference=>4 }
}
fn encode(snapshot:&RevisionObservationSnapshot)->Result<DreamFeedbackFeatures,DreamFeedbackRefusal> {
    let c=&snapshot.coverage;
    let counts=[c.historical_rows,c.current_rows,c.superseded_rows,c.missing_rows,
        c.not_recallable_rows,c.unavailable_rows,c.unobserved_current_names];
    let mut coverage=[0u64;7];
    for (target,count) in coverage.iter_mut().zip(counts) {
        *target=u64::try_from(count).map_err(|_|DreamFeedbackRefusal::Overflow)?;
    }
    if snapshot.scope!=FactScope::Project || c.historical_rows>DREAM_FEEDBACK_MAX_ROWS
        || c.current_rows!=snapshot.records.len()
        || coverage[1..6].iter().try_fold(0u64,|sum,n|sum.checked_add(*n))!=Some(coverage[0])
        || (snapshot.file_revision.is_none() && coverage.iter().any(|count|*count!=0)) {
        return Err(DreamFeedbackRefusal::Unavailable);
    }
    let mut categories=[[0u64;6];5];
    for observation in &snapshot.records {
        let row=&observation.feedback;
        let values=[1,row.delivered,row.mentions,row.correction_hints,row.tool_ok,row.tool_errors];
        for (total,value) in categories[category(observation.fact_type)].iter_mut().zip(values) {
            *total=total.checked_add(value).ok_or(DreamFeedbackRefusal::Overflow)?;
        }
    }
    DreamFeedbackFeatures::new(snapshot.file_revision.is_some(),coverage,categories)
        .ok_or(DreamFeedbackRefusal::Unavailable)
}
impl LocalFactMountCustody {
    /// Requires a distinct live Dream access callback. A budget violation
    /// rejects the cohort before any fact is opened; a missing file is a
    /// typed observation, nonrecallable/unavailable are not successes.
    /// No grant, model dispatch, knowledge write or retention follows.
    pub fn read_dream_feedback_features(&self,max_rows:usize,mut current:impl FnMut()->bool)
        ->Result<DreamFeedbackObservation,DreamFeedbackRefusal> {
        if max_rows==0 || max_rows>DREAM_FEEDBACK_MAX_ROWS { return Err(DreamFeedbackRefusal::Budget); }
        let mut live=|| self.is_current() && current() && self.is_current();
        if !live() { return Err(DreamFeedbackRefusal::Denied); }
        let snapshot=revision_feedback::observe_mounted(&self.directory,&self.store,max_rows,true,&mut live)
            .map_err(|error|match error.kind() {
                std::io::ErrorKind::InvalidInput=>DreamFeedbackRefusal::Budget,
                std::io::ErrorKind::Interrupted=>DreamFeedbackRefusal::Changed,
                std::io::ErrorKind::PermissionDenied=>DreamFeedbackRefusal::Denied,
                _=>DreamFeedbackRefusal::Unavailable,
            })?;
        let features=encode(&snapshot)?;
        // None versus Some(file digest), exact physical mount, coverage and
        // actual current feedback revisions. Identity stays in the owner.
        let revision=ContentDigest::of_domain_stream("harw.memory.local-dream-feedback/v1",|writer|
            serde_json::to_writer(writer,&(snapshot.scope,snapshot.custody,snapshot.file_revision,
                &snapshot.coverage,&snapshot.records,&features)))
            .map_err(|_|DreamFeedbackRefusal::Unavailable)?;
        if !live() { return Err(DreamFeedbackRefusal::Denied); }
        Ok(DreamFeedbackObservation { revision,features })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Fact,FactStore,facts::{FactTerms,Sensitivity},project_part::{OriginLabel,ProjectId},
        revision_feedback::{Observation,RevisionFeedbackWriter}};
    use std::sync::Arc;
    use time::OffsetDateTime;

    #[test]
    fn exact_cohort_distinguishes_absence_budget_and_current_feedback_without_names()
        ->Result<(),Box<dyn std::error::Error>> {
        let root=tempfile::tempdir()?;
        let origin=OriginLabel::Project(ProjectId::parse(&"a".repeat(32))?);
        let store=Arc::new(FactStore::open(root.path(),FactScope::Project)?.with_origin(origin.clone()));
        let mut fact=Fact { name:"private-name".into(),description:"PRIVATE_NOTE".into(),body:"PRIVATE_BODY".into(),
            fact_type:FactType::Decision,scope:FactScope::Project,created:OffsetDateTime::UNIX_EPOCH,
            updated:OffsetDateTime::UNIX_EPOCH,confidence:0.5,sources:vec![],tags:vec![] };
        let terms=FactTerms { sensitivity:Sensitivity::Normal,valid_until:None };
        store.write_with_terms(&fact,terms)?;
        let revision=ContentDigest::of(&std::fs::read(store.path_for(&fact.name)?)?);
        let mount=LocalFactMountCustody::pin(store.clone(),root.path(),&origin).ok_or("source")?;
        assert!(matches!(mount.read_dream_feedback_features(1,||false),Err(DreamFeedbackRefusal::Denied)));
        assert!(matches!(mount.read_dream_feedback_features(0,||true),Err(DreamFeedbackRefusal::Budget)));
        let missing=mount.read_dream_feedback_features(1,||true).map_err(|e|format!("{e:?}"))?;
        assert!(!missing.features().file_present());
        let writer=RevisionFeedbackWriter::pin(store.clone()).ok_or("writer")?;
        writer.record(&[(fact.name.as_str(),revision)],Observation::Delivery,||true)?;
        writer.record(&[(fact.name.as_str(),revision)],Observation::CorrectionHint,||true)?;
        let observed=mount.read_dream_feedback_features(1,||true).map_err(|e|format!("{e:?}"))?;
        assert!(observed.features().file_present());
        assert_eq!(observed.features().coverage(),&[1,1,0,0,0,0,0]);
        assert_eq!(observed.features().categories()[1],[1,1,0,1,0,0]);
        assert_ne!(observed.revision(),missing.revision());
        let wire=serde_json::to_string(observed.features())?;
        assert!(!wire.contains("private-name")&&!wire.contains("PRIVATE_")&&!wire.contains(&revision.to_string()));
        fact.body="replacement".into();
        store.write_with_terms(&fact,terms)?;
        let replacement=ContentDigest::of(&std::fs::read(store.path_for(&fact.name)?)?);
        let outdated=mount.read_dream_feedback_features(1,||true).map_err(|e|format!("{e:?}"))?;
        assert_eq!(outdated.features().coverage(),&[1,0,1,0,0,0,1]);
        writer.record(&[(fact.name.as_str(),replacement)],Observation::Delivery,||true)?;
        assert!(matches!(mount.read_dream_feedback_features(1,||true),Err(DreamFeedbackRefusal::Budget)));
        let fresh=mount.read_dream_feedback_features(2,||true).map_err(|e|format!("{e:?}"))?;
        assert_eq!(fresh.features().coverage(),&[2,1,1,0,0,0,0]);
        assert_eq!(fresh.features().categories()[1],[1,1,0,0,0,0]);
        Ok(())
    }
}
