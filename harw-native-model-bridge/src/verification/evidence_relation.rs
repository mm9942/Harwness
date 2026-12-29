//! Optional, bounded semantic evidence strand. Neither a relation prediction
//! nor its confidence is an independently verified fact or an effect grant.
//! No transcript retrieval, model registry entry, learning, or write occurs here.

use harw_digest::ContentDigest;
use harw_native_model::{Engine, Error as ModelError, NativeModel, PackagePin};
use std::num::NonZeroU64;

const MAX_CLAIM_BYTES: usize = 1024;
const MAX_EVIDENCE_BYTES: usize = 4096;

/// Purpose is part of the interface pin, not an instruction to the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    MemoryReview,
    DreamReview,
    WorkReview,
}

pub fn interface(purpose: Purpose) -> &'static [u8] {
    match purpose {
        Purpose::MemoryReview => b"harw/native/evidence-relation/memory/v1",
        Purpose::DreamReview => b"harw/native/evidence-relation/dream/v1",
        Purpose::WorkReview => b"harw/native/evidence-relation/work/v1",
    }
}

/// Exact subject identity and version as established by its owner. This is
/// not the revision of either observation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubjectPin {
    pub identity: ContentDigest,
    pub revision: ContentDigest,
}

/// Host-only provenance of an actual admitted observation. Origin is the
/// owner-verified provenance root, not a hash of the latest copied text.
/// Distinct values are necessary here, but do not by themselves prove
/// independent production. The trusted owner must verify the provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordPin {
    pub record: ContentDigest,
    pub revision: ContentDigest,
    pub producer: ContentDigest,
    pub origin: ContentDigest,
}

/// Host-only identity and exact literal projection. This review compares
/// two independently admitted records about the same exact subject version.
/// The owner resolves tenant, session, permissions, source purpose and
/// provenance; digest values are fences, not authorization or proof of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub purpose: Purpose,
    pub owner_scope: ContentDigest,
    pub admission: ContentDigest,
    pub owner_generation: NonZeroU64,
    pub subject: SubjectPin,
    pub claim: RecordPin,
    pub evidence: RecordPin,
    pub claim_content: ContentDigest,
    pub evidence_content: ContentDigest,
}

/// Return only through a trusted host's current, bounded local read. The
/// owner must approve these exact literal bytes for this purpose and package.
/// No model-generated source IDs or unreviewed private records are accepted.
pub struct LivePair {
    pub binding: Binding,
    /// Independently resolved from the evidence record, never inferred from the claim.
    pub evidence_subject: SubjectPin,
    pub claim: String,
    pub evidence: String,
}

/// Re-read the claim side of a MemoryReview binding through the actual
/// mounted project-fact source. The runtime owner must independently resolve
/// section, record provenance, subject, admission, live lease and selected
/// product, and authorize precisely this junction. This helper never reads
/// another fact as evidence and does not synthesize a `RecordPin` or permit.
/// Call again at the actual model handoff and result readback, not from a
/// captured `String` or a metadata grant. Dream and Work remain separate.
pub fn read_mounted_memory_claim(
    mount: &harw_memory::routing::mounted_facts::MountedFactSource<'_>,
    name: &str,
    node: &str,
    range: std::ops::Range<usize>,
    expected: Binding,
    mut current_claim_access: impl FnMut(&Binding,
        &harw_memory::routing::mounted_facts::NativeClaimCheck<'_>) -> bool,
) -> Result<harw_memory::routing::mounted_facts::NativeClaimLiteral, Refusal> {
    use harw_memory::routing::mounted_facts::{NativeClaimSelection, NativeClaimRefusal};
    if expected.purpose != Purpose::MemoryReview || !valid_binding(expected) {
        return Err(Refusal::Denied);
    }
    let claim = mount.read_native_claim(name, node, NativeClaimSelection {
        revision: expected.claim.revision, start: range.start, end: range.end,
        content: expected.claim_content,
    }, |check| check.record == expected.claim.record && current_claim_access(&expected, check))
        .map_err(|refusal| match refusal {
            NativeClaimRefusal::Unreadable | NativeClaimRefusal::Denied => Refusal::Denied,
            NativeClaimRefusal::Stale => Refusal::Stale,
            NativeClaimRefusal::InvalidSelection => Refusal::InvalidObservation,
        })?;
    if claim.record() != expected.claim.record || claim.revision() != expected.claim.revision
        || claim.content() != expected.claim_content
    {
        return Err(Refusal::Stale);
    }
    Ok(claim)
}

/// Engine-facing fields are deliberately separate from host metadata. No
/// grants, identities, digest tokens or tool handles cross this boundary.
pub struct Observation {
    claim: String,
    evidence: String,
}

impl Observation {
    pub fn claim(&self) -> &str {
        &self.claim
    }
    pub fn evidence(&self) -> &str {
        &self.evidence
    }
}

/// Insufficient evidence is a semantic output; abstention is a refusal to
/// offer advice. Neither means an effect is permitted or a fact is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationAdvice {
    Supports,
    Contradicts,
    NotEnoughInformation,
    Abstain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Denied,
    Stale,
    InvalidObservation,
    InterfaceMismatch,
    Model(ModelError),
}

/// Only a candidate for another independent review. This type cannot
/// directly become NativeFactRevalidation or a ledger/memory mutation.
pub struct ReviewCandidate {
    binding: Binding,
    advice: RelationAdvice,
}

impl ReviewCandidate {
    pub fn binding(&self) -> Binding {
        self.binding
    }
    pub fn advice(&self) -> RelationAdvice {
        self.advice
    }
}

fn valid_binding(expected: Binding) -> bool {
    let claim = expected.claim;
    let evidence = expected.evidence;
    ![expected.owner_scope, expected.admission,
        expected.subject.identity, expected.subject.revision,
        claim.record, claim.revision, claim.producer, claim.origin,
        evidence.record, evidence.revision, evidence.producer, evidence.origin,
        expected.claim_content, expected.evidence_content]
        .iter().any(|digest| digest.as_bytes() == &[0; 32])
        && claim.record != evidence.record
        && claim.producer != evidence.producer
        && claim.origin != evidence.origin
}

fn observe(pair: LivePair, expected: Binding) -> Result<Observation, Refusal> {
    if pair.binding != expected || pair.evidence_subject != expected.subject {
        return Err(Refusal::Stale);
    }
    if pair.claim.trim().is_empty()
        || pair.evidence.trim().is_empty()
        || pair.claim.len() > MAX_CLAIM_BYTES
        || pair.evidence.len() > MAX_EVIDENCE_BYTES
        || ContentDigest::of(pair.claim.as_bytes()) != expected.claim_content
        || ContentDigest::of(pair.evidence.as_bytes()) != expected.evidence_content
    {
        return Err(Refusal::InvalidObservation);
    }
    Ok(Observation { claim: pair.claim, evidence: pair.evidence })
}

/// Call only on the already admitted local model worker. The trusted owner
/// must hold the applicable execution/read lease, authorize the requested
/// purpose and exact engine and ensure revocation is enforced at the owner
/// boundary. `current` reads the real current source/claim/generation and
/// approval before and after the invocation. A checked package claim avoids
/// a check-then-dispatch race when the same scope's model package changes.
/// These checks do not replace process isolation, memory wipe or host policy.
/// No remote provider calls, source-store reads or persistence are performed.
pub fn review<E>(
    model: &NativeModel<E>,
    package: PackagePin,
    expected: Binding,
    mut current: impl FnMut() -> Option<LivePair>,
) -> Result<Option<ReviewCandidate>, Refusal>
where E: Engine<Request = Observation, Response = RelationAdvice>,
{
    if package.interface != ContentDigest::of(interface(expected.purpose)) {
        return Err(Refusal::InterfaceMismatch);
    }
    if !valid_binding(expected) { return Err(Refusal::Denied); }
    let input = observe(current().ok_or(Refusal::Denied)?, expected)?;
    let advice = model.infer_pinned(expected.owner_scope, package, input).map_err(Refusal::Model)?;
    // Even an abstention is tied to this exact current observation.
    let _ = observe(current().ok_or(Refusal::Stale)?, expected)?;
    if model.ready_package(expected.owner_scope).map_err(Refusal::Model)? != package {
        return Err(Refusal::Model(ModelError::PackageMismatch));
    }
    Ok((advice != RelationAdvice::Abstain).then_some(ReviewCandidate {
        binding: expected,
        advice,
    }))
}

#[cfg(test)]
#[path = "evidence_relation_tests.rs"]
mod tests;
