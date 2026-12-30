//! Optional single-session ephemeral witness of the actually selected
//! Workbench context output. No user text, pin paths, hypotheses, notes,
//! tokens, permission, worker, or model is retained here. The original
//! core dispatch creates the round ID and verifies unique attribution.

use super::WORKBENCH_CONTEXT_NAMESPACE;
use harw_extension_api::contributors::ContextOutput;
use harw_knowledge::OriginProjectId;
use harw_types::{ContentDigest,ItemId,SessionId,TurnId};
use std::sync::Mutex;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum WorkbenchDensityDelivery {
    /// Original dispatch began but did not yet produce a verified delivery.
    Pending,
    /// Core explicitly matched no selected output for this provider.
    Omitted,
    /// A unique selected output was attributed to this source revision.
    Selected(ContentDigest),
}

struct Round {
    turn:TurnId,
    round:ItemId,
    delivery:WorkbenchDensityDelivery,
}

/// Exactly one registered session. No historical list or model-visible
/// method. The eventual local worker must correlate this object and exact
/// round with its original live AcceptedContextWork and source authority.
pub struct WorkbenchDensityDeliveryTracker {
    session:SessionId,
    project:OriginProjectId,
    current:Mutex<Option<Round>>,
}

impl std::fmt::Debug for WorkbenchDensityDeliveryTracker {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.debug_struct("WorkbenchDensityDeliveryTracker").finish_non_exhaustive()
    }
}

impl WorkbenchDensityDeliveryTracker {
    pub fn new(session:SessionId,project:OriginProjectId)->Self {
        Self {session,project,current:Mutex::new(None)}
    }
    pub fn project_matches(&self,project:&OriginProjectId)->bool { &self.project==project }
    pub fn session_matches(&self,session:&SessionId)->bool { &self.session==session }

    pub(super) fn begin(&self,session:&SessionId,turn:&TurnId,round:&ItemId) {
        if !self.session_matches(session) { return; }
        if let Ok(mut current)=self.current.try_lock() {
            *current=Some(Round {turn:turn.clone(),round:round.clone(),delivery:WorkbenchDensityDelivery::Pending});
        }
    }

    pub(super) fn observe(&self,session:&SessionId,turn:&TurnId,round:&ItemId,
        revision:ContentDigest,admitted:&[ContextOutput]) {
        if !self.session_matches(session) { return; }
        let Ok(mut current)=self.current.try_lock() else { return; };
        let Some(current)=current.as_mut() else { return; };
        if &current.turn!=turn || &current.round!=round
            || current.delivery!=WorkbenchDensityDelivery::Pending { return; }
        if admitted.is_empty() {
            current.delivery=WorkbenchDensityDelivery::Omitted;
        } else if admitted==[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)] && revision.as_bytes()!=&[0;32] {
            current.delivery=WorkbenchDensityDelivery::Selected(revision);
        }
    }

    /// The selected revision is host custody evidence, not an entitlement
    /// to all source rows (some may have been truncated or omitted from the
    /// parent model's context). The native owner must separately authorize
    /// the exact full projection and verify its original source bytes.
    pub fn snapshot_for(&self,session:&SessionId,turn:&TurnId,round:&ItemId)
        ->Option<WorkbenchDensityDelivery> {
        if !self.session_matches(session) { return None; }
        let current=self.current.try_lock().ok()?;
        let current=current.as_ref()?;
        (&current.turn==turn && &current.round==round).then_some(current.delivery)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_original_round_selected_or_omitted_never_replayed()->Result<(),Box<dyn std::error::Error>> {
        let session=SessionId::from_str("fixture-session");let alien=SessionId::from_str("other-session");
        let project=OriginProjectId::parse(&"a".repeat(32)).ok_or("fixture origin")?;
        let tracker=WorkbenchDensityDeliveryTracker::new(session.clone(),project);
        let turn=TurnId::new();let round=ItemId::new();
        let second=ItemId::new();
        let revision=ContentDigest::of(b"synthetic revision");
        tracker.begin(&session,&turn,&round);
        assert_eq!(tracker.snapshot_for(&session,&turn,&round),Some(WorkbenchDensityDelivery::Pending));
        tracker.observe(&alien,&turn,&round,revision,&[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)]);
        tracker.observe(&session,&turn,&second,revision,&[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)]);
        assert_eq!(tracker.snapshot_for(&session,&turn,&round),Some(WorkbenchDensityDelivery::Pending));
        tracker.observe(&session,&turn,&round,revision,&[ContextOutput::legacy("other")]);
        assert_eq!(tracker.snapshot_for(&session,&turn,&round),Some(WorkbenchDensityDelivery::Pending));
        tracker.observe(&session,&turn,&round,revision,&[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)]);
        assert_eq!(tracker.snapshot_for(&session,&turn,&round),Some(WorkbenchDensityDelivery::Selected(revision)));
        tracker.observe(&session,&turn,&round,ContentDigest::of(b"replacement"),&[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)]);
        assert_eq!(tracker.snapshot_for(&session,&turn,&round),Some(WorkbenchDensityDelivery::Selected(revision)));
        tracker.begin(&session,&turn,&second);
        assert_eq!(tracker.snapshot_for(&session,&turn,&round),None);
        tracker.observe(&session,&turn,&second,revision,&[]);
        assert_eq!(tracker.snapshot_for(&session,&turn,&second),Some(WorkbenchDensityDelivery::Omitted));
        tracker.observe(&session,&turn,&second,revision,&[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)]);
        assert_eq!(tracker.snapshot_for(&session,&turn,&second),Some(WorkbenchDensityDelivery::Omitted));
        Ok(())
    }
}
