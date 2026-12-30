//! Selected own-project Memory neural inputs from the actual local root.
//! This is an observation interface, not a model grant, job or Dream path.
use super::RuntimeAssembly;
use harw_core::{AgentSession,TurnHandle};
use harw_memory::routing::mounted_facts::{LocalMemoryFactSelection,LocalMemoryFeatureInput};
use harw_types::ContentDigest;
use time::OffsetDateTime;

/// Pins supplied by the independently authorized local Memory model owner.
/// Matching values alone grant nothing; the owner must check the actual
/// product and exact permission in the live callback.
#[derive(Clone,Copy,PartialEq,Eq)]
pub struct LocalMemoryProductPin {
    pub owner:ContentDigest,
    pub release:ContentDigest,
    pub partition:ContentDigest,
}

pub struct LocalMemoryFeatureSelection<'a> {
    pub product:LocalMemoryProductPin,
    pub name:&'a str,
    pub fact:LocalMemoryFactSelection,
    pub source_revision:ContentDigest,
    pub turn_revision:ContentDigest,
    /// Optional context activity projection; the exact turn revision is
    /// still required as a local source fence when counts are omitted.
    pub include_context:bool,
    pub reference_time:OffsetDateTime,
}

/// The exact projected record and host-only commitment. The named source,
/// session, revision and selected product never enter the neural row.
pub struct LocalMemoryFeatureSnapshot {
    revision:ContentDigest,
    features:LocalMemoryFeatureInput,
}
impl LocalMemoryFeatureSnapshot {
    pub fn revision(&self)->ContentDigest { self.revision }
    pub fn features(&self)->&LocalMemoryFeatureInput { &self.features }
}

impl RuntimeAssembly {
    /// Only the actual issued local root may supply this read, with the
    /// exact isolated ephemeral turn ledger and pinned own-project mount.
    /// A separately authorized Memory feature owner must check all selected
    /// fields and current rights; a Dream/Work grant does not cover this.
    /// No source access before that explicit live callback. No model is
    /// loaded, no resource reserved or information exported by this method.
    pub fn read_local_memory_feature_snapshot(&self,session:&AgentSession,handle:&TurnHandle,
        selected:&LocalMemoryFeatureSelection<'_>,
        mut current_access:impl FnMut(&LocalMemoryFeatureSelection<'_>)->bool)
        ->Option<LocalMemoryFeatureSnapshot> {
        let p=selected.product;
        if [p.owner,p.release,p.partition,selected.source_revision,selected.turn_revision,selected.fact.revision]
            .iter().any(|digest|digest.as_bytes()==&[0;32])
            || selected.reference_time>OffsetDateTime::now_utc() {
            return None;
        }
        let mut live=|| self.local_project_fact_source_revision()==Some(selected.source_revision)
            && self.local_project_fact_turn_revision(session,handle)==Some(selected.turn_revision)
            && current_access(selected)
            && self.local_project_fact_source_revision()==Some(selected.source_revision)
            && self.local_project_fact_turn_revision(session,handle)==Some(selected.turn_revision);
        if !live() { return None; }
        let observation=self.local_project_fact_source.as_ref()?.read_selected_memory_features(
            selected.source_revision,selected.name,selected.fact,&mut live)?;
        let context=if selected.include_context {
            let (activity,_)=session.native_context_snapshot(handle)?;
            Some([activity.offered_records,activity.omitted_records,activity.used_records])
        } else { None };
        let features=observation.features(selected.reference_time,context)?;
        // Bind the immutable projection and every selected permission
        // dimension, never serialize the binding to the model.
        let bytes=serde_json::to_vec(&("harw.memory.local-feature-observation/v1",
            p.owner,p.release,p.partition,session.id(),&handle.turn_id,
            selected.source_revision,selected.turn_revision,selected.name,observation.revision(),
            selected.fact.feedback,observation.feedback_revision(),selected.include_context,
            selected.reference_time.unix_timestamp_nanos(),&features)).ok()?;
        if !live() { return None; }
        Some(LocalMemoryFeatureSnapshot { revision:ContentDigest::of(&bytes),features })
    }
}
