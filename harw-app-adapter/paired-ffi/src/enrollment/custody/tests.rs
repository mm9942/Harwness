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

#[test]
fn native_pre_wrapper_binding_and_key_material_are_domain_separated_and_restorable() {
    let domain = InstallationWrappingContext::from_scope(&scope(&wrapper(8)));
    let binding = domain.binding_hex().unwrap();
    assert_eq!(binding.len(), 64);
    assert!(
        binding
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    let seed = || SecretBox::new(vec![42; 32].into_boxed_slice());
    let prepared = domain
        .prepare_wrapper(seed(), || Some(domain.clone()))
        .unwrap();
    let pin = prepared.scope().wrap_pin;
    assert_ne!(pin, domain.carrier_key);
    let restored = domain
        .restore_wrapper(seed(), pin, || Some(domain.clone()))
        .unwrap();
    assert!(restored.scope() == prepared.scope());
    assert_eq!(restored.public_key(), prepared.public_key());
    assert!(
        domain
            .restore_wrapper(seed(), [99; 32], || Some(domain.clone()))
            .is_none()
    );
    let mut other = domain.clone();
    other.caller.instance = [99; 32];
    assert_ne!(other.binding_hex(), Some(binding));
    let changed = other
        .prepare_wrapper(seed(), || Some(other.clone()))
        .unwrap();
    assert_ne!(changed.scope().wrap_pin, pin);
    assert_ne!(changed.public_key(), prepared.public_key());
    assert!(
        domain
            .prepare_wrapper(seed(), || Some(other.clone()))
            .is_none()
    );
    let mut invalid = domain.clone();
    invalid.partition = [0; 32];
    assert!(invalid.binding_hex().is_none());
    let dir = Temp::new();
    let s = prepared.scope().clone();
    let installed = prepared
        .create_installation(&dir.0, || Some(s.clone()), || true)
        .unwrap();
    let original = installed.fingerprint();
    drop(installed);
    assert_eq!(
        restored
            .open_installation(&dir.0, original, || Some(s.clone()))
            .unwrap()
            .fingerprint(),
        original
    );
    assert!(
        changed
            .open_installation(&dir.0, original, || Some(s.clone()))
            .is_none()
    );
}

#[test]
fn platform_wrapping_callback_is_one_use_and_native_pin_stays_authoritative() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    struct Owner {
        state: Mutex<Option<WrappingOwnerState>>,
        claims: AtomicUsize,
    }
    impl CurrentWrappingOwner for Owner {
        fn current(&self) -> Option<WrappingOwnerState> {
            self.state.lock().ok()?.clone()
        }
        fn claim_create(&self, _: &InstallationWrappingContext) -> bool {
            self.claims.fetch_add(1, Ordering::SeqCst) == 0
        }
    }
    struct Disk {
        seed: Mutex<Option<Vec<u8>>>,
        retained: Mutex<Option<Arc<EnrollmentWrappingPermit>>>,
        revoke: bool,
        duplicate: bool,
        owner: Arc<Owner>,
    }
    impl EnrollmentWrappingStorage for Disk {
        fn create_once(
            &self,
            permit: Arc<EnrollmentWrappingPermit>,
        ) -> Result<(), EnrollmentWrappingError> {
            assert!(permit.current());
            assert!(permit.claim_create());
            assert!(!permit.claim_create());
            assert_eq!(permit.binding().len(), 64);
            let mut slot = self.seed.lock().unwrap();
            assert!(slot.is_none());
            *slot = Some(vec![42; 32]);
            Ok(())
        }
        fn recover(
            &self,
            permit: Arc<EnrollmentWrappingPermit>,
            sink: Arc<EnrollmentWrappingSeedSink>,
        ) -> Result<(), EnrollmentWrappingError> {
            assert!(permit.current());
            sink.receive(self.seed.lock().unwrap().clone().unwrap())?;
            if self.duplicate {
                assert!(sink.receive(vec![43; 32]).is_err());
            }
            *self.retained.lock().unwrap() = Some(permit);
            if self.revoke {
                *self.owner.state.lock().unwrap() = None;
            }
            Ok(())
        }
    }
    let context = InstallationWrappingContext::from_scope(&scope(&wrapper(8)));
    let owner = Arc::new(Owner {
        state: Mutex::new(Some(WrappingOwnerState {
            context: context.clone(),
            expected_wrap_pin: None,
        })),
        claims: AtomicUsize::new(0),
    });
    let disk = Disk {
        seed: Mutex::new(None),
        retained: Mutex::new(None),
        revoke: false,
        duplicate: false,
        owner: owner.clone(),
    };
    let created = prepare_platform_wrapping(&disk, owner.clone(), WrappingLoad::Create).unwrap();
    let pin = created.scope().wrap_pin;
    let retained = disk.retained.lock().unwrap().clone().unwrap();
    assert!(!retained.current());
    assert!(!retained.claim_create());
    assert_eq!(owner.claims.load(Ordering::SeqCst), 1);
    *owner.state.lock().unwrap() = Some(WrappingOwnerState {
        context: context.clone(),
        expected_wrap_pin: Some(pin),
    });
    let restored = prepare_platform_wrapping(&disk, owner.clone(), WrappingLoad::Restore).unwrap();
    assert_eq!(restored.public_key(), created.public_key());
    assert!(prepare_platform_wrapping(&disk, owner.clone(), WrappingLoad::Create).is_none());
    *owner.state.lock().unwrap() = Some(WrappingOwnerState {
        context: context.clone(),
        expected_wrap_pin: Some([99; 32]),
    });
    assert!(prepare_platform_wrapping(&disk, owner.clone(), WrappingLoad::Restore).is_none());
    *owner.state.lock().unwrap() = Some(WrappingOwnerState {
        context,
        expected_wrap_pin: Some(pin),
    });
    let duplicate = Disk {
        seed: Mutex::new(Some(vec![42; 32])),
        retained: Mutex::new(None),
        revoke: false,
        duplicate: true,
        owner: owner.clone(),
    };
    assert!(prepare_platform_wrapping(&duplicate, owner.clone(), WrappingLoad::Restore).is_none());
    let revoked = Disk {
        seed: Mutex::new(Some(vec![42; 32])),
        retained: Mutex::new(None),
        revoke: true,
        duplicate: false,
        owner: owner.clone(),
    };
    assert!(prepare_platform_wrapping(&revoked, owner.clone(), WrappingLoad::Restore).is_none());
    assert_eq!(owner.claims.load(Ordering::SeqCst), 1);
}

#[test]
fn durable_wrapping_review_claim_and_pin_survive_reopen_without_rearming() {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, SystemTime},
    };
    struct Owner {
        context: Mutex<Option<InstallationWrappingContext>>,
        approval: Mutex<Option<WrappingCreateApproval>>,
        installation: Mutex<Option<InstallationCreateApproval>>,
    }
    impl CurrentWrappingReviewSource for Owner {
        fn context(&self) -> Option<InstallationWrappingContext> {
            self.context.lock().ok()?.clone()
        }
        fn approved_create(&self) -> Option<WrappingCreateApproval> {
            self.approval.lock().ok()?.clone()
        }
        fn approved_installation_create(&self) -> Option<InstallationCreateApproval> {
            self.installation.lock().ok()?.clone()
        }
    }
    let root = Temp::new();
    let context = InstallationWrappingContext::from_scope(&scope(&wrapper(8)));
    let approval = WrappingCreateApproval {
        binding: context.binding_hex().unwrap(),
        review: [88; 32],
        expires: SystemTime::now() + Duration::from_secs(20),
    };
    let source = Arc::new(Owner {
        context: Mutex::new(Some(context.clone())),
        approval: Mutex::new(None),
        installation: Mutex::new(None),
    });
    assert!(DurableWrappingOwner::begin_reviewed(&root.0, source.clone()).is_none());
    *source.approval.lock().unwrap() = Some(approval.clone());
    let ledger = DurableWrappingOwner::begin_reviewed(&root.0, source.clone()).unwrap();
    assert!(DurableWrappingOwner::begin_reviewed(&root.0, source.clone()).is_none());
    let second = DurableWrappingOwner::open_existing(&root.0, source.clone()).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let claimed = std::thread::scope(|s| {
        let first = s.spawn(|| {
            barrier.wait();
            ledger.claim_create(&context)
        });
        let other = s.spawn(|| {
            barrier.wait();
            second.claim_create(&context)
        });
        [first.join().unwrap(), other.join().unwrap()]
            .into_iter()
            .filter(|x| *x)
            .count()
    });
    assert_eq!(claimed, 1);
    drop(ledger);
    drop(second);
    let reopened = DurableWrappingOwner::open_existing(&root.0, source.clone()).unwrap();
    assert!(!reopened.claim_create(&context));
    let prepared = context
        .prepare_wrapper(SecretBox::new(vec![42; 32].into_boxed_slice()), || {
            Some(context.clone())
        })
        .unwrap();
    let pin = prepared.scope().wrap_pin;
    assert!(reopened.commit_wrapper(&prepared));
    assert!(!reopened.commit_wrapper(&prepared));
    drop(reopened);
    *source.approval.lock().unwrap() = None;
    let restored = DurableWrappingOwner::open_existing(&root.0, source.clone()).unwrap();
    assert_eq!(restored.current().unwrap().expected_wrap_pin, Some(pin));
    assert!(!restored.claim_create(&context));
    assert!(restored.create_installation(&prepared).is_none());
    *source.installation.lock().unwrap() = Some(InstallationCreateApproval {
        binding: context.binding_hex().unwrap(),
        wrap_pin: pin,
        review: approval.review,
        expires: approval.expires,
    });
    assert!(restored.create_installation(&prepared).is_none());
    *source.installation.lock().unwrap() = Some(InstallationCreateApproval {
        binding: context.binding_hex().unwrap(),
        wrap_pin: pin,
        review: [89; 32],
        expires: SystemTime::now() + Duration::from_secs(20),
    });
    let key = restored.create_installation(&prepared).unwrap();
    let installation_pin = key.fingerprint();
    drop(key);
    assert!(restored.create_installation(&prepared).is_none());
    *source.installation.lock().unwrap() = None;
    assert_eq!(
        restored.expected_installation_pin(&prepared),
        Some(installation_pin)
    );
    assert_eq!(
        restored.open_installation(&prepared).unwrap().fingerprint(),
        installation_pin
    );

    let mut foreign = context.clone();
    foreign.caller.instance = [99; 32];
    *source.context.lock().unwrap() = Some(foreign);
    assert!(restored.current().is_none());
    assert!(restored.open_installation(&prepared).is_none());
    assert!(DurableWrappingOwner::open_existing(&root.0, source.clone()).is_none());
    assert!(restored.retire());
    *source.context.lock().unwrap() = Some(context);
    *source.approval.lock().unwrap() = Some(approval);
    assert!(restored.current().is_none());
    assert!(DurableWrappingOwner::begin_reviewed(&root.0, source.clone()).is_none());
}
