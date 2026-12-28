use super::*;
use crate::registry::AndroidCaller;
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
use secrecy::SecretBox;
use std::os::unix::fs::PermissionsExt;
struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "harw-installation-key-fixture-{}",
            harw_types::WorkId::new().as_str()
        ));
        std::fs::create_dir(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn wrapper(seed: u8) -> LocalHpkeDekWrapper {
    LocalHpkeDekWrapper::new(
        "installation/wrapper",
        1,
        CryptoPolicy::strongest(),
        SecretBox::new(vec![seed; 32].into_boxed_slice()),
    )
    .unwrap()
}
fn scope(w: &LocalHpkeDekWrapper) -> InstallationKeyScope {
    InstallationKeyScope {
        owner: [1; 32],
        partition: [2; 32],
        caller: AndroidCaller {
            uid: 10123,
            android_user: 0,
            package: "fixture.browser".into(),
            instance: [3; 32],
            current_certificate: [4; 32],
        },
        carrier_key: [5; 32],
        intent_pin: [6; 32],
        recipient_pin: [7; 32],
        wrap_pin: w.public_wrap_pin().unwrap(),
    }
}
#[test]
fn immutable_encrypted_key_can_reopen_only_the_exact_owner_installation_and_pin() {
    let dir = Temp::new();
    let w = wrapper(8);
    let s = scope(&w);
    let original = create_key(&dir.0, &w, &s, || Some(s.clone()), || true).unwrap();
    let pin = original.fingerprint();
    let public = original.public_key().to_vec();
    assert_ne!(pin, s.carrier_key);
    drop(original);
    let restored = open_key(&dir.0, &w, &s, pin, || Some(s.clone())).unwrap();
    assert_eq!(restored.public_key(), public);
    assert_eq!(restored.fingerprint(), pin);
    assert!(create_key(&dir.0, &w, &s, || Some(s.clone()), || true).is_none());
    assert!(open_key(&dir.0, &w, &s, [99; 32], || Some(s.clone())).is_none());
    let mut replacement = s.clone();
    replacement.caller.instance = [99; 32];
    assert!(open_key(&dir.0, &w, &replacement, pin, || Some(replacement.clone())).is_none());
    let other = wrapper(9);
    assert!(open_key(&dir.0, &other, &s, pin, || Some(s.clone())).is_none());
}
#[test]
fn missing_revoked_or_unapproved_custody_is_never_regenerated() {
    let dir = Temp::new();
    let w = wrapper(8);
    let s = scope(&w);
    assert!(open_key(&dir.0, &w, &s, [99; 32], || Some(s.clone())).is_none());
    assert!(create_key(&dir.0, &w, &s, || Some(s.clone()), || false).is_none());
    assert!(
        create_key(
            &dir.0,
            &w,
            &s,
            || None,
            || panic!("revoked scope must not claim")
        )
        .is_none()
    );
    let mut bad = s.clone();
    bad.wrap_pin = bad.intent_pin;
    assert!(
        create_key(
            &dir.0,
            &w,
            &bad,
            || Some(bad.clone()),
            || panic!("wrong wrapper must not claim")
        )
        .is_none()
    );
    let key = create_key(&dir.0, &w, &s, || Some(s.clone()), || true).unwrap();
    assert!(open_key(&dir.0, &w, &s, key.fingerprint(), || None).is_none());
    assert!(create_key(&dir.0, &w, &s, || Some(s.clone()), || true).is_none());
}

#[test]
fn reopened_native_key_proves_only_the_exact_review_and_never_repairs_corruption() {
    use crate::{node::Installation, registry::Association};
    use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
    use harw_protocol::app_adapter::companion::EnrollmentChallenge;
    use std::{
        cell::Cell,
        time::{Duration, SystemTime},
    };
    let dir = Temp::new();
    let w = wrapper(8);
    let s = scope(&w);
    let original = create_key(&dir.0, &w, &s, || Some(s.clone()), || true).unwrap();
    let pin = original.fingerprint();
    drop(original);
    let key = open_key(&dir.0, &w, &s, pin, || Some(s.clone())).unwrap();
    let member = Association {
        caller: s.caller.clone(),
        installation: Installation {
            partition: s.partition,
            installation_key: pin,
            signer: [21; 32],
            device: "device".into(),
            tenant: "tenant".into(),
            profile: "profile".into(),
            gateway: "gateway".into(),
            gateway_key: [22; 32],
            membership_revision: 1,
            host_epoch: 1,
        },
        member_node: harw_types::NodeId::try_from_str("phone-fixture").unwrap(),
        member_key: s.carrier_key,
        user: "owner".into(),
        revision: 1,
        intent_pin: s.intent_pin,
        recipient_pin: s.recipient_pin,
    };
    let challenge = EnrollmentChallenge {
        association: member.companion_commitment().unwrap(),
        context: [23; 32],
        nonce: [24; 32],
    };
    let review = EnrollmentDecision {
        member,
        challenge,
        review: challenge.review_binding().unwrap(),
        expires: SystemTime::now() + Duration::from_secs(20),
    };
    let spent = Cell::new(false);
    let signature = key
        .sign_enrollment(
            &review,
            || Some(s.clone()),
            || Some(review.clone()),
            |_| !spent.replace(true),
        )
        .unwrap();
    assert!(
        UnparsedPublicKey::new(&ML_DSA_65, key.public_key())
            .verify(&challenge.transcript().unwrap(), &signature)
            .is_ok()
    );
    assert!(
        key.sign_enrollment(
            &review,
            || Some(s.clone()),
            || Some(review.clone()),
            |_| !spent.replace(true)
        )
        .is_none()
    );
    let mut other = review.clone();
    other.member.caller.instance = [99; 32];
    assert!(
        key.sign_enrollment(
            &other,
            || Some(s.clone()),
            || Some(other.clone()),
            |_| panic!("foreign installation must not consume review")
        )
        .is_none()
    );
    drop(key);
    let row_file = std::fs::read_dir(dir.0.join("records"))
        .unwrap()
        .find_map(|e| {
            let p = e.ok()?.path();
            p.is_file().then_some(p)
        })
        .unwrap();
    std::fs::write(&row_file, b"synthetic corrupt record").unwrap();
    assert!(open_key(&dir.0, &w, &s, pin, || Some(s.clone())).is_none());
    assert!(create_key(&dir.0, &w, &s, || Some(s.clone()), || true).is_none());
    assert_eq!(
        std::fs::read(&row_file).unwrap(),
        b"synthetic corrupt record"
    );
}
