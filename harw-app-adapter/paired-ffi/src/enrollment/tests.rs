use super::*;
use crate::node::Installation;
use crate::registry::AndroidCaller;
use aws_lc_rs::signature::{ML_DSA_65, ML_DSA_65_SIGNING, UnparsedPublicKey};
use std::cell::Cell;
fn key(seed: u8) -> PqdsaKeyPair {
    PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32]).unwrap()
}
fn decision(k: &PqdsaKeyPair) -> EnrollmentDecision {
    let member = Association {
        caller: AndroidCaller {
            uid: 10345,
            android_user: 0,
            package: "example.synthetic".into(),
            instance: [2; 32],
            current_certificate: [3; 32],
        },
        installation: Installation {
            partition: [4; 32],
            installation_key: node_key_fingerprint(k.public_key().as_ref()).unwrap(),
            signer: [6; 32],
            device: "device".into(),
            tenant: "tenant".into(),
            profile: "profile".into(),
            gateway: "gateway".into(),
            gateway_key: [7; 32],
            membership_revision: 10,
            host_epoch: 2,
        },
        member_node: harw_types::NodeId::try_from_str("enrolled-node").unwrap(),
        member_key: [8; 32],
        user: "owner".into(),
        revision: 1,
        intent_pin: [9; 32],
        recipient_pin: [10; 32],
    };
    let challenge = EnrollmentChallenge {
        association: member.companion_commitment().unwrap(),
        context: [11; 32],
        nonce: [12; 32],
    };
    EnrollmentDecision {
        member,
        challenge,
        review: challenge.review_binding().unwrap(),
        expires: SystemTime::now() + Duration::from_secs(20),
    }
}
#[test]
fn exact_challenge_signs_once_with_independent_claim() {
    let k = key(9);
    let d = decision(&k);
    let claimed = Cell::new(false);
    let mut claim = |x: &EnrollmentDecision| x == &d && !claimed.replace(true);
    let proof = sign_reviewed(&d, &k, || Some(d.clone()), &mut claim).unwrap();
    UnparsedPublicKey::new(&ML_DSA_65, k.public_key().as_ref())
        .verify(&d.challenge.transcript().unwrap(), &proof)
        .unwrap();
    assert!(sign_reviewed(&d, &k, || Some(d.clone()), &mut claim).is_none());
}
#[test]
fn wrong_key_foreign_review_and_post_claim_revocation_never_sign() {
    let k = key(9);
    let d = decision(&k);
    let foreign = key(8);
    assert!(
        sign_reviewed(
            &d,
            &foreign,
            || Some(d.clone()),
            |_| panic!("wrong key must not claim")
        )
        .is_none()
    );
    let mut changed = d.clone();
    changed.challenge.nonce = [99; 32];
    assert!(
        sign_reviewed(
            &d,
            &k,
            || Some(changed.clone()),
            |_| panic!("foreign review must not claim")
        )
        .is_none()
    );
    let reads = Cell::new(0);
    assert!(
        sign_reviewed(
            &d,
            &k,
            || {
                reads.set(reads.get() + 1);
                if reads.get() < 3 {
                    Some(d.clone())
                } else {
                    None
                }
            },
            |_| true
        )
        .is_none()
    );
    let mut stale = d.clone();
    stale.expires = SystemTime::UNIX_EPOCH;
    assert!(
        sign_reviewed(
            &stale,
            &k,
            || Some(stale.clone()),
            |_| panic!("expired review must not claim")
        )
        .is_none()
    );
}
