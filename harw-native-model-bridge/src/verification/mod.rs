//! The optional statically linked WorkDriver verification adapter. Neither a
//! model prediction nor a reused fact grants truth: the host must bind the
//! exact lesson revision to an independently admitted test expectation.
pub mod evidence_relation;

use harw_digest::ContentDigest;
use harw_memory::routing::mounted_facts::{NativeFactRevalidation, NativeRecallMetadata};
use harw_plan_bridge::verify_exec::{NativeCommandObservation, NativeExpectation, StepReport};

/// The trusted host supplies this from the reviewed scope, exact fact and
/// independently approved command expectation. `admission` identifies the
/// current verifier/lease receipt, not a model-supplied token. In particular,
/// the host must establish that the lesson actually asserts this expectation;
/// a command result alone does not demonstrate a broad causal explanation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewedCommandBinding {
    pub owner_scope: ContentDigest,
    pub admission: ContentDigest,
    pub fact_revision: ContentDigest,
    pub step: ContentDigest,
    pub step_index: usize,
}
/// Use as the independent verifier callback of the existing memory bridge.
/// `current` must validate the actual live owner, exact job/lease/admission,
/// current report digest and relation between the fact and the expectation.
/// A digest or a report constructed by model/user input is not authority.
/// Only an observed normal command exit yields corroboration/contradiction;
/// no result is learned from unavailable verification or unrelated outcomes.
pub fn revalidate_command(
    binding: &ReviewedCommandBinding,
    scope: ContentDigest,
    fact: &NativeRecallMetadata,
    report: &StepReport,
    current: impl FnOnce(&ReviewedCommandBinding, &NativeCommandObservation) -> bool,
) -> NativeFactRevalidation {
    if scope != binding.owner_scope || fact.revision != binding.fact_revision {
        return NativeFactRevalidation::Unverified;
    }
    let Some(observation) = report.native_command_observation() else {
        return NativeFactRevalidation::Unverified;
    };
    if observation.step != binding.step
        || observation.step_index != binding.step_index
        || observation.evidence == fact.revision
        || !current(binding, &observation)
    {
        return NativeFactRevalidation::Unverified;
    }
    match observation.expectation {
        NativeExpectation::Met => NativeFactRevalidation::Corroborated {
            revision: fact.revision,
            evidence: observation.evidence,
        },
        NativeExpectation::Violated => NativeFactRevalidation::Contradicted {
            revision: fact.revision,
            evidence: observation.evidence,
        },
    }
}

#[cfg(test)]
mod tests;
