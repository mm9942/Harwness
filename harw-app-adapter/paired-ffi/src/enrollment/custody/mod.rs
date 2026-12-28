//! Encrypted, immutable, local installation-key record. The protected native
//! owner supplies a private existing partition directory and its independently
//! pinned wrapping key. No raw seed import/export, generic signature, job
//! admission or automatic replacement of lost/corrupt custody.
use super::{EnrollmentDecision, sign_reviewed};
mod platform;
mod review_ledger;
mod wrapping;
use crate::registry::AndroidCaller;
use aws_lc_rs::{
    rand,
    signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair},
};
use harw_job_store::{RecordStore, StoreError, StoreRecord};
use harw_node_transport::node_key_fingerprint;
use harw_secrets::{CryptoPolicy, DekWrapper, SecretId, SecretRecord, envelope};
pub use platform::{
    CurrentWrappingOwner, EnrollmentWrappingError, EnrollmentWrappingPermit,
    EnrollmentWrappingSeedSink, EnrollmentWrappingStorage, WrappingLoad, WrappingOwnerState,
    prepare_platform_wrapping,
};
pub use review_ledger::{
    CurrentWrappingReviewSource, DurableWrappingOwner, InstallationCreateApproval,
    WrappingCreateApproval,
};
use secrecy::{ExposeSecret, SecretVec};
use serde::{Deserialize, Serialize};
use std::path::Path;
pub use wrapping::{InstallationWrappingContext, PreparedInstallationWrapper};
type Digest = [u8; 32];
const BODY: &[u8] = b"harwness.companion.installation-key.v1\0";

/// The existing protected owner derives these facts from its actual OS
/// installation, carrier/member, private partition and independent key roles.
/// `owner` binds the existing authenticated owner/tenant/profile/device scope;
/// it is not itself an authorization or public enrollment identifier.
#[derive(Clone, PartialEq, Eq)]
pub struct InstallationKeyScope {
    pub owner: Digest,
    pub partition: Digest,
    pub caller: AndroidCaller,
    pub carrier_key: Digest,
    pub intent_pin: Digest,
    pub recipient_pin: Digest,
    pub wrap_pin: Digest,
}
impl InstallationKeyScope {
    fn commitment(&self) -> Option<Digest> {
        let c = &self.caller;
        let pins = [
            self.owner,
            self.partition,
            c.instance,
            c.current_certificate,
            self.carrier_key,
            self.intent_pin,
            self.recipient_pin,
            self.wrap_pin,
        ];
        if pins.contains(&[0; 32])
            || self.intent_pin == self.recipient_pin
            || self.wrap_pin == self.intent_pin
            || self.wrap_pin == self.recipient_pin
            || self.wrap_pin == self.carrier_key
            || c.uid == 0
            || c.package.trim().is_empty()
            || c.package.len() > 255
            || c.package.chars().any(char::is_control)
        {
            return None;
        }
        let bytes = serde_json::to_vec(&(
            self.owner,
            self.partition,
            c.uid,
            c.android_user,
            &c.package,
            c.instance,
            c.current_certificate,
            self.carrier_key,
            self.intent_pin,
            self.recipient_pin,
            self.wrap_pin,
        ))
        .ok()?;
        Some(blake3::derive_key(
            "harwness.companion.installation-key.scope.v1",
            &bytes,
        ))
    }
    fn record_id(&self) -> String {
        blake3::Hash::from_bytes(blake3::derive_key(
            "harwness.companion.installation-key.record.v1",
            &self.partition,
        ))
        .to_hex()
        .to_string()
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    sealed: SecretRecord,
}
impl StoreRecord for Row {
    fn record_id(&self) -> &str {
        &self.id
    }
}

/// Key handle never exposes private bytes or a raw signer.
pub struct InstallationKeyHandle {
    key: PqdsaKeyPair,
    scope: InstallationKeyScope,
    pin: Digest,
}
impl InstallationKeyHandle {
    pub fn fingerprint(&self) -> Digest {
        self.pin
    }
    pub fn public_key(&self) -> &[u8] {
        self.key.public_key().as_ref()
    }
    /// Existing protected owner supplies fresh custody scope and exact
    /// independent enrollment claim. The only signing domain is enrollment.
    pub fn sign_enrollment(
        &self,
        expected: &EnrollmentDecision,
        current_scope: impl Fn() -> Option<InstallationKeyScope>,
        current_review: impl Fn() -> Option<EnrollmentDecision>,
        claim: impl FnOnce(&EnrollmentDecision) -> bool,
    ) -> Option<Vec<u8>> {
        let m = &expected.member;
        if m.caller != self.scope.caller
            || m.installation.partition != self.scope.partition
            || m.member_key != self.scope.carrier_key
            || m.intent_pin != self.scope.intent_pin
            || m.recipient_pin != self.scope.recipient_pin
            || m.installation.installation_key != self.pin
        {
            return None;
        }
        sign_reviewed(
            expected,
            &self.key,
            || {
                if current_scope().as_ref() != Some(&self.scope) {
                    return None;
                }
                current_review()
            },
            claim,
        )
    }
}

// Require the existing owner-prepared directory and compare the actual opened
// handle rather than trusting a second pathname lookup. Never create a new
// private partition implicitly on a failed open. Android/Linux only.
#[cfg(unix)]
fn store<R: StoreRecord>(root: &Path, create: bool) -> Option<RecordStore<R>> {
    use std::os::unix::fs::MetadataExt;
    if !root.is_absolute() || root.canonicalize().ok()?.as_path() != root {
        return None;
    }
    let pre = root.metadata().ok()?;
    if !pre.is_dir() || pre.mode() & 0o077 != 0 {
        return None;
    }
    let opened = if create {
        RecordStore::create_ambient(root).ok()?
    } else {
        RecordStore::open_existing_ambient(root).ok()??
    };
    let meta = opened
        .root_dir()
        .try_clone()
        .ok()?
        .into_std_file()
        .metadata()
        .ok()?;
    (meta.is_dir()
        && meta.mode() & 0o077 == 0
        && (meta.dev(), meta.ino()) == (pre.dev(), pre.ino()))
        .then_some(opened)
}
#[cfg(not(unix))]
fn store<R: StoreRecord>(_root: &Path, _create: bool) -> Option<RecordStore<R>> {
    None
}

fn decode(
    store: &RecordStore<Row>,
    wrapper: &dyn DekWrapper,
    scope: &InstallationKeyScope,
    expected: Digest,
) -> Option<InstallationKeyHandle> {
    if expected == [0; 32] || wrapper.public_wrap_pin() != Some(scope.wrap_pin) {
        return None;
    }
    let id = scope.record_id();
    let row = store.load(&id).ok()?;
    let policy = CryptoPolicy::strongest();
    if row.id != id
        || row.sealed.kem_algo != policy.kem
        || row.sealed.aead_algo != policy.aead
        || row.sealed.key_generation != Some(wrapper.key_generation())
    {
        return None;
    }
    let plain = envelope::open_v3(wrapper, &row.sealed).ok()?;
    let body = plain.expose_secret().strip_prefix(BODY)?;
    if body.len() != 96 || body[..32] != scope.commitment()? || body[32..64] != expected {
        return None;
    }
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &body[64..]).ok()?;
    if node_key_fingerprint(key.public_key().as_ref())? != expected || expected == scope.carrier_key
    {
        return None;
    }
    Some(InstallationKeyHandle {
        key,
        scope: scope.clone(),
        pin: expected,
    })
}

/// Create exactly once after a separately reviewed local generation decision.
/// The trusted owner must atomically consume that decision; duplicate or
/// uncertain persistence cannot be retried as another fresh creation. Public
/// key is returned only after durable sealed record readback. A later restore
/// requires the independently retained expected public fingerprint.
pub fn create_key(
    root: &Path,
    wrapper: &dyn DekWrapper,
    scope: &InstallationKeyScope,
    current: impl Fn() -> Option<InstallationKeyScope>,
    claim_create: impl FnOnce() -> bool,
) -> Option<InstallationKeyHandle> {
    let commitment = scope.commitment()?;
    let live =
        || wrapper.public_wrap_pin() == Some(scope.wrap_pin) && current().as_ref() == Some(scope);
    if !live() || !claim_create() || !live() {
        return None;
    }
    let store = store(root, true)?;
    let id = scope.record_id();
    if !matches!(store.load(&id), Err(StoreError::NotFound { .. })) {
        return None;
    }
    let mut random = vec![0u8; 32];
    let filled = rand::fill(&mut random);
    let seed = SecretVec::new(random);
    filled.ok()?;
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.expose_secret()).ok()?;
    let pin = node_key_fingerprint(key.public_key().as_ref())?;
    if pin == scope.carrier_key || !live() {
        return None;
    }
    let mut raw = Vec::with_capacity(BODY.len() + 96);
    raw.extend(BODY);
    raw.extend(commitment);
    raw.extend(pin);
    raw.extend(seed.expose_secret());
    let body = SecretVec::new(raw);
    let sealed = envelope::seal_v3(
        wrapper,
        &CryptoPolicy::strongest(),
        SecretId::new(),
        body.expose_secret(),
    )
    .ok()?;
    if !live() {
        return None;
    }
    store.create_once(&Row { id, sealed }).ok()?;
    let restored = decode(&store, wrapper, scope, pin)?;
    live().then_some(restored)
}

/// Existing only. Missing, corrupted, replaced or wrong-pin record fails
/// closed; never manufactures a new identity on read or recovery.
pub fn open_key(
    root: &Path,
    wrapper: &dyn DekWrapper,
    scope: &InstallationKeyScope,
    expected: Digest,
    current: impl Fn() -> Option<InstallationKeyScope>,
) -> Option<InstallationKeyHandle> {
    scope.commitment()?;
    let live =
        || wrapper.public_wrap_pin() == Some(scope.wrap_pin) && current().as_ref() == Some(scope);
    if !live() {
        return None;
    }
    let handle = decode(&store(root, false)?, wrapper, scope, expected)?;
    live().then_some(handle)
}

#[cfg(test)]
mod tests;
