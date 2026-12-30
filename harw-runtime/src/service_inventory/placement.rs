//! Advisory evidence only. No probe_offer, candidate synthesis, execution or
//! retry. No placement can be derived from container.images or job.start.

use std::num::NonZeroU64;

use harw_placement_model::{RuntimeBackend, UnixMillis};
use harw_types::{ContentDigest, NodeId};

use crate::deployment::cloud_placement::{
    CloudWorkload, CloudWorkloadPolicy, ObservedDeployment, WorkloadDecision,
};

use super::{Availability, Inventory, Scope, Source, SpecialistInput, Task};

/// The authenticated worker selected by the owner for this work session.
/// Node, instance and activation are all required. This is not a grant.
pub(crate) struct Target<'a> {
    pub node: &'a NodeId,
    pub instance: &'a str,
    pub activation_epoch: NonZeroU64,
}

/// Preserve the owner's private evidence boundary. Do not serialize identifiers
/// or the underlying decision into a specialist request.
pub(crate) struct PlacementEvidence<'a> {
    pub scope: &'a Scope<'a>,
    pub target: Target<'a>,
    pub policy: ContentDigest,
    pub checked_at: UnixMillis,
    pub input: SpecialistInput,
}

impl Inventory<'_> {
    /// The caller must already be entitled to see this exact placement.
    /// WorkloadDecision has no tenant field. The owner must supply the
    /// decision, observation and policy from the same authenticated scope.
    /// None means wrong kind or target. Never retry on a different worker.
    pub(crate) fn placement<'a>(
        &'a self,
        task: Task,
        target: Target<'a>,
        policy: &CloudWorkloadPolicy,
        decision: &WorkloadDecision,
        current: &ObservedDeployment,
        now: UnixMillis,
    ) -> Option<PlacementEvidence<'a>> {
        let (workload, backend) = match task {
            Task::DockerBuildPlacement => (CloudWorkload::DockerBuild, RuntimeBackend::OciDocker),
            Task::PodmanBuildPlacement => (
                CloudWorkload::PodmanBuild,
                RuntimeBackend::OciPodmanRootless,
            ),
            _ => return None,
        };
        let candidate = decision.candidate();
        if candidate.node() != target.node
            || candidate.instance() != target.instance
            || candidate.activation_epoch() != target.activation_epoch
            || candidate.workload() != workload
            || candidate.runtime().backend != backend
        {
            return None;
        }
        let mut input = SpecialistInput::baseline(task.demand());
        // Delegate all policy, expiry, epoch, profile, runtime dimension and
        // rootful checks to the actual authority that issued this advice.
        input.available = if policy.revalidate_advice(decision, current, now).is_ok() {
            input.source = Source::RevalidatedPlacement;
            Availability::PlacementEligible
        } else {
            Availability::PlacementUnconfirmed
        };
        Some(PlacementEvidence {
            scope: &self.scope,
            target,
            policy: policy.digest(),
            checked_at: now,
            input,
        })
    }
}
