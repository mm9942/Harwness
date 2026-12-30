//! Original-session local Workbench density source owner. Independent of
//! FactStore/Diary and remote/profile reads. Merely creating a runtime
//! registers a dormant revision tracker, not a local model or source grant.
use harw_home::{ResolvedHomeContext,ProjectMemoryState};
use harw_knowledge::{KnowledgeOrigin,KnowledgeStore,OriginProjectId};
use harw_registry_defaults::workbench_tools::WorkbenchDensityDeliveryTracker;
use harw_types::{ContentDigest,ItemId,SessionId};
use std::{path::PathBuf,sync::{Arc,atomic::{AtomicU8,Ordering}}};

pub(super) struct LocalWorkbenchRoot {
    context:Arc<ResolvedHomeContext>,
    sessions_root:PathBuf,
    session:SessionId,
    store:Arc<KnowledgeStore>,
    tracker:Arc<WorkbenchDensityDeliveryTracker>,
    generation:ItemId,
    phase:AtomicU8,
}
impl LocalWorkbenchRoot {
    pub(super) fn prepare(context:Arc<ResolvedHomeContext>,sessions_root:PathBuf,
        session:SessionId,store:Arc<KnowledgeStore>)->Option<Self> {
        let project=OriginProjectId::parse(context.memory.project()?.as_str())?;
        if store.write_origin()!=&KnowledgeOrigin::Project(project.clone()) { return None; }
        let tracker=Arc::new(WorkbenchDensityDeliveryTracker::new(session.clone(),project));
        let root=Self {context,sessions_root,session,store,tracker,
            generation:ItemId::new(),phase:AtomicU8::new(0)};
        root.checked_revision()?;
        Some(root)
    }
    pub(super) fn tracker(&self)->Arc<WorkbenchDensityDeliveryTracker> { Arc::clone(&self.tracker) }
    pub(super) fn activate_issued(&self) {
        if self.checked_revision().is_some() {
            let _=self.phase.compare_exchange(0,1,Ordering::AcqRel,Ordering::Acquire);
        }
    }
    pub(super) fn close(&self) {
        self.phase.store(2,Ordering::Release);
        self.tracker.revoke();
    }
    pub(super) fn current_revision(&self)->Option<ContentDigest> {
        if self.phase.load(Ordering::Acquire)!=1 { return None; }
        let revision=self.checked_revision()?;
        (self.phase.load(Ordering::Acquire)==1).then_some(revision)
    }
    fn checked_revision(&self)->Option<ContentDigest> {
        use harw_memory::{PartId,PartState,ProjectPartStore};
        let memory=&self.context.memory;
        memory.recheck_pinned_policy().ok()?;
        if memory.state()!=ProjectMemoryState::Isolated || !memory.reads().sources.is_empty() { return None; }
        let layout=memory.part_layout()?;
        let part=memory.part()?;
        let project=memory.project()?;
        let origin=OriginProjectId::parse(project.as_str())?;
        if layout.knowledge!=self.store.root() || self.store.write_origin()!=&KnowledgeOrigin::Project(origin.clone())
            || !self.tracker.project_matches(&origin) || !self.tracker.session_matches(&self.session) {
            return None;
        }
        let session_current=|| {
            harw_session_store::session_part(&self.sessions_root,&self.session)
                .ok().flatten().is_some_and(|actual|actual.as_str()==part.as_str())
                && matches!(harw_session_store::TranscriptStore::new(&self.sessions_root)
                    .catalog_session_purpose(&self.session),Ok(None))
                && matches!(crate::project_memory::has_released_reads(&self.context.profile_dir,
                    Some(&layout.root),&self.session),Ok(false))
        };
        if !session_current() { return None; }
        let parts=ProjectPartStore::new(layout.root.parent()?);
        let id=PartId::parse(part.as_str()).ok()?;
        let record=parts.load(&id).ok()??;
        if parts.part_dir(&id)!=layout.root || record.part()!=&id || record.state()!=PartState::Active
            || record.project().as_str()!=project.as_str() || !record.bound_sessions().contains(self.session.as_str()) {
            return None;
        }
        let policy_revision=memory.policy_revision()?;
        let revision=ContentDigest::of_domain_stream("harw.workbench.local-root-source/v1",|writer|
            serde_json::to_writer(writer,&(&self.generation,&self.session,project.as_str(),memory.project_root(),
                policy_revision,part.as_str(),record.revision(),&self.sessions_root,self.store.root()))).ok()?;
        if parts.load(&id).ok()??!=record || !session_current() { return None; }
        memory.recheck_pinned_policy().ok()?;
        Some(revision)
    }
}
