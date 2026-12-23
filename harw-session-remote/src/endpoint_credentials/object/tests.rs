use core::num::{NonZeroU32, NonZeroU64};
use std::{
    cell::Cell,
    fs,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::Path,
    sync::Arc,
};

use crypt_guard::pq_hpke::{Kem, RecipientKeyPair};
use harw_protocol::e2ee::{
    SealedControlFrame, SealedControlHeader,
    credential::{EndpointPurposes, EndpointRole, SignedEndpointCredential},
    object::{
        SEALED_OBJECT_HEADER_BYTES, SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES,
        SEALED_OBJECT_WRAP_BYTES,
    },
};
use harw_types::NodeId;

use super::*;
use crate::endpoint_credentials::{
    EndpointEnrollment, EndpointIssue, EndpointIssuer, EndpointIssuerPin, EndpointScope,
    SealedDeliveryLedger, SealedMessageKey, authenticate_sealed_control, prepare_sealed_control,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Opened = Result<(String, Zeroizing<Vec<u8>>), SealedDeliveryError>;

const PROTOCOL: SealedObjectProtocol = SealedObjectProtocol(());
const CHUNK: usize = SEALED_OBJECT_CHUNK_BYTES as usize;
const NOW: u64 = 121;
const EXPIRES: u64 = 160;
const NAME: &str = "report.pdf";
const SENDER_SEED: [u8; 32] = [0x22; 32];
const FIRST: Target = Target {
    name: "parent",
    seed: 0x42,
};
const SECOND: Target = Target {
    name: "reviewer",
    seed: 0x43,
};
const WRAPS_AT: usize = SEALED_OBJECT_HEADER_BYTES
    + SEALED_OBJECT_ENCAPSULATION_BYTES
    + SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES
    + 1;

#[derive(Clone, Copy)]
struct Target {
    name: &'static str,
    seed: u8,
}

const fn scope() -> EndpointScope<'static> {
    EndpointScope {
        deployment: "deployment",
        tenant: "tenant",
        plane: SealedControlPlane::AgentInternal,
    }
}

fn issuer() -> TestResult<EndpointIssuer> {
    Ok(EndpointIssuer::from_seed(
        scope(),
        "credential-issuer",
        NonZeroU32::MIN,
        &[0x11; 32],
    )?)
}

fn credential(
    name: &str,
    role: EndpointRole,
    signing_seed: [u8; 32],
    recipient_seed: u8,
    purposes: u8,
) -> TestResult<Vec<u8>> {
    let signer = SealedMessageSigner::from_seed(NonZeroU32::MIN, &signing_seed)?;
    let pair = pair(recipient_seed)?;
    Ok(issuer()?.issue(&EndpointIssue {
        logical_id: name,
        node_id: &NodeId::try_from_str(&format!("{name}-node"))?,
        transport_fingerprint: *ContentDigest::of(name.as_bytes()).as_bytes(),
        role,
        recipient_version: NonZeroU32::MIN,
        recipient_public_key: pair.public_key().as_bytes(),
        signing_version: NonZeroU32::MIN,
        signing_public_key: signer.public_key(),
        purposes: EndpointPurposes::from_bits(purposes).map_err(|_| "purpose bits")?,
        not_before_ms: 100,
        not_after_ms: 200,
        enrollment_revision: NonZeroU64::MIN,
        policy_revision: NonZeroU64::MIN,
        serial: NonZeroU64::MIN,
    })?)
}

fn pair(seed: u8) -> TestResult<RecipientKeyPair> {
    Ok(derive_recipient_key_pair(Kem::MlKem1024P384, &[seed; 32])?)
}

fn sender_wire(purposes: u8) -> TestResult<Vec<u8>> {
    let role = EndpointRole::Runtime {
        instance: "child-runtime".into(),
        work_id: "work".into(),
        attempt: 1,
        owner_epoch: 5,
    };
    credential("child", role, SENDER_SEED, 0x41, purposes)
}

fn target_wire(target: Target, purposes: u8) -> TestResult<Vec<u8>> {
    let role = EndpointRole::Owner { epoch: 5 };
    credential(target.name, role, [target.seed; 32], target.seed, purposes)
}

fn verify(wire: &[u8], purpose: EndpointUse) -> TestResult<VerifiedEndpointCredential<'_>> {
    let signed = SignedEndpointCredential::decode(wire).map_err(|_| "credential shape")?;
    let credential = signed.credential();
    let issuer = issuer()?;
    let pin = EndpointIssuerPin::from_public_key(
        scope(),
        "credential-issuer",
        NonZeroU32::MIN,
        issuer.public_key(),
    )?;
    Ok(pin.verify(
        wire,
        &EndpointEnrollment {
            scope: scope(),
            credential_digest: signed.digest(),
            logical_id: &credential.logical_id,
            node_id: &NodeId::try_from_str(&credential.node_id)?,
            transport_fingerprint: credential.transport_fingerprint,
            role: &credential.role,
            recipient_version: NonZeroU32::MIN,
            signing_version: NonZeroU32::MIN,
            enrollment_revision: 1,
            policy_revision: 1,
            valid_until_ms: 175,
        },
        purpose,
        120,
    )?)
}

/// Both credentials of one recipient with the context of its current grant.
struct Grant<'w> {
    sender: VerifiedEndpointCredential<'w>,
    recipient: VerifiedEndpointCredential<'w>,
    context: SealedControlContext<'static>,
}

impl<'w> Grant<'w> {
    fn new(sender: &'w [u8], recipient: &'w [u8], purpose: EndpointUse) -> TestResult<Self> {
        let sender = verify(sender, purpose)?;
        let recipient = verify(recipient, purpose)?;
        let context = SealedControlContext {
            context_id: [0x70; 32],
            plane: SealedControlPlane::AgentInternal,
            deployment: "deployment",
            tenant: "tenant",
            workspace: "workspace",
            channel: SEALED_OBJECT_CHANNEL,
            operation: SEALED_OBJECT_OPERATION,
            sender_credential: sender.digest,
            recipient_credential: recipient.digest,
            sender_signing_version: NonZeroU32::MIN,
            recipient_kem_version: NonZeroU32::MIN,
            grant_revision: NonZeroU64::MIN,
            policy_revision: NonZeroU64::MIN,
            fence: ControlFence::Work {
                work_id: "work",
                attempt: NonZeroU32::MIN,
                owner_epoch: NonZeroU64::new(5).ok_or("owner epoch")?,
            },
        };
        Ok(Self {
            sender,
            recipient,
            context,
        })
    }

    fn object(sender: &'w [u8], recipient: &'w [u8]) -> TestResult<Self> {
        Self::new(sender, recipient, EndpointUse::SealedObject)
    }

    fn admission(&self) -> SealedObjectAdmission<'_> {
        SealedObjectAdmission {
            sender: &self.sender,
            recipient: &self.recipient,
            context: &self.context,
        }
    }

    fn authenticate<'a>(
        &'a self,
        wire: &'a [u8],
    ) -> Result<AuthenticatedSealedObject<'a>, EndpointCredentialError> {
        authenticate_sealed_object(&PROTOCOL, wire, &self.admission(), NOW)
    }
}

fn signer() -> TestResult<SealedMessageSigner> {
    Ok(SealedMessageSigner::from_seed(
        NonZeroU32::MIN,
        &SENDER_SEED,
    )?)
}

fn key(target: Target) -> TestResult<SealedRecipientKey> {
    Ok(SealedRecipientKey::from_seed(
        NonZeroU32::MIN,
        &[target.seed; 32],
    )?)
}

fn content(len: usize) -> Vec<u8> {
    (0_u8..251).cycle().take(len).collect()
}

const fn allocation(version: u64) -> SealedObjectAllocation {
    SealedObjectAllocation {
        object_id: [0x99; 16],
        version,
        issued_at_ms: 115,
        expires_at_ms: EXPIRES,
    }
}

fn seal(admissions: &[SealedObjectAdmission<'_>], plaintext: &[u8]) -> TestResult<SealedObject> {
    Ok(seal_object(
        &PROTOCOL,
        admissions,
        &allocation(1),
        &signer()?,
        NAME,
        plaintext,
        NOW,
        || true,
    )?)
}

/// Sign a changed body with the real sender key, to reach the inner checks.
fn resign(manifest: &[u8], change: impl FnOnce(&mut Vec<u8>)) -> TestResult<Vec<u8>> {
    let mut body = SealedObjectManifest::decode(manifest)
        .map_err(|_| "manifest shape")?
        .body()
        .to_vec();
    change(&mut body);
    let signature = signer()?.sign(&SealedObjectManifest::signature_transcript(&body))?;
    body.extend_from_slice(&signature);
    Ok(body)
}

fn open_chunks(
    object: &AuthenticatedSealedObject<'_>,
    key: &SealedRecipientKey,
    chunks: &[Vec<u8>],
) -> Opened {
    object.open(
        key,
        |index| {
            usize::try_from(index)
                .ok()
                .and_then(|index| chunks.get(index).cloned())
                .ok_or(SealedDeliveryError::Storage)
        },
        &|| Some(NOW),
        &|| true,
    )
}

fn private_dir(path: &Path) -> TestResult {
    Ok(fs::DirBuilder::new().mode(0o700).create(path)?)
}

fn file_names(path: &Path) -> TestResult<Vec<String>> {
    let mut names = fs::read_dir(path)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    names.sort();
    Ok(names)
}

fn stage_all(
    store: &SealedObjectStore,
    object: &AuthenticatedSealedObject<'_>,
    chunks: &[Vec<u8>],
) -> Result<(), SealedDeliveryError> {
    store.stage_manifest(object)?;
    for (index, chunk) in (0..).zip(chunks) {
        store.stage_chunk(object, index, chunk)?;
    }
    Ok(())
}

#[test]
fn nothing_is_admitted_without_a_recorded_review() {
    assert_eq!(
        SealedObjectProtocol::reviewed().err(),
        Some(EndpointCredentialError::NotAdmitted)
    );
}

#[test]
fn every_admitted_recipient_opens_the_same_object() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let targets = [
        target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?,
        target_wire(SECOND, EndpointPurposes::SEALED_OBJECT)?,
    ];
    let first = Grant::object(&sender, &targets[0])?;
    let second = Grant::object(&sender, &targets[1])?;
    for len in [1, CHUNK, CHUNK + 1] {
        let plaintext = content(len);
        let object = seal(&[first.admission(), second.admission()], &plaintext)?;
        assert_eq!(object.chunks().len(), len.div_ceil(CHUNK));
        for (grant, target) in [(&first, FIRST), (&second, SECOND)] {
            let authenticated = grant.authenticate(object.manifest())?;
            let (name, opened) = open_chunks(&authenticated, &key(target)?, object.chunks())?;
            assert_eq!(name, NAME);
            assert_eq!(opened.as_slice(), plaintext);
        }
        // A key of another recipient is refused before it is used.
        assert_eq!(
            open_chunks(
                &first.authenticate(object.manifest())?,
                &key(SECOND)?,
                object.chunks()
            )
            .err(),
            Some(SealedDeliveryError::NotAdmitted)
        );
    }
    // One object for one recipient does not admit the other one.
    let object = seal(&[first.admission()], b"content")?;
    assert_eq!(
        second.authenticate(object.manifest()).err(),
        Some(EndpointCredentialError::NotAdmitted)
    );
    Ok(())
}

#[test]
fn sealing_refuses_wrong_recipients_sizes_names_and_signers() -> TestResult {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    struct Unused;
    impl SealedMessageKey for Unused {
        fn sign(&self, _: &[u8]) -> Option<Vec<u8>> {
            None
        }
    }

    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let local = signer()?;
    let attempt = |admissions: &[SealedObjectAdmission<'_>],
                   signer: &SealedMessageSigner,
                   name: &str,
                   plaintext: &[u8]| {
        let allocation = allocation(1);
        seal_object(
            &PROTOCOL,
            admissions,
            &allocation,
            signer,
            name,
            plaintext,
            NOW,
            || true,
        )
        .err()
    };
    assert_eq!(attempt(&[grant.admission()], &local, NAME, b"x"), None);
    assert_eq!(attempt(&[], &local, NAME, b"x"), Some(NotAdmitted));
    assert_eq!(
        attempt(&[grant.admission(), grant.admission()], &local, NAME, b"x"),
        Some(NotAdmitted)
    );
    assert_eq!(
        attempt(&[grant.admission()], &local, NAME, b""),
        Some(Invalid)
    );
    let oversize = vec![0; usize::try_from(MAX_SEALED_OBJECT_BYTES)? + 1];
    assert_eq!(
        attempt(&[grant.admission()], &local, NAME, &oversize),
        Some(Invalid)
    );
    assert_eq!(
        attempt(&[grant.admission()], &local, "../report.pdf", b"x"),
        Some(Invalid)
    );
    let other = SealedMessageSigner::from_seed(NonZeroU32::MIN, &[0x33; 32])?;
    assert_eq!(
        attempt(&[grant.admission()], &other, NAME, b"x"),
        Some(NotAdmitted)
    );
    // The key service does not know this transcript, even with the right key.
    let service = SealedMessageSigner::from_service(
        NonZeroU32::MIN,
        local.public_key().try_into()?,
        Arc::new(Unused),
    )?;
    assert_eq!(
        attempt(&[grant.admission()], &service, NAME, b"x"),
        Some(NotAdmitted)
    );
    Ok(())
}

#[test]
fn a_grant_withdrawn_while_sealing_releases_nothing() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    // Once at the start, before each of two chunks and before the signature.
    for allowed in 0_u32..4 {
        let left = Cell::new(allowed);
        let result = seal_object(
            &PROTOCOL,
            &[grant.admission()],
            &allocation(1),
            &signer()?,
            NAME,
            &content(CHUNK + 1),
            NOW,
            || {
                let remaining = left.get();
                left.set(remaining.saturating_sub(1));
                remaining > 0
            },
        );
        assert_eq!(result.err(), Some(EndpointCredentialError::NotAdmitted));
    }
    Ok(())
}

#[test]
fn credentials_without_the_object_purpose_are_refused() -> TestResult {
    let control = sender_wire(EndpointPurposes::SEALED_CONTROL)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    assert!(verify(&control, EndpointUse::SealedObject).is_err());
    assert!(verify(&target, EndpointUse::SealedControl).is_err());
    // A credential resolved for control messages cannot stand in for objects.
    let both = EndpointPurposes::SEALED_CONTROL | EndpointPurposes::SEALED_OBJECT;
    let sender = sender_wire(both)?;
    let target = target_wire(FIRST, both)?;
    let grant = Grant::new(&sender, &target, EndpointUse::SealedControl)?;
    assert!(seal(&[grant.admission()], b"content").is_err());
    assert!(key(FIRST)?.object_private_key(&grant.recipient).is_none());
    Ok(())
}

#[test]
fn a_changed_admission_is_refused() -> TestResult {
    type Change = fn(&mut SealedControlContext<'static>);
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let object = seal(&[Grant::object(&sender, &target)?.admission()], b"content")?;
    let changes: [Change; 9] = [
        |context| context.tenant = "other",
        |context| context.deployment = "other",
        |context| context.workspace = "other",
        |context| context.channel = "child-info",
        |context| context.operation = "other",
        |context| context.context_id = [0x71; 32],
        |context| context.sender_signing_version = NonZeroU32::MAX,
        |context| context.recipient_kem_version = NonZeroU32::MAX,
        |context| {
            context.fence = ControlFence::Work {
                work_id: "work",
                attempt: NonZeroU32::MAX,
                owner_epoch: NonZeroU64::MIN,
            };
        },
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut grant = Grant::object(&sender, &target)?;
        change(&mut grant.context);
        assert_eq!(
            grant.authenticate(object.manifest()).err(),
            Some(EndpointCredentialError::NotAdmitted),
            "{index}"
        );
    }
    // Local policy itself must name the object channel, operation and work.
    for index in [0, 1, 3, 4, 6, 7, 8] {
        let mut grant = Grant::object(&sender, &target)?;
        changes[index](&mut grant.context);
        assert!(seal(&[grant.admission()], b"content").is_err());
    }
    Ok(())
}

#[test]
fn expiry_is_exclusive_at_every_check() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let object = seal(&[grant.admission()], b"content")?;
    let at = |now| {
        authenticate_sealed_object(&PROTOCOL, object.manifest(), &grant.admission(), now).err()
    };
    assert_eq!(at(EXPIRES - 1), None);
    assert_eq!(at(EXPIRES), Some(EndpointCredentialError::NotAdmitted));
    assert_eq!(at(115), None);
    assert_eq!(at(114), Some(EndpointCredentialError::NotAdmitted));

    let authenticated = grant.authenticate(object.manifest())?;
    let key = key(FIRST)?;
    let open_at = |now: Option<u64>| {
        authenticated
            .open(&key, |_| Ok(object.chunks()[0].clone()), &|| now, &|| true)
            .err()
    };
    assert_eq!(open_at(Some(EXPIRES - 1)), None);
    assert_eq!(
        open_at(Some(EXPIRES)),
        Some(SealedDeliveryError::NotAdmitted)
    );
    assert_eq!(open_at(None), Some(SealedDeliveryError::NotAdmitted));
    // A lifetime past a credential's own end cannot be sealed.
    let long = SealedObjectAllocation {
        expires_at_ms: 201,
        ..allocation(1)
    };
    assert!(
        seal_object(
            &PROTOCOL,
            &[grant.admission()],
            &long,
            &signer()?,
            NAME,
            b"content",
            NOW,
            || true
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn every_changed_part_of_the_manifest_is_refused() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let object = seal(&[grant.admission()], b"content")?;
    let body_len = WRAPS_AT + 64 + SEALED_OBJECT_WRAP_BYTES + 32;
    let object_id = 9;
    let encapsulation = SEALED_OBJECT_HEADER_BYTES;
    let metadata = SEALED_OBJECT_HEADER_BYTES + SEALED_OBJECT_ENCAPSULATION_BYTES;
    let wrapped_seed = WRAPS_AT + 64 + SEALED_OBJECT_WRAP_BYTES - 1;
    let chunk_digest = body_len - 1;
    let inner = [
        object_id,
        encapsulation,
        metadata,
        wrapped_seed,
        chunk_digest,
    ];
    for offset in inner
        .into_iter()
        .chain([body_len, object.manifest().len() - 1])
    {
        let mut changed = object.manifest().to_vec();
        changed[offset] ^= 1;
        assert_eq!(
            grant.authenticate(&changed).err(),
            Some(EndpointCredentialError::Invalid),
            "{offset}"
        );
    }
    // Even the sender's own signature does not make a changed part open.
    let key = key(FIRST)?;
    for offset in inner {
        let changed = resign(object.manifest(), |body| body[offset] ^= 1)?;
        let authenticated = grant.authenticate(&changed)?;
        assert_eq!(
            open_chunks(&authenticated, &key, object.chunks()).err(),
            Some(SealedDeliveryError::Conflict),
            "{offset}"
        );
    }
    let moved = resign(object.manifest(), |body| body[WRAPS_AT + 32] ^= 1)?;
    assert_eq!(
        grant.authenticate(&moved).err(),
        Some(EndpointCredentialError::NotAdmitted)
    );
    Ok(())
}

#[test]
fn chunks_must_arrive_complete_and_in_their_own_place() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let object = seal(&[grant.admission()], &content(2 * CHUNK))?;
    let authenticated = grant.authenticate(object.manifest())?;
    let key = key(FIRST)?;
    let [first, second] = object.chunks() else {
        return Err("two chunks".into());
    };
    let mut flipped = second.clone();
    flipped[0] ^= 1;
    let mut long = second.clone();
    long.push(0);
    for chunks in [
        vec![second.clone(), first.clone()],
        vec![first.clone(), first.clone()],
        vec![first.clone(), flipped],
        vec![first.clone(), second[1..].to_vec()],
        vec![first.clone(), long],
    ] {
        assert_eq!(
            open_chunks(&authenticated, &key, &chunks).err(),
            Some(SealedDeliveryError::Conflict)
        );
    }
    assert!(open_chunks(&authenticated, &key, &object.chunks()[..1]).is_err());

    // Swapped digests under a real signature still fail inside the context.
    let swapped = resign(object.manifest(), |body| {
        let digests = body.len() - 64;
        body[digests..].rotate_left(32);
    })?;
    assert_eq!(
        open_chunks(
            &grant.authenticate(&swapped)?,
            &key,
            &[second.clone(), first.clone()]
        )
        .err(),
        Some(SealedDeliveryError::Conflict)
    );
    Ok(())
}

#[test]
fn control_messages_and_object_keys_cannot_be_exchanged() -> TestResult {
    let both = EndpointPurposes::SEALED_CONTROL | EndpointPurposes::SEALED_OBJECT;
    let sender = sender_wire(both)?;
    let target = target_wire(FIRST, both)?;
    let grant = Grant::object(&sender, &target)?;
    let control = Grant::new(&sender, &target, EndpointUse::SealedControl)?;
    let object = seal(&[grant.admission()], b"content")?;
    let commitment = grant.context.commitment().map_err(|_| "context")?;
    let header = SealedControlHeader {
        plane: SealedControlPlane::AgentInternal,
        sender_credential: *grant.sender.digest.as_bytes(),
        recipient_credential: *grant.recipient.digest.as_bytes(),
        context_commitment: *commitment.as_bytes(),
        message_id: [0x99; 16],
        issued_at_ms: 115,
        expires_at_ms: EXPIRES,
        sequence: 0,
        envelope_len: u32::try_from(SEALED_OBJECT_WRAP_BYTES)?,
    };

    // A 32-byte control message has exactly the length of a wrapped seed.
    let prepared = prepare_sealed_control(
        header.clone(),
        &control.sender,
        &control.recipient,
        &control.context,
        NOW,
        &[0x55; 32],
    )?;
    let signature = signer()?.sign(&prepared.signature_transcript()?)?;
    let frame = prepared.finish(&signature)?;
    let envelope = SealedControlFrame::decode(&frame)
        .map_err(|_| "control frame")?
        .envelope()
        .to_vec();
    assert_eq!(envelope.len(), SEALED_OBJECT_WRAP_BYTES);
    let changed = resign(object.manifest(), |body| {
        body[WRAPS_AT + 64..WRAPS_AT + 64 + SEALED_OBJECT_WRAP_BYTES].copy_from_slice(&envelope);
    })?;
    assert_eq!(
        open_chunks(
            &grant.authenticate(&changed)?,
            &key(FIRST)?,
            object.chunks()
        )
        .err(),
        Some(SealedDeliveryError::Conflict)
    );

    let manifest = SealedObjectManifest::decode(object.manifest()).map_err(|_| "manifest shape")?;
    let wrapped = manifest
        .wrap_for(grant.recipient.digest.as_bytes())
        .ok_or("wrap")?
        .wrapped;
    let transcript =
        harw_protocol::e2ee::sealed_control_signature_transcript(&header, wrapped.as_slice())
            .map_err(|_| "control transcript")?;
    let frame =
        SealedControlFrame::encode(&header, wrapped.as_slice(), &signer()?.sign(&transcript)?)
            .map_err(|_| "control frame")?;
    let root = tempfile::tempdir()?;
    let ledger = SealedDeliveryLedger::provision(
        &root.path().join("journal"),
        &root.path().join("floor"),
        commitment,
    )?;
    let opened = authenticate_sealed_control(
        &frame,
        &control.sender,
        &control.recipient,
        &control.context,
        NOW,
    )?
    .open(&key(FIRST)?, NOW, || true, &ledger);
    assert_eq!(opened.err(), Some(EndpointCredentialError::Invalid));
    // Neither a manifest nor a frame decodes as the other one.
    assert!(SealedControlFrame::decode(object.manifest()).is_err());
    assert!(SealedObjectManifest::decode(&frame).is_err());
    Ok(())
}

#[test]
fn the_producer_keeps_and_resends_identical_ciphertext() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let object = seal(&[grant.admission()], &content(CHUNK + 1))?;
    let root = tempfile::tempdir()?;
    let path = root.path().join("outgoing");
    let store = SealedObjectStore::provision(&path)?;
    assert!(SealedObjectStore::provision(&path).is_err());
    let digest = grant.sender.digest;
    let id = [0x99; 16];
    assert_eq!(store.retained_manifest(digest, &id, 1)?, None);
    store.retain(&object)?;
    assert_eq!(store.retain(&object), Err(SealedDeliveryError::Duplicate));
    // Every sealing has a new key, so equal content has other ciphertext.
    let again = seal(&[grant.admission()], &content(CHUNK + 1))?;
    assert_ne!(again.manifest(), object.manifest());
    assert_eq!(store.retain(&again), Err(SealedDeliveryError::Conflict));
    drop(store);

    let store = SealedObjectStore::reopen(&path)?;
    assert_eq!(
        store.retained_manifest(digest, &id, 1)?.as_deref(),
        Some(object.manifest())
    );
    for (index, chunk) in (0..).zip(object.chunks()) {
        assert_eq!(&store.retained_chunk(digest, &id, 1, index)?, chunk);
    }
    assert_eq!(
        store.retained_chunk(digest, &id, 1, 2),
        Err(SealedDeliveryError::Sequence)
    );
    assert_eq!(store.retained_manifest(digest, &id, 2)?, None);
    // No name, digest or byte of the content is in the directory.
    let plain = content(64);
    for name in file_names(&path)? {
        let bytes = fs::read(path.join(&name))?;
        assert!(!name.contains("report"));
        assert!(
            !bytes
                .windows(NAME.len())
                .any(|part| part == NAME.as_bytes())
        );
        assert!(!bytes.windows(64).any(|part| part == plain.as_slice()));
    }
    Ok(())
}

#[test]
fn an_interrupted_retain_leaves_nothing_after_the_next_one() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let root = tempfile::tempdir()?;
    let path = root.path().join("outgoing");
    let store = SealedObjectStore::provision(&path)?;
    let mut objects = Vec::new();
    for version in 1..=3 {
        objects.push(seal_object(
            &PROTOCOL,
            &[grant.admission()],
            &allocation(version),
            &signer()?,
            NAME,
            &content(CHUNK + 1),
            NOW,
            || true,
        )?);
    }
    store.retain(&objects[0])?;
    let kept = file_names(&path)?;
    store.retain(&objects[1])?;
    // The manifest is written last, so without it the call had stopped.
    let unfinished = file_names(&path)?
        .into_iter()
        .find(|name| name.ends_with(".manifest") && !kept.contains(name))
        .ok_or("second manifest")?;
    fs::remove_file(path.join(&unfinished))?;
    store.retire_expired(NOW)?;
    assert_eq!(file_names(&path)?.len(), kept.len() + 2);

    store.retain(&objects[2])?;
    let names = file_names(&path)?;
    // Two chunks and a manifest are new; the first object is complete.
    assert_eq!(names.len(), kept.len() + 3);
    assert!(kept.iter().all(|name| names.contains(name)));
    let stem = unfinished.trim_end_matches("manifest");
    assert!(!names.iter().any(|name| name.starts_with(stem)));
    Ok(())
}

#[test]
fn a_first_use_that_stopped_early_can_be_completed() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("staging");
    private_dir(&path)?;
    assert!(SealedObjectStore::reopen(&path).is_err());
    drop(SealedObjectStore::open_or_provision(&path)?);
    assert_eq!(file_names(&path)?.len(), 1);
    drop(SealedObjectStore::open_or_provision(&path)?);
    drop(SealedObjectStore::reopen(&path)?);
    drop(SealedObjectStore::open_or_provision(
        &root.path().join("new"),
    )?);

    // A private directory with other content is not taken over.
    let other = root.path().join("other");
    private_dir(&other)?;
    fs::write(other.join("notes"), b"notes")?;
    assert_eq!(
        SealedObjectStore::open_or_provision(&other).err(),
        Some(SealedDeliveryError::Storage)
    );
    assert_eq!(file_names(&other)?, ["notes"]);
    // Neither is one that others can read.
    let shared = root.path().join("shared");
    private_dir(&shared)?;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750))?;
    assert!(SealedObjectStore::open_or_provision(&shared).is_err());
    assert!(file_names(&shared)?.is_empty());
    Ok(())
}

#[test]
fn a_recipient_resumes_and_publishes_exactly_once() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let plaintext = content(CHUNK + 1);
    let object = seal(&[grant.admission()], &plaintext)?;
    let other = seal(&[grant.admission()], b"other content")?;
    let authenticated = grant.authenticate(object.manifest())?;
    let key = key(FIRST)?;
    let root = tempfile::tempdir()?;
    let staging = root.path().join("staging");
    let published = root.path().join("published");
    private_dir(&published)?;
    let publish = |store: &SealedObjectStore| {
        store.publish(&authenticated, &key, &published, &|| Some(NOW), &|| true)
    };

    let store = SealedObjectStore::provision(&staging)?;
    assert_eq!(
        store.stage_chunk(&authenticated, 0, &object.chunks()[0]),
        Err(SealedDeliveryError::Sequence)
    );
    store.stage_manifest(&authenticated)?;
    store.stage_manifest(&authenticated)?;
    assert_eq!(
        store.stage_manifest(&grant.authenticate(other.manifest())?),
        Err(SealedDeliveryError::Conflict)
    );
    for (index, chunk) in [
        (0, &object.chunks()[1]),
        (1, &object.chunks()[0]),
        (2, &object.chunks()[1]),
    ] {
        assert_eq!(
            store.stage_chunk(&authenticated, index, chunk),
            Err(SealedDeliveryError::Conflict)
        );
    }
    assert_eq!(store.missing_chunks(&authenticated)?, [0, 1]);
    store.stage_chunk(&authenticated, 1, &object.chunks()[1])?;
    assert_eq!(publish(&store).err(), Some(SealedDeliveryError::Sequence));
    drop(store);

    let store = SealedObjectStore::reopen(&staging)?;
    assert_eq!(store.missing_chunks(&authenticated)?, [0]);
    store.stage_chunk(&authenticated, 0, &object.chunks()[0])?;
    store.stage_chunk(&authenticated, 0, &object.chunks()[0])?;
    assert!(store.missing_chunks(&authenticated)?.is_empty());
    let staged = store.publish(&authenticated, &key, &staging, &|| Some(NOW), &|| true);
    assert_eq!(staged.err(), Some(SealedDeliveryError::Conflict));

    let done = publish(&store)?;
    let digest = ContentDigest::of(&plaintext).to_string();
    assert_eq!(done.path, published.join(&digest));
    assert_eq!(done.name, NAME);
    assert_eq!(usize::try_from(done.bytes)?, plaintext.len());
    assert_eq!(fs::read(&done.path)?, plaintext);
    assert_eq!(file_names(&published)?, [digest]);
    // Only the lock and the marker are left.
    assert_eq!(file_names(&staging)?.len(), 2);
    assert_eq!(publish(&store).err(), Some(SealedDeliveryError::Duplicate));
    assert_eq!(
        store.stage_manifest(&authenticated),
        Err(SealedDeliveryError::Duplicate)
    );
    assert_eq!(
        store.stage_manifest(&grant.authenticate(other.manifest())?),
        Err(SealedDeliveryError::Conflict)
    );
    store.clear()?;
    store.retire_expired(EXPIRES - 1)?;
    assert_eq!(
        store.stage_manifest(&authenticated),
        Err(SealedDeliveryError::Duplicate)
    );
    store.retire_expired(EXPIRES)?;
    assert_eq!(file_names(&staging)?.len(), 1);
    Ok(())
}

#[test]
fn a_grant_withdrawn_while_opening_publishes_nothing() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let object = seal(&[grant.admission()], &content(CHUNK + 1))?;
    let authenticated = grant.authenticate(object.manifest())?;
    let key = key(FIRST)?;
    let root = tempfile::tempdir()?;
    let published = root.path().join("published");
    private_dir(&published)?;
    let store = SealedObjectStore::provision(&root.path().join("staging"))?;
    stage_all(&store, &authenticated, object.chunks())?;
    // Before the key, before each of two chunks, at the end and at the commit.
    for allowed in 0_u32..5 {
        let left = Cell::new(allowed);
        let result = store.publish(&authenticated, &key, &published, &|| Some(NOW), &|| {
            let remaining = left.get();
            left.set(remaining.saturating_sub(1));
            remaining > 0
        });
        assert_eq!(result.err(), Some(SealedDeliveryError::NotAdmitted));
        assert!(file_names(&published)?.is_empty(), "{allowed}");
    }
    store.clear()?;
    assert_eq!(
        store.missing_chunks(&authenticated),
        Err(SealedDeliveryError::Sequence)
    );
    Ok(())
}

#[test]
fn a_shared_target_directory_is_refused() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let object = seal(&[grant.admission()], b"content")?;
    let authenticated = grant.authenticate(object.manifest())?;
    let root = tempfile::tempdir()?;
    let store = SealedObjectStore::provision(&root.path().join("staging"))?;
    stage_all(&store, &authenticated, object.chunks())?;
    let shared = root.path().join("shared");
    private_dir(&shared)?;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o750))?;
    for path in [shared.as_path(), &root.path().join("missing")] {
        let result = store.publish(&authenticated, &key(FIRST)?, path, &|| Some(NOW), &|| true);
        assert_eq!(result.err(), Some(SealedDeliveryError::Storage));
    }
    assert!(file_names(&shared)?.is_empty());
    Ok(())
}

#[test]
fn staging_is_bounded_and_retires_its_leftovers() -> TestResult {
    let sender = sender_wire(EndpointPurposes::SEALED_OBJECT)?;
    let target = target_wire(FIRST, EndpointPurposes::SEALED_OBJECT)?;
    let grant = Grant::object(&sender, &target)?;
    let root = tempfile::tempdir()?;
    let path = root.path().join("staging");
    let store = SealedObjectStore::provision(&path)?;
    let mut objects = Vec::new();
    for version in 1..=9 {
        objects.push(seal_object(
            &PROTOCOL,
            &[grant.admission()],
            &allocation(version),
            &signer()?,
            NAME,
            b"content",
            NOW,
            || true,
        )?);
    }
    for object in &objects[..8] {
        let authenticated = grant.authenticate(object.manifest())?;
        stage_all(&store, &authenticated, object.chunks())?;
    }
    assert_eq!(
        store.stage_manifest(&grant.authenticate(objects[8].manifest())?),
        Err(SealedDeliveryError::Capacity)
    );

    let manifest = file_names(&path)?
        .into_iter()
        .find(|name| name.ends_with(".manifest"))
        .ok_or("staged manifest")?;
    fs::remove_file(path.join(&manifest))?;
    let temporary = path.join(format!(".{manifest}.1.1.0000000000000001.tmp"));
    fs::write(&temporary, b"partial ciphertext")?;
    // The lock, seven complete objects, one chunk alone and the partial file.
    assert_eq!(file_names(&path)?.len(), 17);
    store.retire_expired(EXPIRES - 1)?;
    assert!(!temporary.exists());
    assert_eq!(file_names(&path)?.len(), 16);
    store.remove_unlisted_chunks()?;
    assert_eq!(file_names(&path)?.len(), 15);
    store.retire_expired(EXPIRES)?;
    assert_eq!(file_names(&path)?.len(), 1);

    let authenticated = grant.authenticate(objects[8].manifest())?;
    stage_all(&store, &authenticated, objects[8].chunks())?;
    store.clear()?;
    assert_eq!(file_names(&path)?.len(), 1);
    Ok(())
}
