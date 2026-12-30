//! Derive a dedicated local HPKE wrapper from the OS-protected wrapping seed.
//! No installation signing key or credentials cross this boundary. A binding
//! is not a capability; the existing owner still supplies current scope and
//! separately consumes the installation-create/review decision.
use super::{Digest, InstallationKeyHandle, InstallationKeyScope, create_key, open_key};
use crate::registry::AndroidCaller;
use harw_secrets::{CryptoPolicy, DekWrapper, LocalHpkeDekWrapper};
use secrecy::{ExposeSecret, SecretBox};
use std::path::Path;

#[derive(Clone, PartialEq, Eq)]
pub struct InstallationWrappingContext {
    pub owner: Digest,
    pub partition: Digest,
    pub caller: AndroidCaller,
    pub carrier_key: Digest,
    pub intent_pin: Digest,
    pub recipient_pin: Digest,
}
impl InstallationWrappingContext {
    pub fn from_scope(scope: &InstallationKeyScope) -> Self {
        Self {
            owner: scope.owner,
            partition: scope.partition,
            caller: scope.caller.clone(),
            carrier_key: scope.carrier_key,
            intent_pin: scope.intent_pin,
            recipient_pin: scope.recipient_pin,
        }
    }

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
        ];
        if pins.contains(&[0; 32])
            || self.intent_pin == self.recipient_pin
            || self.carrier_key == self.intent_pin
            || self.carrier_key == self.recipient_pin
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
        ))
        .ok()?;
        Some(blake3::derive_key(
            "harwness.companion.installation-wrapping.context.v1",
            &bytes,
        ))
    }

    /// Canonical lowercase, nonzero 32-byte commitment for the dedicated
    /// Android record address/AAD. Derive only from protected owner facts.
    pub fn binding_hex(&self) -> Option<String> {
        let commitment = self.commitment()?;
        (commitment != [0; 32]).then(|| blake3::Hash::from_bytes(commitment).to_hex().to_string())
    }

    /// Prepare a tentative candidate from a freshly claimed OS seed. This
    /// cannot enroll or grant access by itself. A caller must persist the
    /// exact resulting public pin independently before future restoration.
    pub fn prepare_wrapper(
        &self,
        os_seed: SecretBox<[u8]>,
        current: impl Fn() -> Option<Self>,
    ) -> Option<PreparedInstallationWrapper> {
        if current().as_ref() != Some(self) || os_seed.expose_secret().len() != 32 {
            return None;
        }
        let context = self.commitment()?;
        let hex = self.binding_hex()?;
        // Independent random seed per OS slot, plus context-separated native
        // KEM key material even if a damaged OS adapter returns a reused seed.
        let mut derivation =
            blake3::Hasher::new_derive_key("harwness.companion.installation-wrapping.root.v1");
        derivation.update(&context);
        derivation.update(os_seed.expose_secret());
        let mut root = vec![0; 32];
        derivation.finalize_xof().fill(&mut root);
        let wrapper = LocalHpkeDekWrapper::new(
            format!("companion-installation/{hex}"),
            1,
            CryptoPolicy::strongest(),
            SecretBox::new(root.into_boxed_slice()),
        )
        .ok()?;
        let scope = InstallationKeyScope {
            owner: self.owner,
            partition: self.partition,
            caller: self.caller.clone(),
            carrier_key: self.carrier_key,
            intent_pin: self.intent_pin,
            recipient_pin: self.recipient_pin,
            wrap_pin: wrapper.public_wrap_pin()?,
        };
        scope.commitment()?;
        (current().as_ref() == Some(self)).then_some(PreparedInstallationWrapper { wrapper, scope })
    }

    /// Restore requires the independently retained current wrapping pin. A
    /// wrong or missing pin must not be reinterpreted as a new candidate.
    pub fn restore_wrapper(
        &self,
        os_seed: SecretBox<[u8]>,
        expected_pin: Digest,
        current: impl Fn() -> Option<Self>,
    ) -> Option<PreparedInstallationWrapper> {
        if expected_pin == [0; 32] {
            return None;
        }
        let prepared = self.prepare_wrapper(os_seed, current)?;
        (prepared.scope.wrap_pin == expected_pin).then_some(prepared)
    }
}

/// Private key material stays within the native wrapper; only the narrow
/// immutable installation custody operations are available on this object.
pub struct PreparedInstallationWrapper {
    wrapper: LocalHpkeDekWrapper,
    scope: InstallationKeyScope,
}
impl PreparedInstallationWrapper {
    pub fn scope(&self) -> &InstallationKeyScope {
        &self.scope
    }
    pub fn public_key(&self) -> &[u8] {
        self.wrapper.public_key_bytes()
    }
    pub fn create_installation(
        &self,
        root: &Path,
        current: impl Fn() -> Option<InstallationKeyScope>,
        claim_create: impl FnOnce() -> bool,
    ) -> Option<InstallationKeyHandle> {
        create_key(root, &self.wrapper, &self.scope, current, claim_create)
    }
    pub fn open_installation(
        &self,
        root: &Path,
        expected: Digest,
        current: impl Fn() -> Option<InstallationKeyScope>,
    ) -> Option<InstallationKeyHandle> {
        open_key(root, &self.wrapper, &self.scope, expected, current)
    }
}
