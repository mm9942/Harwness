//! Mandatory profile for a reviewed, closed app template with a golden payload.
//! The owner resolves the review from its own immutable, scoped manifest.
//! References are identifiers. They never grant access or attest a test run.
use super::{Target, pack, payload};
use crate::{Diagnostic, Op, Plan, Span, Syntax, Tag};

pub type Reference = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub profile: Reference,
    pub scope: Reference,
    pub policy: Reference,
    pub source_digest: Reference,
    pub source_revision: u64,
    pub generated_revision: u64,
    pub syntax: Syntax,
    pub target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Obligation<'a> {
    pub slot_key: &'a str,
    pub value_span: Span,
    pub parent: Tag,
    pub case_ref: Reference,
}

pub struct Contract<'a> {
    pub identity: Identity,
    pub obligations: &'a [Obligation<'a>],
}

/// Only the trusted owner supplies this side of the comparison. The profile
/// pin covers the identity fields other than itself, ordered obligations,
/// compiler revision and golden fixture. Source bytes must match its digest
/// at owner resolution time. The compiler also compares the bytes directly.
pub struct Review<'a> {
    pub contract: Contract<'a>,
    pub original: &'a str,
    pub expected_payload: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    MissingContract,
    Identity,
    Source,
    Obligations,
    Binding(usize),
    Template(Diagnostic),
    Output,
}

/// The mandatory exchange unit is the entire envelope, never the inner v1.
pub struct Artifact(Vec<u8>);

impl Artifact {
    pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

fn check_slots(plan: &Plan, obligations: &[Obligation<'_>]) -> Result<(), Error> {
    if obligations.is_empty() || obligations.len() != plan.slots().len() {
        return Err(Error::Obligations);
    }
    let mut parents = Vec::new();
    for op in &plan.ops {
        match *op {
            Op::Open(tag, _) => parents.push(tag),
            Op::Close(..) => { let _ = parents.pop(); }
            Op::Literal(i, span) => {
                let slot = &plan.slots()[i];
                let check = obligations[i];
                if check.slot_key != slot.key.as_str()
                    || check.value_span != span
                    || parents.last() != Some(&check.parent)
                    || check.case_ref == [0; 32]
                    || obligations[..i].iter().any(|prior| prior.case_ref == check.case_ref)
                {
                    return Err(Error::Binding(i));
                }
            }
        }
    }
    Ok(())
}

/// The owner selects this entry point before decoding a declaration.
/// A failed required build has no fallback to the legacy packer.
pub fn compile(
    source: &str,
    declared: Option<&Contract<'_>>,
    reviewed: &Review<'_>,
) -> Result<Artifact, Error> {
    compile_with_plan(source, declared, reviewed).map(|(artifact, _)| artifact)
}

/// Keep the exact plan which produced the reviewed envelope. The owner
/// retains it privately for a later, independently authorized projection.
pub fn compile_with_plan(
    source: &str,
    declared: Option<&Contract<'_>>,
    reviewed: &Review<'_>,
) -> Result<(Artifact, Plan), Error> {
    let request = declared.ok_or(Error::MissingContract)?;
    let id = request.identity;
    if id != reviewed.contract.identity
        || id.source_revision == 0 || id.generated_revision == 0
        || [id.profile, id.scope, id.policy, id.source_digest].contains(&[0; 32])
    {
        return Err(Error::Identity);
    }
    if source.len() > 32768 || source != reviewed.original {
        return Err(Error::Source);
    }
    let checks = request.obligations;
    if !(1..=64).contains(&checks.len())
        || checks.iter().any(|c| c.slot_key.len() > 64)
        || checks != reviewed.contract.obligations
    {
        return Err(Error::Obligations);
    }
    let plan = crate::compile(source, id.syntax).map_err(Error::Template)?;
    check_slots(&plan, checks)?;
    let inner = pack(&plan, id.target, id.source_digest, id.policy);
    let actual = payload(&inner, id.target, &id.source_digest, &id.policy)
        .ok_or(Error::Output)?;
    if actual != reviewed.expected_payload {
        return Err(Error::Output);
    }

    let mut bytes = b"harw.frontend.required\0\x01".to_vec();
    bytes.extend_from_slice(&id.profile);
    bytes.extend_from_slice(&id.scope);
    bytes.extend_from_slice(&id.source_revision.to_be_bytes());
    bytes.extend_from_slice(&id.generated_revision.to_be_bytes());
    bytes.push(match id.syntax { Syntax::Jsx => 1, Syntax::Tsx => 2 });
    bytes.extend_from_slice(&inner);
    Ok((Artifact(bytes), plan))
}
