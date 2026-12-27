//! Deterministic read-only adapter for CycleDriver. Only fresh, reviewed
//! definition jobs may opt in. Never infer this mode from a legacy checkpoint.
use harw_core::cancel::CancelToken;
use harw_types::{ContentDigest, WorkId};

use crate::cycle_definition::{CycleDefinition, Descriptor, PhaseId};
use crate::cycle_explorer::normalized;
use crate::cycle_runtime::{CycleProposer, StepFailure};
use crate::cycle_spec::ReadOnlyCyclePlan;
use crate::intent_cycle::{
    CycleAdmission, CycleCheckpoint, CycleProposal, CycleRefusal, CycleTargets,
    EvidenceSourceKind, EvidenceTrust, Segment,
};

pub struct CompiledRead {
    definition: CycleDefinition,
    work: WorkId,
}

impl CompiledRead {
    /// The caller must authorize the Job, workspace and exact digest first.
    /// This binds the graph to the checkpoint without extending its read set.
    ///
    /// # Errors
    /// Fails if the immutable commitment differs or the spec is inadmissible.
    pub fn bind(
        definition: CycleDefinition,
        work: WorkId,
        expected: ContentDigest,
    ) -> Result<(Self, ReadOnlyCyclePlan), StepFailure> {
        if expected != definition.digest() {
            return Err(StepFailure::new("definition mismatch"));
        }
        let spec = definition.spec();
        let mut plan = spec.plan(&format!("intent-{}", work.as_str()))
            .map_err(|_| StepFailure::new("invalid definition spec"))?;
        let mut intent = plan.admission.intent().clone();
        intent.digest = expected;
        let targets = CycleTargets {
            read: plan.admission.allowed_read_targets().clone(),
            ..CycleTargets::default()
        };
        plan.admission = CycleAdmission::new(intent, spec.limits, targets)
            .map_err(|_| StepFailure::new("invalid definition policy"))?
            .with_objective(&spec.objective);
        Ok((Self { definition, work }, plan))
    }

    fn input(&self, id: PhaseId) -> Option<(usize, &str)> {
        self.definition.phases().iter().enumerate().find_map(|(slot, phase)| {
            match &phase.operation {
                Descriptor::Read { target } if phase.id == id => Some((slot, target.as_str())),
                _ => None,
            }
        })
    }

    fn next(&self, policy: &CycleAdmission, state: &CycleCheckpoint) -> Option<CycleProposal> {
        let d = &self.definition;
        let spec = d.spec();
        let intent = policy.intent();
        if intent.digest != d.digest() || intent.revision != 1
            || intent.id != format!("intent-{}", self.work.as_str())
            || state.intent_digest != intent.digest || state.intent_id != intent.id
            || state.intent_revision != intent.revision || state.terminal.is_some()
            || state.chain_depth != 0 || state.spawn_depth != 0
            || state.fence.sequence != u64::from(state.transitions_used)
        {
            return None;
        }
        let cursor = usize::try_from(state.fence.sequence).ok()?;
        let order = d.phases();
        // One admitted transition per phase. A failed executor can still have
        // advanced sequence. Require its output before using any descendant.
        for (index, phase) in order.get(..cursor)?.iter().enumerate() {
            match &phase.operation {
                Descriptor::Read { target } => {
                    let key = format!("{}-{index}:{target}", self.work.as_str());
                    let seen = state.evidence.get(&key)?;
                    if !policy.allowed_read_targets().contains(target)
                        || seen.id != key || seen.source != EvidenceSourceKind::Repository
                        || seen.trust != EvidenceTrust::Observed
                        || seen.locator != normalized(spec.read_targets.get(target)?)
                    {
                        return None;
                    }
                }
                Descriptor::Verify { read } => {
                    let (slot, target) = self.input(*read)?;
                    let key = format!("{}-{slot}:{target}", self.work.as_str());
                    let observed = state.evidence.get(&key)?.digest;
                    for (criterion, check) in &spec.acceptance {
                        if check.target != target {
                            continue;
                        }
                        let id = state.criteria_met.get(criterion)?;
                        let proof = state.evidence.get(id)?;
                        let digest = ContentDigest::of(
                            format!("harw-cycle-check\0{criterion}\0{observed}").as_bytes(),
                        );
                        if proof.id != *id || proof.source != EvidenceSourceKind::Verification
                            || proof.trust != EvidenceTrust::Verified || proof.digest != digest
                        {
                            return None;
                        }
                    }
                }
            }
        }
        match order.get(cursor).map(|p| &p.operation) {
            Some(Descriptor::Read { target }) => Some(CycleProposal::Advance {
                segments: vec![Segment::Read { target: target.clone() }],
            }),
            Some(Descriptor::Verify { read }) => {
                let (slot, target) = self.input(*read)?;
                Some(CycleProposal::Verify {
                    evidence_id: format!("{}-{slot}:{target}", self.work.as_str()),
                })
            }
            None => Some(CycleProposal::Complete {}),
        }
    }
}

impl CycleProposer for CompiledRead {
    async fn propose(
        &mut self,
        admission: &CycleAdmission,
        state: &CycleCheckpoint,
        last_refusal: Option<CycleRefusal>,
        cancel: &CancelToken,
    ) -> Result<CycleProposal, StepFailure> {
        if cancel.is_cancelled() {
            return Err(StepFailure::new("cancelled"));
        }
        if last_refusal.is_none()
            && let Some(proposal) = self.next(admission, state)
        {
            return Ok(proposal);
        }
        Ok(CycleProposal::Blocked { reason: "phase evidence or admission unavailable".into() })
    }
}
