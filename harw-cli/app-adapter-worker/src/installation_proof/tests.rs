use super::*;
use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use std::cell::Cell;
fn key(seed: u8) -> PqdsaKeyPair {
    PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32]).unwrap()
}
fn association(k: &PqdsaKeyPair) -> Association {
    Association {
        gateway: "gateway".into(),
        gateway_key: [1; 32],
        profile: "default".into(),
        host_epoch: 1,
        tenant: "tenant".into(),
        user: "owner".into(),
        member_node: "phone".into(),
        member_key: [2; 32],
        device: "device".into(),
        membership_revision: 2,
        package: "test.reader".into(),
        uid: 10001,
        android_user: 0,
        instance: [3; 32],
        current_certificate: [4; 32],
        signer: [5; 32],
        installation_key: node_key_fingerprint(k.public_key().as_ref()).unwrap(),
        partition: [6; 32],
        revision: 3,
        intent_pin: [7; 32],
        recipient_pin: [8; 32],
    }
}
fn sign(k: &PqdsaKeyPair, transcript: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; ML_DSA_65_SIGNATURE_LEN];
    assert_eq!(k.sign(transcript, &mut bytes).unwrap(), bytes.len());
    bytes
}
fn pending(a: &Association, k: &PqdsaKeyPair) -> PendingInstallationProof {
    PendingInstallationProof::issue(a.clone(), k.public_key().as_ref().to_vec(), [9; 32], || {
        Some(a.clone())
    })
    .unwrap()
}
#[test]
fn proof_is_exact_single_attempt_and_bound_to_fresh_challenge() {
    let k = key(9);
    let a = association(&k);
    let p = pending(&a, &k);
    let other = pending(&a, &k);
    assert_ne!(p.review_binding(), other.review_binding());
    let signed = sign(&k, &p.transcript());
    assert!(other.verify(&signed, || Some(a.clone())).is_err());
    let verified = p.verify(&signed, || Some(a.clone())).unwrap();
    assert_eq!(verified.association().commitment(), a.commitment());
    assert_eq!(verified.public_key(), k.public_key().as_ref());
}
#[test]
fn no_wrong_key_or_stale_or_missing_registry() {
    let k = key(9);
    let a = association(&k);
    let foreign = key(8);
    assert!(
        PendingInstallationProof::issue(
            a.clone(),
            foreign.public_key().as_ref().to_vec(),
            [9; 32],
            || Some(a.clone())
        )
        .is_err()
    );
    assert!(
        PendingInstallationProof::issue(
            a.clone(),
            k.public_key().as_ref().to_vec(),
            [0; 32],
            || Some(a.clone())
        )
        .is_err()
    );
    let p = pending(&a, &k);
    let signed = sign(&foreign, &p.transcript());
    assert!(p.verify(&signed, || Some(a.clone())).is_err());
    let p = pending(&a, &k);
    let signed = sign(&k, &p.transcript());
    let calls = Cell::new(0);
    assert!(
        p.verify(&signed, || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Some(a.clone())
            } else {
                None
            }
        })
        .is_err()
    );
    let p = pending(&a, &k);
    let signed = sign(&k, &p.transcript());
    let mut replacement = a.clone();
    replacement.instance = [99; 32];
    assert!(p.verify(&signed, || Some(replacement.clone())).is_err());
}
