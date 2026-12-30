//! Local own-project Memory feature source; no synthetic storage node,
//! remote processing, raw text, transcript, learning, or Dream authority.
use super::{FactStore,LocalFactMountCustody,NativeRecallMetadata};
use crate::{FactType,revision_feedback::{self,SelectedFeedback,SelectedFeedbackSnapshot}};
use harw_types::ContentDigest;
use serde::Serialize;
use std::path::PathBuf;
use time::OffsetDateTime;

/// Explicit selection of one exact revision. Feedback is an additional
/// independently authorized observation and is not included by default.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LocalMemoryFactSelection {
    pub revision:ContentDigest,
    pub feedback:bool,
}

/// Host-side immutable observation. The source and fact revision, exact
/// sidecar readback, grant and current owner are separate from neural input.
#[derive(Clone,PartialEq)]
pub struct LocalMemoryFactObservation {
    metadata:NativeRecallMetadata,
    feedback:SelectedFeedbackSnapshot,
}
impl LocalMemoryFactObservation {
    pub fn revision(&self)->ContentDigest { self.metadata.revision }
    pub fn feedback_revision(&self)->Option<ContentDigest> { self.feedback.file_revision }
    pub fn feedback(&self)->SelectedFeedback { self.feedback.state }

    /// Reference time is selected by the trusted owner for a comparable
    /// observation. Future timestamps have unknown age, not age zero.
    pub fn features(&self,reference:OffsetDateTime,context:Option<[u32;3]>)
        ->Option<LocalMemoryFeatureInput> {
        let age=reference-self.metadata.updated;
        let age_seconds=if age.is_negative() { None } else { u64::try_from(age.whole_seconds()).ok() };
        LocalMemoryFeatureInput::new(self.metadata.fact_type,self.metadata.confidence,
            age_seconds,self.feedback.state,context)
    }
}

/// Anonymous local Memory input; no record identifier, name, revision digest,
/// source path, absolute timestamp or permission token can reach the model.
/// Values describe stored metadata and observations, not independently
/// verified facts. Only the owner can establish provenance and admission.
#[derive(Clone,Debug,PartialEq,Serialize)]
pub struct LocalMemoryFeatureInput {
    kind:FactType,
    stored_confidence:f32,
    age_seconds:Option<u64>,
    feedback:SelectedFeedback,
    context:Option<[u32;3]>,
}
impl LocalMemoryFeatureInput {
    /// Pure typed feature construction for an admitted owner or synthetic test.
    /// No source lookup or authorization is implied by any constructed row.
    pub fn new(kind:FactType,stored_confidence:f32,age_seconds:Option<u64>,
        feedback:SelectedFeedback,context:Option<[u32;3]>)->Option<Self> {
        if !stored_confidence.is_finite() || !(0.0..=1.0).contains(&stored_confidence) {
            return None;
        }
        if matches!(feedback,SelectedFeedback::Observed { delivered:0,.. }) { return None; }
        Some(Self { kind,stored_confidence,age_seconds,feedback,context })
    }
    pub fn kind(&self)->FactType { self.kind }
    pub fn stored_confidence(&self)->f32 { self.stored_confidence }
    pub fn age_seconds(&self)->Option<u64> { self.age_seconds }
    pub fn feedback(&self)->SelectedFeedback { self.feedback }
    /// Offered, omitted, used records in the exact authorized turn window.
    pub fn context(&self)->Option<[u32;3]> { self.context }
}

impl LocalFactMountCustody {
    /// Read one explicitly selected own-project revision through the stored
    /// original descriptors. The trusted caller must independently verify a
    /// live Memory feature purpose, exact selector/revision and whether it may
    /// read that revision's feedback. There is deliberately no general policy
    /// fallback, network-node alias, permission creation or fact text output.
    pub fn read_selected_memory_features(&self,name:&str,selection:LocalMemoryFactSelection,
        mut current_access:impl FnMut(&str,LocalMemoryFactSelection)->bool)
        ->Option<LocalMemoryFactObservation> {
        if !FactStore::is_valid_name(name) || selection.revision.as_bytes()==&[0;32] {
            return None;
        }
        let mut current=|| self.is_current() && current_access(name,selection) && self.is_current();
        if !current() { return None; }
        let path=PathBuf::from(format!("{name}.md"));
        let (descriptor,bytes,version)=self.directory.read(&path).ok()?;
        let initial=FactStore::decode_mounted_native_recall(name,&bytes,&self.expected_origin,OffsetDateTime::now_utc())?;
        if initial.digest()!=selection.revision || !current() { return None; }
        let observe_feedback=|| {
            if selection.feedback {
                revision_feedback::selected_feedback(&self.directory,self.store.scope(),name,selection.revision)
            } else {
                SelectedFeedbackSnapshot { state:SelectedFeedback::NotSelected,file_revision:None }
            }
        };
        let feedback=observe_feedback();
        if !current() { return None; }
        let (latest,latest_version)=self.directory.read_snapshot(&path,&descriptor).ok()?;
        if latest!=bytes || latest_version!=version || observe_feedback()!=feedback || !current() {
            return None;
        }
        // The last fact read follows the second counter read, not just the
        // initial metadata read. Recheck normal/expiry/origin at return.
        let (readback,readback_version)=self.directory.read_snapshot(&path,&descriptor).ok()?;
        if readback!=bytes || readback_version!=version { return None; }
        let final_fact=FactStore::decode_mounted_native_recall(name,&readback,&self.expected_origin,OffsetDateTime::now_utc())?;
        if final_fact.digest()!=selection.revision || !current() { return None; }
        let (last,last_version)=self.directory.read_snapshot(&path,&descriptor).ok()?;
        if last!=bytes || last_version!=version || observe_feedback()!=feedback || !self.is_current() {
            return None;
        }
        Some(LocalMemoryFactObservation {
            metadata:NativeRecallMetadata {
                revision:final_fact.digest(),fact_type:final_fact.fact().fact_type,
                updated:final_fact.fact().updated,confidence:final_fact.fact().confidence,
            },feedback,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::{Fact,FactScope,facts::{FactTerms,Sensitivity},project_part::{OriginLabel,ProjectId},
        revision_feedback::{Observation,RevisionFeedbackWriter}};

    #[test]
    fn exact_local_fact_and_feedback_are_separate_and_no_revision_is_replayed()
        ->Result<(),Box<dyn std::error::Error>> {
        let root=tempfile::tempdir()?;
        let origin=OriginLabel::Project(ProjectId::parse(&"a".repeat(32))?);
        let store=Arc::new(FactStore::open(root.path(),FactScope::Project)?.with_origin(origin.clone()));
        let mut fact=Fact {
            name:"selected".into(),description:"PRIVATE_DESCRIPTION".into(),body:"PRIVATE_BODY".into(),
            fact_type:FactType::Decision,scope:FactScope::Project,
            created:OffsetDateTime::UNIX_EPOCH,updated:OffsetDateTime::UNIX_EPOCH,
            confidence:0.75,sources:vec![],tags:vec![],
        };
        store.write_with_terms(&fact,FactTerms { sensitivity:Sensitivity::Normal,valid_until:None })?;
        let revision=ContentDigest::of(&std::fs::read(store.path_for("selected")?)?);
        let mount=LocalFactMountCustody::pin(store.clone(),root.path(),&origin).ok_or("mount")?;
        let mut selection=LocalMemoryFactSelection { revision,feedback:false };
        let read=|s|mount.read_selected_memory_features("selected",s,|name,pin|name=="selected"&&pin==s);
        assert!(mount.read_selected_memory_features("selected",selection,|_,_|false).is_none());
        let selected=read(selection).ok_or("selected")?;
        assert_eq!(selected.feedback(),SelectedFeedback::NotSelected);
        selection.feedback=true;
        assert_eq!(read(selection).ok_or("file missing")?.feedback(),SelectedFeedback::FileMissing);
        let writer=RevisionFeedbackWriter::pin(store.clone()).ok_or("writer")?;
        assert_eq!(writer.record(&[("selected",revision)],Observation::Delivery,||true)?.len(),1);
        writer.record(&[("selected",revision)],Observation::CorrectionHint,||true)?;
        let observed=read(selection).ok_or("observed")?;
        assert_eq!(observed.feedback(),SelectedFeedback::Observed { delivered:1,mentions:0,
            correction_hints:1,tool_ok:0,tool_errors:0 });
        let input=observed.features(observed.metadata.updated,Some([2,1,1])).ok_or("row")?;
        assert_eq!(input.stored_confidence(),0.75);
        assert_eq!(input.age_seconds(),Some(0));
        assert_eq!(input.context(),Some([2,1,1]));
        let json=serde_json::to_string(&input)?;
        assert!(!json.contains("PRIVATE_")&&!json.contains(&revision.to_string()));
        fact.body="PRIVATE_NEW_BODY".into();
        store.write(&fact)?;
        assert!(read(selection).is_none());
        selection.revision=ContentDigest::of(&std::fs::read(store.path_for("selected")?)?);
        assert_eq!(read(selection).ok_or("new revision")?.feedback(),SelectedFeedback::NoRevisionRow);
        std::fs::write(root.path().join(revision_feedback::REVISION_FEEDBACK_FILE),b"broken")?;
        assert_eq!(read(selection).ok_or("unavailable counters")?.feedback(),SelectedFeedback::Unavailable);
        let mut calls=0;
        assert!(mount.read_selected_memory_features("selected",selection,|_,_| {
            calls+=1; calls==1
        }).is_none());
        Ok(())
    }
}
