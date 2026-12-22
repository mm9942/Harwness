//! Bounded canonical endpoint credential records. Verification and key custody
//! belong to the independently pinned issuer and recipient policy.

use core::{fmt, num::NonZeroU32};

use harw_types::ContentDigest;

use super::{SEALED_CONTROL_PROFILE, SEALED_CONTROL_SIGNATURE_BYTES, SealedControlPlane};

const MAGIC: &[u8; 4] = b"HWC1";
const VERSION: u16 = 1;
const SIGNING_PROFILE: u16 = 0x0101;
const ISSUER_DOMAIN: &[u8] = b"harw:endpoint-credential:issuer:blake3-256:v1\0";
const ISSUER_SCOPE_DOMAIN: &[u8] = b"harw:endpoint-credential:issuer-scope:v1\0";
const MAX_ID_BYTES: usize = 128;
const MAX_RECORD_BYTES: usize = 8 * 1024;
const MAX_BODY_BYTES: usize = MAX_RECORD_BYTES - SEALED_CONTROL_SIGNATURE_BYTES;
// Pinned CryptGuard 3.1 hybrid public-key encoding: ML-KEM bytes then SEC1.
const ML_KEM_1024_BYTES: usize = 1568;
pub const RECIPIENT_PUBLIC_KEY_BYTES: usize = ML_KEM_1024_BYTES + 97;
pub const MESSAGE_PUBLIC_KEY_BYTES: usize = 1952;
/// Ceiling for newly issued records. Decoding and verification do not apply
/// it, so credentials issued earlier keep their own validity.
pub const MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// AuthHub namespace of keys that sign sealed messages and their receipts.
pub const MESSAGE_SIGNING_NAMESPACE: &str = "harw.sealed-message-signing";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointCredentialShapeError {
    Length,
    Format,
    Identifier,
    Binding,
    Key,
    Time,
}

/// Credential ceiling. Destination policy still grants each operation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EndpointPurposes(u8);

impl EndpointPurposes {
    pub const DIRECT: u8 = 1;
    pub const INNER_STREAM: u8 = 2;
    pub const SEALED_CONTROL: u8 = 4;
    /// Forwarded agent files. Older binaries refuse a credential that has it.
    pub const SEALED_OBJECT: u8 = 8;

    pub fn from_bits(bits: u8) -> Result<Self, EndpointCredentialShapeError> {
        let known = Self::DIRECT | Self::INNER_STREAM | Self::SEALED_CONTROL | Self::SEALED_OBJECT;
        if bits == 0 || bits & !known != 0 {
            return Err(EndpointCredentialShapeError::Binding);
        }
        Ok(Self(bits))
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum EndpointRole {
    Device,
    Owner {
        epoch: u64,
    },
    Runtime {
        instance: String,
        work_id: String,
        attempt: u32,
        owner_epoch: u64,
    },
}

/// Claimed public identity and exact key versions. The body contains
/// identities for endpoint enrollment and is separate from the opaque header.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointCredential {
    pub issuer: String,
    pub issuer_version: u64,
    pub deployment: String,
    pub tenant: String,
    pub plane: SealedControlPlane,
    pub logical_id: String,
    pub node_id: String,
    pub transport_fingerprint: [u8; 32],
    pub role: EndpointRole,
    pub recipient_version: u64,
    pub recipient_public_key: [u8; RECIPIENT_PUBLIC_KEY_BYTES],
    pub signing_version: u64,
    pub signing_public_key: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    pub purposes: EndpointPurposes,
    pub not_before_ms: u64,
    pub not_after_ms: u64,
    pub enrollment_revision: u64,
    pub policy_revision: u64,
    pub serial: u64,
}

impl fmt::Debug for EndpointCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointCredential")
            .field("plane", &self.plane)
            .finish_non_exhaustive()
    }
}

impl EndpointCredential {
    fn validate_shape(&self) -> Result<(), EndpointCredentialShapeError> {
        for id in [
            &self.issuer,
            &self.deployment,
            &self.tenant,
            &self.logical_id,
            &self.node_id,
        ] {
            validate_id(id)?;
        }
        if self.transport_fingerprint == [0; 32]
            || [
                self.issuer_version,
                self.recipient_version,
                self.signing_version,
                self.enrollment_revision,
                self.policy_revision,
                self.serial,
            ]
            .contains(&0)
        {
            return Err(EndpointCredentialShapeError::Binding);
        }
        if [
            self.issuer_version,
            self.recipient_version,
            self.signing_version,
        ]
        .iter()
        .any(|version| u32::try_from(*version).is_err())
        {
            return Err(EndpointCredentialShapeError::Key);
        }
        match &self.role {
            EndpointRole::Owner { epoch: 0 } => return Err(EndpointCredentialShapeError::Binding),
            EndpointRole::Runtime {
                instance,
                work_id,
                attempt,
                owner_epoch,
            } => {
                validate_id(instance)?;
                validate_id(work_id)?;
                if *attempt == 0 || *owner_epoch == 0 {
                    return Err(EndpointCredentialShapeError::Binding);
                }
            }
            _ => {}
        }
        if self.not_before_ms == 0 || self.not_after_ms <= self.not_before_ms {
            return Err(EndpointCredentialShapeError::Time);
        }
        if self.recipient_public_key[..ML_KEM_1024_BYTES]
            .iter()
            .all(|byte| *byte == 0)
            || self.recipient_public_key[ML_KEM_1024_BYTES] != 4
            || self.signing_public_key.iter().all(|byte| *byte == 0)
        {
            return Err(EndpointCredentialShapeError::Key);
        }
        Ok(())
    }

    /// Encode the exact body covered by the issuer signature.
    pub fn encode(&self) -> Result<Vec<u8>, EndpointCredentialShapeError> {
        self.validate_shape()?;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_be_bytes());
        bytes.extend_from_slice(&[self.plane.code(), self.purposes.bits()]);
        write_id(&mut bytes, &self.issuer)?;
        bytes.extend_from_slice(&self.issuer_version.to_be_bytes());
        for id in [
            &self.deployment,
            &self.tenant,
            &self.logical_id,
            &self.node_id,
        ] {
            write_id(&mut bytes, id)?;
        }
        bytes.extend_from_slice(&self.transport_fingerprint);
        match &self.role {
            EndpointRole::Device => bytes.push(1),
            EndpointRole::Owner { epoch } => {
                bytes.push(2);
                bytes.extend_from_slice(&epoch.to_be_bytes());
            }
            EndpointRole::Runtime {
                instance,
                work_id,
                attempt,
                owner_epoch,
            } => {
                bytes.push(3);
                write_id(&mut bytes, instance)?;
                write_id(&mut bytes, work_id)?;
                bytes.extend_from_slice(&attempt.to_be_bytes());
                bytes.extend_from_slice(&owner_epoch.to_be_bytes());
            }
        }
        bytes.extend_from_slice(&SEALED_CONTROL_PROFILE.to_be_bytes());
        bytes.extend_from_slice(&self.recipient_version.to_be_bytes());
        bytes.extend_from_slice(&self.recipient_public_key);
        bytes.extend_from_slice(&SIGNING_PROFILE.to_be_bytes());
        bytes.extend_from_slice(&self.signing_version.to_be_bytes());
        bytes.extend_from_slice(&self.signing_public_key);
        for value in [
            self.not_before_ms,
            self.not_after_ms,
            self.enrollment_revision,
            self.policy_revision,
            self.serial,
        ] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        if bytes.len() > MAX_BODY_BYTES {
            return Err(EndpointCredentialShapeError::Length);
        }
        Ok(bytes)
    }

    /// Parse only the exact canonical body under the record cap.
    pub fn decode(mut bytes: &[u8]) -> Result<Self, EndpointCredentialShapeError> {
        use EndpointCredentialShapeError as Error;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(Error::Length);
        }
        if &take::<4>(&mut bytes)? != MAGIC || take_u16(&mut bytes)? != VERSION {
            return Err(Error::Format);
        }
        let [plane, purposes] = take::<2>(&mut bytes)?;
        let plane = SealedControlPlane::from_code(plane).map_err(|_| Error::Binding)?;
        let purposes = EndpointPurposes::from_bits(purposes)?;
        let issuer = read_id(&mut bytes)?;
        let issuer_version = take_u64(&mut bytes)?;
        let deployment = read_id(&mut bytes)?;
        let tenant = read_id(&mut bytes)?;
        let logical_id = read_id(&mut bytes)?;
        let node_id = read_id(&mut bytes)?;
        let transport_fingerprint = take(&mut bytes)?;
        let role = match take::<1>(&mut bytes)?[0] {
            1 => EndpointRole::Device,
            2 => EndpointRole::Owner {
                epoch: take_u64(&mut bytes)?,
            },
            3 => EndpointRole::Runtime {
                instance: read_id(&mut bytes)?,
                work_id: read_id(&mut bytes)?,
                attempt: u32::from_be_bytes(take(&mut bytes)?),
                owner_epoch: take_u64(&mut bytes)?,
            },
            _ => return Err(Error::Binding),
        };
        if take_u16(&mut bytes)? != SEALED_CONTROL_PROFILE {
            return Err(Error::Key);
        }
        let recipient_version = take_u64(&mut bytes)?;
        let recipient_public_key = take(&mut bytes)?;
        if take_u16(&mut bytes)? != SIGNING_PROFILE {
            return Err(Error::Key);
        }
        let credential = Self {
            issuer,
            issuer_version,
            deployment,
            tenant,
            plane,
            logical_id,
            node_id,
            transport_fingerprint,
            role,
            recipient_version,
            recipient_public_key,
            signing_version: take_u64(&mut bytes)?,
            signing_public_key: take(&mut bytes)?,
            purposes,
            not_before_ms: take_u64(&mut bytes)?,
            not_after_ms: take_u64(&mut bytes)?,
            enrollment_revision: take_u64(&mut bytes)?,
            policy_revision: take_u64(&mut bytes)?,
            serial: take_u64(&mut bytes)?,
        };
        if !bytes.is_empty() {
            return Err(Error::Length);
        }
        credential.validate_shape()?;
        Ok(credential)
    }

    /// Bytes submitted to the dedicated credential-issuer signer.
    pub fn issuer_signature_transcript(&self) -> Result<Vec<u8>, EndpointCredentialShapeError> {
        Ok(issuer_signature_transcript(&self.encode()?))
    }
}

/// Unauthenticated signed record. Resolve the exact pinned issuer/version
/// and check revocation, endpoint binding and freshness before trusting it.
pub struct SignedEndpointCredential<'a> {
    credential: EndpointCredential,
    body: &'a [u8],
    signature: &'a [u8; SEALED_CONTROL_SIGNATURE_BYTES],
    bytes: &'a [u8],
}

impl<'a> SignedEndpointCredential<'a> {
    pub fn encode(
        credential: &EndpointCredential,
        signature: &[u8; SEALED_CONTROL_SIGNATURE_BYTES],
    ) -> Result<Vec<u8>, EndpointCredentialShapeError> {
        let mut body = credential.encode()?;
        body.extend_from_slice(signature);
        Ok(body)
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, EndpointCredentialShapeError> {
        let body_len = bytes
            .len()
            .checked_sub(SEALED_CONTROL_SIGNATURE_BYTES)
            .filter(|len| *len <= MAX_BODY_BYTES)
            .ok_or(EndpointCredentialShapeError::Length)?;
        let (body, signature) = bytes.split_at(body_len);
        let credential = EndpointCredential::decode(body)?;
        let signature = signature
            .try_into()
            .map_err(|_| EndpointCredentialShapeError::Length)?;
        Ok(Self {
            credential,
            body,
            signature,
            bytes,
        })
    }

    #[must_use]
    pub fn issuer_signature_transcript(&self) -> Vec<u8> {
        issuer_signature_transcript(self.body)
    }

    #[must_use]
    pub const fn credential(&self) -> &EndpointCredential {
        &self.credential
    }

    #[must_use]
    pub const fn signature(&self) -> &[u8; SEALED_CONTROL_SIGNATURE_BYTES] {
        self.signature
    }

    /// Opaque selector for a sealed-control header.
    #[must_use]
    pub fn digest(&self) -> ContentDigest {
        ContentDigest::of(self.bytes)
    }
}

fn issuer_signature_transcript(body: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(ISSUER_DOMAIN.len() + 32);
    result.extend_from_slice(ISSUER_DOMAIN);
    result.extend_from_slice(ContentDigest::of(body).as_bytes());
    result
}

/// Scope for the dedicated issuer's AuthHub namespace. An authority that
/// issues to multiple scopes receives a separately granted key in each one.
pub fn issuer_scope_commitment(
    deployment: &str,
    tenant: &str,
    plane: SealedControlPlane,
) -> Result<ContentDigest, EndpointCredentialShapeError> {
    validate_id(deployment)?;
    validate_id(tenant)?;
    let mut scoped = ISSUER_SCOPE_DOMAIN.to_vec();
    scoped.push(plane.code());
    write_id(&mut scoped, deployment)?;
    write_id(&mut scoped, tenant)?;
    Ok(ContentDigest::of(&scoped))
}

/// Exact namespace to grant to the issuer for this scope in AuthHub.
pub fn issuer_scope_namespace(
    deployment: &str,
    tenant: &str,
    plane: SealedControlPlane,
) -> Result<String, EndpointCredentialShapeError> {
    let commitment = issuer_scope_commitment(deployment, tenant, plane)?;
    Ok(format!("harw.endpoint-credential-issuer.{commitment}"))
}

/// Separate key purposes of the endpoint protocol. A key of one purpose never
/// serves another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EndpointKeyPurpose {
    EndpointCredentialIssuer,
    SealedMessageSigning,
    SealedMessageRecipient,
}

/// One exact key held elsewhere. The version is mandatory: there is no form
/// that means the latest key. `Debug` is omitted because `key` names it.
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointKeyReference {
    pub purpose: EndpointKeyPurpose,
    pub key: String,
    pub version: NonZeroU32,
    pub public_key: ContentDigest,
}

impl EndpointKeyReference {
    /// Whether this names a key of exactly this purpose and version.
    #[must_use]
    pub fn admits(&self, purpose: EndpointKeyPurpose, version: NonZeroU32) -> bool {
        self.purpose == purpose && self.version == version && self.public_key.as_bytes() != &[0; 32]
    }
}

fn validate_id(id: &str) -> Result<(), EndpointCredentialShapeError> {
    if id.is_empty()
        || id.len() > MAX_ID_BYTES
        || id.trim() != id
        || id.chars().any(char::is_control)
    {
        return Err(EndpointCredentialShapeError::Identifier);
    }
    Ok(())
}

fn write_id(bytes: &mut Vec<u8>, id: &str) -> Result<(), EndpointCredentialShapeError> {
    let len = u8::try_from(id.len()).map_err(|_| EndpointCredentialShapeError::Identifier)?;
    bytes.push(len);
    bytes.extend_from_slice(id.as_bytes());
    Ok(())
}

fn read_id(bytes: &mut &[u8]) -> Result<String, EndpointCredentialShapeError> {
    let [len] = take::<1>(bytes)?;
    let (id, rest) = (*bytes)
        .split_at_checked(usize::from(len))
        .ok_or(EndpointCredentialShapeError::Length)?;
    let id = core::str::from_utf8(id).map_err(|_| EndpointCredentialShapeError::Identifier)?;
    validate_id(id)?;
    *bytes = rest;
    Ok(id.to_owned())
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], EndpointCredentialShapeError> {
    super::take(bytes).map_err(|_| EndpointCredentialShapeError::Length)
}

fn take_u64(bytes: &mut &[u8]) -> Result<u64, EndpointCredentialShapeError> {
    Ok(u64::from_be_bytes(take(bytes)?))
}

fn take_u16(bytes: &mut &[u8]) -> Result<u16, EndpointCredentialShapeError> {
    Ok(u16::from_be_bytes(take(bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_namespaces_are_unambiguous_and_plane_scoped() {
        let scope = issuer_scope_namespace("ab", "c", SealedControlPlane::Client);
        assert!(
            scope
                .as_ref()
                .is_ok_and(|scope| scope.starts_with("harw.endpoint-credential-issuer."))
        );
        assert_ne!(
            scope,
            issuer_scope_namespace("a", "bc", SealedControlPlane::Client)
        );
        assert_ne!(
            scope,
            issuer_scope_namespace("ab", "c", SealedControlPlane::AgentInternal)
        );
        assert_eq!(
            issuer_scope_namespace("", "tenant", SealedControlPlane::AgentInternal),
            Err(EndpointCredentialShapeError::Identifier)
        );
    }

    #[test]
    fn key_reference_admits_only_its_exact_purpose_and_version() -> Result<(), serde_json::Error> {
        let digest = ContentDigest::of(b"public key");
        let reference = |public_key: &str| {
            serde_json::from_value::<EndpointKeyReference>(serde_json::json!({
                "purpose": "sealed-message-signing", "key": "worker",
                "version": 1, "public_key": public_key,
            }))
        };
        let next = NonZeroU32::MIN.saturating_add(1);
        let pinned = reference(&digest.to_string())?;
        assert!(pinned.admits(EndpointKeyPurpose::SealedMessageSigning, NonZeroU32::MIN));
        assert!(!pinned.admits(EndpointKeyPurpose::SealedMessageSigning, next));
        for other in [
            EndpointKeyPurpose::EndpointCredentialIssuer,
            EndpointKeyPurpose::SealedMessageRecipient,
        ] {
            assert!(!pinned.admits(other, NonZeroU32::MIN));
        }
        let unpinned = reference(&"0".repeat(64))?;
        assert!(!unpinned.admits(EndpointKeyPurpose::SealedMessageSigning, NonZeroU32::MIN));
        Ok(())
    }

    #[test]
    fn key_reference_requires_a_version_and_known_fields() {
        let digest = ContentDigest::of(b"public key").to_string();
        let parses = |value: serde_json::Value| {
            serde_json::from_value::<EndpointKeyReference>(value).is_ok()
        };
        let complete = serde_json::json!({
            "purpose": "sealed-message-signing", "key": "worker",
            "version": 1, "public_key": digest,
        });
        assert!(parses(complete.clone()));
        for (field, value) in [
            ("version", serde_json::Value::Null),
            ("version", 0.into()),
            ("version", "latest".into()),
            ("purpose", "node-identity".into()),
            ("seed", "file".into()),
        ] {
            let mut changed = complete.clone();
            changed[field] = value;
            assert!(!parses(changed), "{field}");
        }
        let mut missing = complete;
        if let Some(fields) = missing.as_object_mut() {
            fields.remove("version");
        }
        assert!(!parses(missing));
    }

    #[test]
    fn the_object_purpose_is_a_separate_known_bit() -> Result<(), EndpointCredentialShapeError> {
        let object = EndpointPurposes::from_bits(EndpointPurposes::SEALED_OBJECT)?;
        assert_eq!(object.bits(), 8);
        let earlier = EndpointPurposes::DIRECT
            | EndpointPurposes::INNER_STREAM
            | EndpointPurposes::SEALED_CONTROL;
        assert_eq!(earlier & EndpointPurposes::SEALED_OBJECT, 0);
        for unknown in [0, 16, 32, 64, 128, 0xff] {
            assert!(EndpointPurposes::from_bits(unknown).is_err());
        }
        Ok(())
    }

    fn credential() -> Result<EndpointCredential, EndpointCredentialShapeError> {
        let mut recipient_public_key = [0x33; RECIPIENT_PUBLIC_KEY_BYTES];
        recipient_public_key[ML_KEM_1024_BYTES] = 4;
        Ok(EndpointCredential {
            issuer: "enrollment-issuer".into(),
            issuer_version: 6,
            deployment: "deployment".into(),
            tenant: "tenant".into(),
            plane: SealedControlPlane::AgentInternal,
            logical_id: "runtime".into(),
            node_id: "node".into(),
            transport_fingerprint: [0x44; 32],
            role: EndpointRole::Runtime {
                instance: "instance".into(),
                work_id: "job".into(),
                attempt: 2,
                owner_epoch: 7,
            },
            recipient_version: 12,
            recipient_public_key,
            signing_version: 15,
            signing_public_key: [0x55; MESSAGE_PUBLIC_KEY_BYTES],
            purposes: EndpointPurposes::from_bits(EndpointPurposes::SEALED_CONTROL)?,
            not_before_ms: 100,
            not_after_ms: 200,
            enrollment_revision: 10,
            policy_revision: 20,
            serial: 30,
        })
    }

    #[test]
    fn exact_record_and_issuer_transcript_round_trip() -> Result<(), EndpointCredentialShapeError> {
        let mut credential = credential()?;
        let signature = [0x66; SEALED_CONTROL_SIGNATURE_BYTES];
        for role in [
            credential.role.clone(),
            EndpointRole::Device,
            EndpointRole::Owner { epoch: 7 },
        ] {
            credential.role = role;
            let record = SignedEndpointCredential::encode(&credential, &signature)?;
            let decoded = SignedEndpointCredential::decode(&record)?;
            assert_eq!(decoded.credential(), &credential);
            assert_eq!(decoded.signature(), &signature);
            assert_eq!(
                decoded.issuer_signature_transcript(),
                credential.issuer_signature_transcript()?
            );
            assert_eq!(decoded.digest(), ContentDigest::of(&record));
        }
        Ok(())
    }

    #[test]
    fn runtime_record_has_stable_canonical_bytes() -> Result<(), EndpointCredentialShapeError> {
        let record = SignedEndpointCredential::encode(
            &credential()?,
            &[0x66; SEALED_CONTROL_SIGNATURE_BYTES],
        )?;
        assert_eq!(record.len(), 7109);
        assert_eq!(
            ContentDigest::of(&record).as_bytes(),
            &[
                0xbb, 0x7b, 0x95, 0xeb, 0x07, 0x11, 0xdd, 0x60, 0x56, 0xcc, 0x98, 0xb1, 0x86, 0x63,
                0x26, 0xef, 0xdc, 0xdb, 0x53, 0x4d, 0xd3, 0x72, 0x85, 0xf1, 0x9b, 0x50, 0xa6, 0x79,
                0x9b, 0x4d, 0xe9, 0x5a,
            ],
        );
        Ok(())
    }

    #[test]
    fn record_rejects_bad_versions_purposes_and_lengths() -> Result<(), EndpointCredentialShapeError>
    {
        let credential = credential()?;
        let signature = [0x66; SEALED_CONTROL_SIGNATURE_BYTES];
        let record = SignedEndpointCredential::encode(&credential, &signature)?;
        assert!(SignedEndpointCredential::decode(&record[..record.len() - 1]).is_err());
        let mut appended = record.clone();
        appended.push(0);
        assert!(SignedEndpointCredential::decode(&appended).is_err());
        let oversized = vec![0; MAX_RECORD_BYTES + 1];
        assert!(SignedEndpointCredential::decode(&oversized).is_err());
        let mut version = record.clone();
        version[5] = 2;
        assert!(SignedEndpointCredential::decode(&version).is_err());
        let mut purpose = record;
        purpose[7] = 0xff;
        assert!(SignedEndpointCredential::decode(&purpose).is_err());
        Ok(())
    }

    #[test]
    fn issuer_transcript_changes_with_tenant_fence_and_key_versions()
    -> Result<(), EndpointCredentialShapeError> {
        let credential = credential()?;
        let baseline = credential.issuer_signature_transcript()?;
        let mut changed = credential.clone();
        changed.tenant.push('-');
        assert_ne!(changed.issuer_signature_transcript()?, baseline);
        changed = credential.clone();
        changed.recipient_version += 1;
        assert_ne!(changed.issuer_signature_transcript()?, baseline);
        changed = credential.clone();
        changed.role = EndpointRole::Runtime {
            instance: "instance".into(),
            work_id: "job".into(),
            attempt: 2,
            owner_epoch: 8,
        };
        assert_ne!(changed.issuer_signature_transcript()?, baseline);
        changed.issuer_version = 0;
        assert!(changed.encode().is_err());
        changed.issuer_version = u64::from(u32::MAX) + 1;
        assert!(changed.encode().is_err());
        Ok(())
    }
}
