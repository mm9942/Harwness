//! DEK-wrapping boundary for [`SecretEnvelopeFormat::KmsWrappedV3`] records
//! (Crypto-Masterplan v2 §16.2–§16.4, work package H6).
//!
//! A V3 record encrypts its payload locally under a fresh per-secret DEK
//! exactly like V2; only the DEK leaves the process, and only through a
//! [`DekWrapper`]. The production wrapper is the AuthHub KMS client
//! (`harw-infra-client`), so the Harw process no longer needs the long-term
//! KEK seed. [`LocalHpkeDekWrapper`] implements the same trait with the
//! existing local KEK HPKE path so V3 works without a hub (tests, single-host
//! deployments, and the explicit migration path).
//!
//! # Key generations
//! [`DekWrapper::key_generation`] uses Harwness [`crate::KeyVersion`]
//! semantics: 0-based, `0` is the genesis generation. The CryptGuard service
//! `KeyVersion` is 1-based (`NonZeroU32`): CryptGuard version =
//! `key_generation + 1`. Use [`crypt_guard_key_version`] and
//! [`key_generation_from_crypt_guard`] for the conversion; never pass one
//! numbering to an API that expects the other.
//!
//! [`SecretEnvelopeFormat::KmsWrappedV3`]: crate::record::SecretEnvelopeFormat::KmsWrappedV3

use std::num::NonZeroU32;

use crypt_guard::pq_hpke::{HpkeEnvelope, RecipientPublicKey};
use secrecy::{ExposeSecret, SecretBox};
use sha2::{Digest, Sha256};

pub use secrecy::zeroize::Zeroizing;

use crate::envelope::{hpke_authentication_failed, recipient_private_key, suite_for};
use crate::error::{SecretsError, SecretsResult};
use crate::kek::derive_public_key;
use crate::policy::CryptoPolicy;

/// Crypto profile id of [`LocalHpkeDekWrapper`].
pub const LOCAL_HPKE_PROFILE_ID: &str = "local-hpke-v1";

/// HPKE `info` of the local V3 DEK wrap. Distinct from the V2 wrapper info so
/// a V2 `wrapped_dek` can never be replayed as a V3 one (and vice versa).
const LOCAL_HPKE_INFO_V3: &[u8] = b"harwness:secrets:dek-wrap:v3:local-hpke";

/// Maximum byte length of each half of a key reference and of a profile id
/// (mirrors CryptGuard's `MAX_NAME_LEN`).
pub const MAX_WRAPPER_NAME_LEN: usize = 128;

/// Wraps and unwraps per-secret DEKs for V3 records.
///
/// Implementations are synchronous and object safe (`&dyn DekWrapper`,
/// `Arc<dyn DekWrapper>`); `Send + Sync` so a [`crate::SecretStore`] holding
/// one stays shareable across threads.
///
/// # Contract
/// - [`Self::wrap_dek`] wraps under the *current* [`Self::key_generation`] of
///   [`Self::key_id`] and must authenticate `aad` (the caller binds secret id,
///   key reference, generation, profile and payload suite into it).
/// - [`Self::unwrap_dek`] must refuse, with a typed error, any
///   `key_generation` it cannot serve (wrong, revoked, or unknown generation:
///   [`SecretsError::KeyGenerationMismatch`]) and any `aad` other than the one
///   used at wrap time. It must never fall back to another key.
///   An implementation whose KMS keeps older versions enabled (e.g. across a
///   rotation) may serve an older generation, addressed at exactly the
///   version the record names; that is not a fallback. Asking for any
///   *other* version than the recorded one is.
/// - An unreachable KMS fails closed with
///   [`SecretsError::DekWrapperUnavailable`].
/// - Errors must never contain DEK bytes, wrapped bytes, or key material.
pub trait DekWrapper: Send + Sync {
    /// Crypto profile id persisted as `crypto_profile_id`
    /// (e.g. [`LOCAL_HPKE_PROFILE_ID`]).
    fn profile_id(&self) -> &str;

    /// KMS key reference `"namespace/id"` persisted as `key_id`.
    fn key_id(&self) -> &str;

    /// Current key generation (Harwness numbering, 0-based; CryptGuard
    /// version = this + 1).
    fn key_generation(&self) -> u32;

    /// Exact public wrapping key commitment, if this implementation can
    /// independently attest its current recipient key. Legacy/KMS wrappers
    /// default to unavailable; a name or generation is not a public key pin.
    fn public_wrap_pin(&self) -> Option<[u8; 32]> {
        None
    }

    /// Wrap `dek` under the current generation, authenticating `aad`.
    ///
    /// # Errors
    /// Implementation specific; see the trait contract.
    fn wrap_dek(&self, dek: &[u8], aad: &[u8]) -> SecretsResult<Vec<u8>>;

    /// Unwrap `wrapped` that was produced under `key_generation` with `aad`.
    ///
    /// # Errors
    /// [`SecretsError::KeyGenerationMismatch`] for a generation this wrapper
    /// cannot serve; an authentication error for a wrong `aad` or tampered
    /// `wrapped`; see the trait contract.
    fn unwrap_dek(
        &self,
        wrapped: &[u8],
        key_generation: u32,
        aad: &[u8],
    ) -> SecretsResult<Zeroizing<Vec<u8>>>;
}

/// CryptGuard service key version (1-based) for a Harwness key generation
/// (0-based). `None` only for `u32::MAX`, which has no CryptGuard counterpart.
#[must_use]
pub fn crypt_guard_key_version(key_generation: u32) -> Option<NonZeroU32> {
    key_generation.checked_add(1).and_then(NonZeroU32::new)
}

/// Harwness key generation (0-based) for a CryptGuard service key version
/// (1-based). Total: every CryptGuard version maps to exactly one generation.
#[must_use]
pub fn key_generation_from_crypt_guard(version: NonZeroU32) -> u32 {
    version.get() - 1
}

/// Validate a wrapper's identity before it is bound into AAD or persisted.
///
/// `key_id` must be `namespace/id`, each half non-empty, at most
/// [`MAX_WRAPPER_NAME_LEN`] bytes of `[A-Za-z0-9._-]` and not starting with
/// `.` (CryptGuard `KeyNamespace`/`KeyId` rules). `profile_id` follows the same
/// name rule.
///
/// # Errors
/// [`SecretsError::InvalidDekWrapperIdentity`] naming the offending part.
pub fn validate_wrapper_identity(key_id: &str, profile_id: &str) -> SecretsResult<()> {
    let Some((namespace, id)) = key_id.split_once('/') else {
        return Err(invalid_identity("key_id must have the form namespace/id"));
    };
    if !valid_name(namespace) {
        return Err(invalid_identity("key_id namespace is not a valid key name"));
    }
    if !valid_name(id) {
        return Err(invalid_identity("key_id id is not a valid key name"));
    }
    if !valid_name(profile_id) {
        return Err(invalid_identity("crypto_profile_id is not a valid name"));
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_WRAPPER_NAME_LEN
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn invalid_identity(reason: &str) -> SecretsError {
    SecretsError::InvalidDekWrapperIdentity {
        reason: reason.to_owned(),
    }
}

/// [`DekWrapper`] over the local KEK HPKE path (profile
/// [`LOCAL_HPKE_PROFILE_ID`]): the DEK is sealed with crypt_guard v3 PQ HPKE
/// to the hybrid recipient key derived from a 32-byte root KEK seed, exactly
/// like V2, but with V3 `info` and the caller's V3 AAD.
///
/// It serves exactly one generation; unwrapping any other generation is
/// refused with [`SecretsError::KeyGenerationMismatch`].
pub struct LocalHpkeDekWrapper {
    key_id: String,
    key_generation: u32,
    policy: CryptoPolicy,
    public_key: Vec<u8>,
    root_seed: SecretBox<[u8]>,
}

impl LocalHpkeDekWrapper {
    /// Build a local wrapper for `key_id` (`namespace/id`) at
    /// `key_generation` from the 32-byte **root** KEK seed; the hybrid KEM and
    /// HPKE AEAD come from `policy`.
    ///
    /// # Errors
    /// - [`SecretsError::InvalidDekWrapperIdentity`]: malformed `key_id`.
    /// - [`SecretsError::KekUnavailable`]: `root_seed` is not 32 bytes.
    /// - [`SecretsError::UnsupportedLegacyKem`]: `policy` names a retired pure
    ///   ML-KEM level.
    /// - [`SecretsError::KekDerivation`]: `crypt_guard` rejected the derivation.
    pub fn new(
        key_id: impl Into<String>,
        key_generation: u32,
        policy: CryptoPolicy,
        root_seed: SecretBox<[u8]>,
    ) -> SecretsResult<Self> {
        let key_id = key_id.into();
        validate_wrapper_identity(&key_id, LOCAL_HPKE_PROFILE_ID)?;
        let public_key = derive_public_key(&policy, &root_seed)?;
        Ok(Self {
            key_id,
            key_generation,
            policy,
            public_key,
            root_seed,
        })
    }

    /// Public recipient bytes only. Transport them through an independently
    /// authenticated owner registry together with the exact key pin.
    #[must_use]
    pub fn public_key_bytes(&self) -> &[u8] {
        &self.public_key
    }

    /// The hybrid KEM / AEAD policy this wrapper seals DEKs with.
    #[must_use]
    pub fn policy(&self) -> CryptoPolicy {
        self.policy
    }
}

impl std::fmt::Debug for LocalHpkeDekWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalHpkeDekWrapper")
            .field("key_id", &self.key_id)
            .field("key_generation", &self.key_generation)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl DekWrapper for LocalHpkeDekWrapper {
    fn profile_id(&self) -> &str {
        LOCAL_HPKE_PROFILE_ID
    }

    fn key_id(&self) -> &str {
        &self.key_id
    }

    fn key_generation(&self) -> u32 {
        self.key_generation
    }

    fn public_wrap_pin(&self) -> Option<[u8; 32]> {
        public_pin(
            &self.key_id,
            self.key_generation,
            self.policy,
            &self.public_key,
        )
    }

    fn wrap_dek(&self, dek: &[u8], aad: &[u8]) -> SecretsResult<Vec<u8>> {
        wrap_public(self.policy, &self.public_key, dek, aad)
    }

    fn unwrap_dek(
        &self,
        wrapped: &[u8],
        key_generation: u32,
        aad: &[u8],
    ) -> SecretsResult<Zeroizing<Vec<u8>>> {
        if key_generation != self.key_generation {
            return Err(SecretsError::KeyGenerationMismatch {
                key_id: self.key_id.clone(),
                expected: self.key_generation,
                found: key_generation,
            });
        }
        let suite = suite_for(self.policy.kem, self.policy.aead)?;
        let envelope = HpkeEnvelope::from_bytes(wrapped).map_err(SecretsError::EnvelopeDecode)?;
        if envelope.suite() != suite {
            return Err(SecretsError::Open(hpke_authentication_failed()));
        }
        let recipient =
            recipient_private_key(self.policy.kem, suite, self.root_seed.expose_secret())?;
        envelope
            .open(&recipient, LOCAL_HPKE_INFO_V3, aad)
            .map(Zeroizing::new)
            .map_err(SecretsError::Open)
    }
}

/// One canonical commitment for the exact policy, identity, generation and
/// actual hybrid recipient public bytes. Never accept a key name as a pin.
fn public_pin(
    key_id: &str,
    generation: u32,
    policy: CryptoPolicy,
    public: &[u8],
) -> Option<[u8; 32]> {
    let identity = serde_json::to_vec(&(
        "harwness.secrets.public-wrap.v1",
        LOCAL_HPKE_PROFILE_ID,
        key_id,
        generation,
        policy,
        public,
    ))
    .ok()?;
    Some(Sha256::digest(identity).into())
}

fn wrap_public(
    policy: CryptoPolicy,
    public: &[u8],
    dek: &[u8],
    aad: &[u8],
) -> SecretsResult<Vec<u8>> {
    let suite = suite_for(policy.kem, policy.aead)?;
    let recipient =
        RecipientPublicKey::from_bytes(suite.kem(), public).map_err(SecretsError::Seal)?;
    HpkeEnvelope::seal(suite, &recipient, LOCAL_HPKE_INFO_V3, aad, dek)
        .map(|envelope| envelope.to_bytes())
        .map_err(SecretsError::Seal)
}

/// Public-key-only V3 producer, interoperable with LocalHpkeDekWrapper.
/// It contains no local seed, private key, KMS access or unwrap authority.
/// An independently authenticated expected pin is required at construction:
/// the producer cannot trust a pin supplied alongside unverified key bytes.
pub struct PublicHpkeDekWrapper {
    key_id: String,
    generation: u32,
    policy: CryptoPolicy,
    public: Vec<u8>,
    pin: [u8; 32],
}
/// Only public data; never a secret envelope, key seed or grant.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicRecipientDescriptor {
    key_id: String,
    generation: u32,
    policy: CryptoPolicy,
    public: Vec<u8>,
}
const MAX_PUBLIC_DESCRIPTOR_BYTES: usize = 32_768;

impl PublicHpkeDekWrapper {
    /// Encodes only the public key, its name/generation and suite. The
    /// expected pin is deliberately not included in the untrusted envelope.
    /// A separately authenticated owner channel must supply it on receipt.
    pub fn encode_public_descriptor(&self) -> SecretsResult<Vec<u8>> {
        let descriptor = PublicRecipientDescriptor {
            key_id: self.key_id.clone(),
            generation: self.generation,
            policy: self.policy,
            public: self.public.clone(),
        };
        let bytes = serde_json::to_vec(&descriptor)
            .map_err(|_| invalid_identity("public descriptor encoding"))?;
        if bytes.len() > MAX_PUBLIC_DESCRIPTOR_BYTES {
            return Err(invalid_identity("public descriptor size"));
        }
        Ok(bytes)
    }
    /// Parses bounded canonical public metadata then checks it against the
    /// independently pinned actual recipient. Decoding cannot authorize a
    /// source disclosure; this returns only a wrap-only capability.
    pub fn decode_pinned_descriptor(bytes: &[u8], expected: [u8; 32]) -> SecretsResult<Self> {
        if bytes.is_empty() || bytes.len() > MAX_PUBLIC_DESCRIPTOR_BYTES || expected == [0; 32] {
            return Err(invalid_identity("public descriptor size or pin"));
        }
        let d: PublicRecipientDescriptor = serde_json::from_slice(bytes)
            .map_err(|_| invalid_identity("public descriptor syntax"))?;
        if serde_json::to_vec(&d)
            .map_err(|_| invalid_identity("public descriptor encoding"))?
            .as_slice()
            != bytes
        {
            return Err(invalid_identity("noncanonical public descriptor"));
        }
        Self::from_pinned(d.key_id, d.generation, d.policy, d.public, expected)
    }
    pub fn from_pinned(
        key_id: impl Into<String>,
        generation: u32,
        policy: CryptoPolicy,
        public: Vec<u8>,
        expected: [u8; 32],
    ) -> SecretsResult<Self> {
        let key_id = key_id.into();
        validate_wrapper_identity(&key_id, LOCAL_HPKE_PROFILE_ID)?;
        let suite = suite_for(policy.kem, policy.aead)?;
        // Validate the actual hybrid key before accepting the capability.
        RecipientPublicKey::from_bytes(suite.kem(), &public).map_err(SecretsError::Seal)?;
        if expected == [0; 32] || public_pin(&key_id, generation, policy, &public) != Some(expected)
        {
            return Err(SecretsError::DekWrapperMismatch {
                field: "public recipient key".into(),
            });
        }
        Ok(Self {
            key_id,
            generation,
            policy,
            public,
            pin: expected,
        })
    }
}
impl DekWrapper for PublicHpkeDekWrapper {
    fn profile_id(&self) -> &str {
        LOCAL_HPKE_PROFILE_ID
    }
    fn key_id(&self) -> &str {
        &self.key_id
    }
    fn key_generation(&self) -> u32 {
        self.generation
    }
    fn public_wrap_pin(&self) -> Option<[u8; 32]> {
        Some(self.pin)
    }
    fn wrap_dek(&self, dek: &[u8], aad: &[u8]) -> SecretsResult<Vec<u8>> {
        wrap_public(self.policy, &self.public, dek, aad)
    }
    fn unwrap_dek(
        &self,
        _wrapped: &[u8],
        _generation: u32,
        _aad: &[u8],
    ) -> SecretsResult<Zeroizing<Vec<u8>>> {
        Err(SecretsError::DekWrapperUnavailable {
            profile: LOCAL_HPKE_PROFILE_ID.into(),
            reason: "public-only wrapping capability".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};

    fn wrapper(generation: u32) -> TestResult<LocalHpkeDekWrapper> {
        Ok(LocalHpkeDekWrapper::new(
            "secrets/dek-wrap",
            generation,
            CryptoPolicy::strongest(),
            SecretBox::new(vec![0xA5_u8; 32].into_boxed_slice()),
        )?)
    }

    #[test]
    fn local_wrapper_round_trips_and_binds_aad() -> TestResult {
        let wrapper = wrapper(3)?;
        let dek = [0x42_u8; 32];
        let wrapped = wrapper.wrap_dek(&dek, b"aad")?;

        assert_eq!(wrapper.unwrap_dek(&wrapped, 3, b"aad")?.as_slice(), dek);
        assert!(matches!(
            wrapper.unwrap_dek(&wrapped, 3, b"other-aad"),
            Err(SecretsError::Open(_))
        ));
        Ok(())
    }

    #[test]
    fn public_wrapper_has_no_unwrap_authority_and_rejects_substituted_actual_key() -> TestResult {
        let owner = wrapper(3)?;
        let pin = owner
            .public_wrap_pin()
            .ok_or(TestError::Unexpected("owner pin".into()))?;
        let public = owner.public_key_bytes().to_vec();
        let receiver = PublicHpkeDekWrapper::from_pinned(
            owner.key_id(),
            3,
            owner.policy(),
            public.clone(),
            pin,
        )?;
        assert_eq!(receiver.public_wrap_pin(), Some(pin));
        let record = crate::envelope::seal_v3(
            &receiver,
            &CryptoPolicy::strongest(),
            crate::SecretId::new(),
            b"synthetic IR",
        )?;
        assert_eq!(
            crate::envelope::open_v3(&owner, &record)?
                .expose_secret()
                .as_ref(),
            b"synthetic IR"
        );
        assert!(crate::envelope::open_v3(&receiver, &record).is_err());
        let other = LocalHpkeDekWrapper::new(
            owner.key_id(),
            3,
            owner.policy(),
            SecretBox::new(vec![8; 32].into_boxed_slice()),
        )?;
        assert_ne!(other.public_wrap_pin(), Some(pin));
        assert!(
            PublicHpkeDekWrapper::from_pinned(
                owner.key_id(),
                3,
                owner.policy(),
                other.public_key_bytes().to_vec(),
                pin
            )
            .is_err()
        );
        assert!(
            PublicHpkeDekWrapper::from_pinned(
                owner.key_id(),
                4,
                owner.policy(),
                public.clone(),
                pin
            )
            .is_err()
        );
        assert!(
            PublicHpkeDekWrapper::from_pinned("other/key", 3, owner.policy(), public.clone(), pin)
                .is_err()
        );
        assert!(
            PublicHpkeDekWrapper::from_pinned(
                owner.key_id(),
                3,
                CryptoPolicy::ml_kem_768_p256(),
                public,
                pin
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn public_descriptor_roundtrip_requires_independent_pin_and_canonical_bytes() -> TestResult {
        let owner = wrapper(3)?;
        let pin = owner
            .public_wrap_pin()
            .ok_or(TestError::Unexpected("owner pin".into()))?;
        let public = PublicHpkeDekWrapper::from_pinned(
            owner.key_id(),
            3,
            owner.policy(),
            owner.public_key_bytes().to_vec(),
            pin,
        )?;
        let encoded = public.encode_public_descriptor()?;
        let parsed: serde_json::Value = serde_json::from_slice(&encoded)
            .map_err(|_| TestError::Unexpected("descriptor JSON".into()))?;
        assert_eq!(parsed.as_object().map(|o| o.len()), Some(4));
        assert!(parsed.get("seed").is_none() && parsed.get("pin").is_none());
        let decoded = PublicHpkeDekWrapper::decode_pinned_descriptor(&encoded, pin)?;
        let wrapped = decoded.wrap_dek(&[0x42; 32], b"synthetic handoff")?;
        assert_eq!(
            owner
                .unwrap_dek(&wrapped, 3, b"synthetic handoff")?
                .as_slice(),
            [0x42; 32]
        );
        assert!(
            decoded
                .unwrap_dek(&wrapped, 3, b"synthetic handoff")
                .is_err()
        );
        assert!(PublicHpkeDekWrapper::decode_pinned_descriptor(&encoded, [0; 32]).is_err());
        let other = LocalHpkeDekWrapper::new(
            owner.key_id(),
            3,
            owner.policy(),
            SecretBox::new(vec![8; 32].into_boxed_slice()),
        )?;
        assert!(
            PublicHpkeDekWrapper::decode_pinned_descriptor(
                &encoded,
                other
                    .public_wrap_pin()
                    .ok_or(TestError::Unexpected("other pin".into()))?
            )
            .is_err()
        );
        let mut trailing = encoded.clone();
        trailing.push(b' ');
        assert!(PublicHpkeDekWrapper::decode_pinned_descriptor(&trailing, pin).is_err());
        let mut changed = parsed.clone();
        changed["generation"] = serde_json::json!(4);
        assert!(
            PublicHpkeDekWrapper::decode_pinned_descriptor(
                &serde_json::to_vec(&changed)
                    .map_err(|_| TestError::Unexpected("encode".into()))?,
                pin
            )
            .is_err()
        );
        let mut injected = parsed;
        injected["pin"] = serde_json::json!(pin);
        assert!(
            PublicHpkeDekWrapper::decode_pinned_descriptor(
                &serde_json::to_vec(&injected)
                    .map_err(|_| TestError::Unexpected("encode".into()))?,
                pin
            )
            .is_err()
        );
        assert!(PublicHpkeDekWrapper::decode_pinned_descriptor(&vec![b'x'; 32769], pin).is_err());
        Ok(())
    }

    #[test]
    fn local_wrapper_refuses_a_foreign_generation_with_a_typed_error() -> TestResult {
        let wrapper = wrapper(3)?;
        let wrapped = wrapper.wrap_dek(&[0x42_u8; 32], b"aad")?;

        match wrapper.unwrap_dek(&wrapped, 2, b"aad") {
            Err(SecretsError::KeyGenerationMismatch {
                key_id,
                expected: 3,
                found: 2,
            }) if key_id == "secrets/dek-wrap" => Ok(()),
            other => Err(TestError::Unexpected(format!(
                "KeyGenerationMismatch erwartet, erhalten: {:?}",
                other.map(|_| "Ok")
            ))),
        }
    }

    #[test]
    fn wrapper_identity_validation_follows_crypt_guard_key_names() {
        assert!(validate_wrapper_identity("secrets/dek-wrap", "local-hpke-v1").is_ok());
        for (key_id, profile) in [
            ("no-slash", "local-hpke-v1"),
            ("/id", "local-hpke-v1"),
            ("ns/", "local-hpke-v1"),
            ("ns/a/b", "local-hpke-v1"),
            (".ns/id", "local-hpke-v1"),
            ("ns/id with space", "local-hpke-v1"),
            ("ns/id", ""),
        ] {
            assert!(
                matches!(
                    validate_wrapper_identity(key_id, profile),
                    Err(SecretsError::InvalidDekWrapperIdentity { .. })
                ),
                "{key_id:?}/{profile:?} must be refused"
            );
        }
        assert!(matches!(
            LocalHpkeDekWrapper::new(
                "not-a-key-ref",
                0,
                CryptoPolicy::strongest(),
                SecretBox::new(vec![0xA5_u8; 32].into_boxed_slice()),
            ),
            Err(SecretsError::InvalidDekWrapperIdentity { .. })
        ));
    }

    #[test]
    fn crypt_guard_key_version_is_generation_plus_one() {
        assert_eq!(crypt_guard_key_version(0).map(NonZeroU32::get), Some(1));
        assert_eq!(crypt_guard_key_version(6).map(NonZeroU32::get), Some(7));
        assert_eq!(crypt_guard_key_version(u32::MAX), None);
        assert_eq!(key_generation_from_crypt_guard(NonZeroU32::MIN), 0);
        for generation in [0, 1, 41, u32::MAX - 1] {
            assert_eq!(
                crypt_guard_key_version(generation).map(key_generation_from_crypt_guard),
                Some(generation)
            );
        }
    }
}
