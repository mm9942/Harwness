//! Native owner boundary for closed templates. No package-supplied manifest,
//! untrusted FFI constructor, legacy fallback or implicit permission.
//! A host must bind Owner to its authenticated, current scope and checker store.
mod onboarding;
pub use onboarding::{IntroAdmission, check_onboarding_intro};

use harw_frontend_ir::Syntax;
use harw_frontend_ir::bundle::{
    Target,
    required::{self, Contract, Identity, Reference, Review},
};
use harw_types::ContentDigest;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict { Accepted, Rejected, Abstained }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub identity: Identity,
    pub compiler: Reference,
    pub artifact: Reference,
    pub checker: Reference,
}

#[derive(Clone, Copy, Debug)]
pub struct Receipt {
    pub stamp: Stamp,
    pub case_ref: Reference,
    pub verdict: Verdict,
}

pub struct Approved<'a> {
    pub review: Review<'a>,
    pub stamp: Stamp,
    pub receipts: &'a [Receipt],
}

/// Scope, target and latest source/output revisions come from this owner,
/// independently of the declaration. Implementations must fence the stamp
/// and current authority atomically with the effect. No default success.
pub trait Owner {
    fn approved(&self) -> Option<Approved<'_>>;
    fn publish_if_current(&self, stamp: Stamp, envelope: &[u8]) -> bool;
    fn render_if_current(&self, stamp: Stamp, target: Target, envelope: &[u8]) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Pin,
    Compiler(required::Error),
    Artifact,
    Evidence(usize),
    Stale,
}

fn digest(bytes: &[u8]) -> Reference { *ContentDigest::of(bytes).as_bytes() }

/// Bind the exact offline compiler and adapter sources, including version tags.
pub fn compiler_revision() -> Reference {
    let mut hash = blake3::Hasher::new_derive_key("harw.frontend.required.compiler.v1");
    for unit in [
        include_bytes!("../../../harw-frontend-ir/src/lib.rs").as_slice(),
        include_bytes!("../../../harw-frontend-ir/src/parse.rs").as_slice(),
        include_bytes!("../../../harw-frontend-ir/src/bundle.rs").as_slice(),
        include_bytes!("../../../harw-frontend-ir/src/bundle/required.rs").as_slice(),
        include_bytes!("../../../harw-frontend-ir/web/react.mjs").as_slice(),
        include_bytes!("offline_frontend.rs").as_slice(),
        include_bytes!("offline_frontend/onboarding.rs").as_slice(),
        include_bytes!("../../android/app/src/main/kotlin/dev/harw/mobile/FirstRunScreen.kt").as_slice(),
    ] {
        hash.update(&(unit.len() as u64).to_be_bytes());
        hash.update(unit);
    }
    *hash.finalize().as_bytes()
}

/// Canonical profile preimage. The profile field itself is excluded.
/// The independent owner pins this value before accepting declarations.
pub fn profile_reference(review: &Review<'_>, compiler: Reference) -> Reference {
    let identity = review.contract.identity;
    let mut hash = blake3::Hasher::new_derive_key("harw.frontend.required.profile.v1");
    hash.update(&compiler);
    hash.update(&identity.scope);
    hash.update(&identity.policy);
    hash.update(&identity.source_digest);
    hash.update(&identity.source_revision.to_be_bytes());
    hash.update(&identity.generated_revision.to_be_bytes());
    hash.update(&[match identity.syntax { Syntax::Jsx => 1, Syntax::Tsx => 2 }]);
    hash.update(&[match identity.target { Target::Html => 1, Target::ReactData => 2 }]);
    hash.update(&digest(review.expected_payload));
    hash.update(&(review.contract.obligations.len() as u64).to_be_bytes());
    for obligation in review.contract.obligations {
        for label in [obligation.slot_key, obligation.parent.html()] {
            hash.update(&(label.len() as u64).to_be_bytes());
            hash.update(label.as_bytes());
        }
        hash.update(&(obligation.value_span.start as u64).to_be_bytes());
        hash.update(&(obligation.value_span.end as u64).to_be_bytes());
        hash.update(&obligation.case_ref);
    }
    *hash.finalize().as_bytes()
}

impl Approved<'_> {
    fn checked(&self, source: &str, declared: Option<&Contract<'_>>)
        -> Result<required::Artifact, Error> {
        let stamp = self.stamp;
        if stamp.identity != self.review.contract.identity
            || stamp.compiler != compiler_revision() || stamp.checker == [0; 32]
            || source.len() > 32768 || digest(source.as_bytes()) != stamp.identity.source_digest
            || self.review.expected_payload.len() > 262144
            || self.review.contract.obligations.len() > 64
            || self.review.contract.obligations.iter().any(|case| case.slot_key.len() > 64)
            || profile_reference(&self.review, stamp.compiler) != stamp.identity.profile
        {
            return Err(Error::Pin);
        }
        let artifact = required::compile(source, declared, &self.review).map_err(Error::Compiler)?;
        if digest(artifact.as_bytes()) != stamp.artifact {
            return Err(Error::Artifact);
        }
        let obligations = self.review.contract.obligations;
        if self.receipts.len() != obligations.len() {
            return Err(Error::Evidence(self.receipts.len().min(obligations.len())));
        }
        for (i, (receipt, case)) in self.receipts.iter().zip(obligations).enumerate() {
            if receipt.stamp != stamp || receipt.case_ref != case.case_ref
                || receipt.verdict != Verdict::Accepted {
                return Err(Error::Evidence(i));
            }
        }
        Ok(artifact)
    }
}

/// Publishing requires independent acceptance of the compiled candidate.
pub fn publish(owner: &impl Owner, source: &str, declared: Option<&Contract<'_>>) -> Result<(), Error> {
    let approval = owner.approved().ok_or(Error::Unavailable)?;
    let artifact = approval.checked(source, declared)?;
    if !owner.publish_if_current(approval.stamp, artifact.as_bytes()) {
        return Err(Error::Stale);
    }
    Ok(())
}

/// Re-resolve from the host, never from the artifact. Exact re-compilation
/// verifies the entire envelope and rejects even a well-formed detached v1.
pub fn render(owner: &impl Owner, envelope: &[u8]) -> Result<(), Error> {
    let approval = owner.approved().ok_or(Error::Unavailable)?;
    let canonical = approval.checked(approval.review.original, Some(&approval.review.contract))?;
    if canonical.as_bytes() != envelope {
        return Err(Error::Artifact);
    }
    let stamp = approval.stamp;
    if !owner.render_if_current(stamp, stamp.identity.target, canonical.as_bytes()) {
        return Err(Error::Stale);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_frontend_ir::{Span, Tag, bundle::required::Obligation};
    use std::cell::Cell;

    const SOURCE: &str = r#"export default (<p><Text id="title">Ö</Text></p>);"#;
    const CASES: [Obligation<'static>; 1] = [Obligation {
        slot_key: "title", value_span: Span { start: 36, end: 38 },
        parent: Tag::Paragraph, case_ref: [5; 32],
    }];
    fn review(identity: Identity) -> Review<'static> {
        Review {
            contract: Contract { identity, obligations: &CASES },
            original: SOURCE, expected_payload: "<p>Ö</p>".as_bytes(),
        }
    }

    struct Fixture {
        stamp: Stamp,
        receipts: Vec<Receipt>,
        bytes: Vec<u8>,
        active: bool,
        granted: bool,
        effects: Cell<u32>,
    }
    fn fixture() -> Fixture {
        let mut identity = Identity {
            profile: [0; 32], scope: [2; 32], policy: [3; 32],
            source_digest: digest(SOURCE.as_bytes()), source_revision: 3, generated_revision: 4,
            syntax: Syntax::Jsx, target: Target::Html,
        };
        identity.profile = profile_reference(&review(identity), compiler_revision());
        let r = review(identity);
        let bytes = required::compile(SOURCE, Some(&r.contract), &r).unwrap().as_bytes().to_vec();
        let stamp = Stamp { identity, compiler: compiler_revision(), artifact: digest(&bytes), checker: [7;32] };
        let receipts = vec![Receipt { stamp, case_ref: CASES[0].case_ref, verdict: Verdict::Accepted }];
        Fixture { stamp, receipts, bytes, active: true, granted: true, effects: Cell::new(0) }
    }
    impl Owner for Fixture {
        fn approved(&self) -> Option<Approved<'_>> {
            self.active.then(|| Approved {
                stamp: self.stamp, review: review(self.stamp.identity), receipts: &self.receipts,
            })
        }
        fn publish_if_current(&self, stamp: Stamp, envelope: &[u8]) -> bool {
            if !self.granted || stamp != self.stamp || envelope != self.bytes.as_slice() { return false; }
            self.effects.set(self.effects.get() + 1);
            true
        }
        fn render_if_current(&self, stamp: Stamp, target: Target, envelope: &[u8]) -> bool {
            target == Target::Html && self.publish_if_current(stamp, envelope)
        }
    }

    #[test]
    fn exact_envelope_and_final_owner_are_mandatory() {
        let mut f = fixture();
        let r = review(f.stamp.identity);
        assert_eq!(publish(&f, SOURCE, None), Err(Error::Compiler(required::Error::MissingContract)));
        assert_eq!(publish(&f, SOURCE, Some(&r.contract)), Ok(()));
        assert_eq!(render(&f, &f.bytes), Ok(()));
        for i in 0..f.bytes.len() {
            let mut altered = f.bytes.clone();
            altered[i] ^= 1;
            assert_eq!(render(&f, &altered), Err(Error::Artifact));
        }
        assert_eq!(render(&f, &f.bytes[1..]), Err(Error::Artifact));
        f.granted = false;
        assert_eq!(publish(&f, SOURCE, Some(&r.contract)), Err(Error::Stale));
        assert_eq!(render(&f, &f.bytes), Err(Error::Stale));
        f.active = false;
        assert_eq!(render(&f, &f.bytes), Err(Error::Unavailable));
        assert_eq!(f.effects.get(), 2);
    }

    #[test]
    fn matching_request_and_review_cannot_rewrite_manifest() {
        let f = fixture();
        for change in 0..7 {
            let mut cases = CASES;
            let mut owner = f.approved().unwrap();
            match change {
                0 => cases[0].case_ref[0] ^= 1,
                1 => cases[0].slot_key = "renamed",
                2 => cases[0].parent = Tag::Heading,
                3 => cases[0].value_span.start += 1,
                4 => cases[0].value_span.end -= 1,
                5 => owner.review.expected_payload = b"unreviewed",
                _ => owner.stamp.compiler[0] ^= 1,
            }
            owner.review.contract.obligations = &cases;
            assert_eq!(owner.checked(SOURCE, Some(&owner.review.contract)).err(), Some(Error::Pin));
        }
    }

    #[test]
    fn receipts_do_not_transfer_across_cases_or_revisions() {
        let mut f = fixture();
        for change in 0..12 {
            let mut row = f.receipts[0];
            match change {
                0 => row.stamp.artifact[0] ^= 1,
                1 => row.stamp.checker[0] ^= 1,
                2 => row.stamp.compiler[0] ^= 1,
                3 => row.stamp.identity.source_revision += 1,
                4 => row.stamp.identity.generated_revision += 1,
                5 => row.stamp.identity.scope[0] ^= 1,
                6 => row.stamp.identity.profile[0] ^= 1,
                7 => row.stamp.identity.policy[0] ^= 1,
                8 => row.stamp.identity.target = Target::ReactData,
                9 => row.case_ref[0] ^= 1,
                10 => row.verdict = Verdict::Rejected,
                _ => row.verdict = Verdict::Abstained,
            };
            let original = std::mem::replace(&mut f.receipts[0], row);
            assert_eq!(render(&f, &f.bytes), Err(Error::Evidence(0)));
            f.receipts[0] = original;
        }
        f.receipts.clear();
        assert_eq!(render(&f, &f.bytes), Err(Error::Evidence(0)));
        f.stamp.artifact[0] ^= 1;
        assert_eq!(render(&f, &f.bytes), Err(Error::Artifact));
        f.stamp.identity.source_digest[0] ^= 1;
        assert_eq!(render(&f, &f.bytes), Err(Error::Pin));
        assert_eq!(f.effects.get(), 0);
    }
}
