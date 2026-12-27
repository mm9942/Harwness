//! In-process Android owner only. No signer, session or approval crosses UniFFI.
use super::{MobileAppOwnerVisit, MobileCore, pinned_onion};
use harw_app_paired_ffi::{
    MobileVisit, ObservePage,
    node::{Custody, Installation, NodeEnrollment},
    registry::{AndroidCaller, Association, CallerRegistry, Decision},
};
use harw_session_remote::RemotePort;
use harw_app_paired_ffi::companion::{Attachment, InstallationChallenge, InstallationService};
use harw_node_transport::{ML_DSA_65_SIGNATURE_LEN, SignFuture, SignerError, node_key_fingerprint};
use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair};
use std::sync::{Arc, atomic::Ordering};

/// Authenticated package service state. Callbacks must never re-enter the SDK
/// or MobileCore. A missing record, IPC death or lock contention returns None.
/// AndroidCaller comes from OS facts for the still-live, pinned incoming UID.
/// Membership is a separate enrolled owner decision, never platform extras.
pub(crate) trait CurrentOwner: Send + Sync + 'static {
    fn installed(&self) -> Option<AndroidCaller>;
    // Resolve the local profile selection to its independently approved remote scope.
    fn membership(&self, android_profile: &str) -> Option<Association>;
    fn approved(&self, binding: &[u8; 32]) -> Option<Decision>;
    fn existing_keys(&self, member: &Association) -> Option<Custody>;
    // Independent, authenticated issuer record including the association
    // commitment and installation public key. Never synthesize from IPC.
    fn attachment(&self, binding: &[u8; 32]) -> Option<Attachment>;
    // Atomically consume a fresh reviewed Binder action for the installation,
    // including the exact request (revision or result digest), binding, caller
    // and visit. A consumed or cancelled approval is never re-armed on failure.
    // Only the existing protected installation role may supply this handle.
    fn take_action(&self, visit: &Arc<MobileAppOwnerVisit>,
        proof: &InstallationChallenge<'_>) -> Option<Arc<InstallationKey>>;
}

/// The enrollment owner opens an existing installation role for one action.
/// No node signer, seed import/generation, foreign constructor or raw sign API.
pub(crate) struct InstallationKey(PqdsaKeyPair);

impl InstallationKey {
    pub(crate) fn from_enrolled(key: PqdsaKeyPair, member: &Association) -> Option<Self> {
        member.companion_commitment()?;
        (node_key_fingerprint(key.public_key().as_ref())? == member.installation.installation_key)
            .then_some(Self(key))
    }
}

struct AppAttribution {
    pin: std::sync::Weak<MobileAppOwnerVisit>,
    source: Arc<dyn CurrentOwner>,
    member: Association,
}

impl AppAttribution {
    fn active(&self) -> Option<Arc<MobileAppOwnerVisit>> {
        let pin = self.pin.upgrade()?;
        let shared = pin.owner.upgrade()?;
        if !pin.foreground.load(Ordering::Acquire) || pin.closed.load(Ordering::Acquire)
            || pin.stop.is_cancelled()
            || !shared.app_owner_pin.try_lock().ok()?.ptr_eq(&self.pin) {
            return None;
        }
        {
            let state = shared.state.try_lock().ok()?;
            if state.profile_epoch != pin.profile_epoch || state.route_policy_epoch != pin.policy_epoch
                || !pin.link.ptr_eq(&Arc::downgrade(&pinned_onion(&state)?)) { return None; }
        }
        if self.source.installed()? != self.member.caller
            || self.source.membership(&pin.profile_id)? != self.member { return None; }
        Some(pin)
    }

    fn sign_approved(&self, proof: &InstallationChallenge<'_>) -> Option<Vec<u8>> {
        let d = proof.decision();
        let binding = d.issued.binding;
        let exact = || {
            let a = self.current(&binding)?;
            if a.association != proof.association() || &a.decision != d
                || proof.request().job() != &d.issued.job { return None; }
            Some(a.public_key)
        };
        let public = exact()?;
        let transcript = harw_protocol::app_adapter::companion::transcript(
            proof.association(), binding, proof.request(), proof.nonce())?;
        if transcript.as_slice() != proof.transcript() { return None; }
        let pin = self.active()?;
        let key = self.source.take_action(&pin, proof)?;
        if key.0.public_key().as_ref() != public.as_slice() || exact()? != public { return None; }
        let mut sig = vec![0; ML_DSA_65_SIGNATURE_LEN];
        if key.0.sign(&transcript, &mut sig).ok()? != sig.len() || exact()? != public {
            return None;
        }
        Some(sig)
    }
}

impl InstallationService for AppAttribution {
    fn current(&self, binding: &[u8; 32]) -> Option<Attachment> {
        self.active()?;
        let a = self.source.attachment(binding)?;
        let d = &a.decision;
        if d.association != self.member || d.issued.installation != self.member.installation
            || &d.issued.binding != binding || d.issued.expires <= std::time::SystemTime::now()
            || self.source.approved(binding)?.ne(d)
            || self.member.companion_commitment()? != a.association
            || node_key_fingerprint(&a.public_key)? != self.member.installation.installation_key {
            return None;
        }
        self.active()?;
        Some(a)
    }

    fn sign<'a>(&'a self, proof: &'a InstallationChallenge<'a>) -> SignFuture<'a> {
        Box::pin(async move {
            self.sign_approved(proof).ok_or_else(|| SignerError::new("installation action unavailable"))
        })
    }
}

impl MobileCore {
    /// Retain this actual object across review. A successor can share a label.
    pub(crate) fn app_owner_for_review(&self) -> Option<Arc<MobileAppOwnerVisit>> {
        let pin = self.shared.app_owner_pin.try_lock().ok()?.upgrade()?;
        (pin.foreground.load(Ordering::Acquire) && !pin.closed.load(Ordering::Acquire)
            && !pin.stop.is_cancelled()).then_some(pin)
    }

    /// Called serially by the native owner for the first authorized binding.
    /// Additional references must use the installed enrollment on this pin.
    pub(crate) fn install_approved_app(
        &self,
        pin: &Arc<MobileAppOwnerVisit>,
        source: Arc<dyn CurrentOwner>,
        reference: u64,
        binding: [u8; 32],
        observe: Option<ObservePage>,
    ) -> Option<()> {
        let current = || self.app_owner_for_review().is_some_and(|p| Arc::ptr_eq(&p, pin));
        if !current() || pin.enrollment.get().is_some() || reference == 0
            || binding == [0; 32] || !pin.owner.ptr_eq(&Arc::downgrade(&self.shared)) {
            return None;
        }
        let member = source.membership(&pin.profile_id)?;
        let caller = source.installed()?;
        let approved = source.approved(&binding)?;
        let installation = &member.installation;
        if member.caller != caller || caller.uid != pin.caller_uid
            || caller.package != pin.caller_package || caller.current_certificate != pin.signer
            || member.member_node.as_str() != self.enrollment.node_id.as_str()
            || approved.association != member
            || &approved.issued.installation != installation || approved.issued.binding != binding {
            return None;
        }
        let custody = source.existing_keys(&member)?;
        let dir = &custody.directory;
        if Arc::ptr_eq(&custody.intent, &custody.recipient)
            || !dir.is_absolute() || !dir.is_dir() || dir.canonicalize().ok()?.as_path() != dir.as_path()
            || dir.file_name()?.to_str()? != hex::encode(installation.partition) {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if dir.metadata().ok()?.permissions().mode() & 0o077 != 0 { return None; }
        }
        let inspect = source.clone();
        let membership = source.clone();
        let profile_id = pin.profile_id.clone();
        let decision = source.clone();
        let registry = CallerRegistry::bind(&self.local, &custody,
            move || inspect.installed(),
            move || membership.membership(&profile_id),
            move |id| decision.approved(id))?;
        if member.member_key != installation.installation_key {
            let service = Arc::new(AppAttribution {
                pin: Arc::downgrade(pin), source: source.clone(), member: member.clone(),
            });
            if !registry.attach_companion(service) { return None; }
        }
        // Recheck the exact native facts around callback installation.
        if source.membership(&pin.profile_id)? != member || source.installed()? != caller
            || source.approved(&binding)? != approved || !registry.current() {
            return None;
        }

        let owner = pin.owner.clone();
        let original = pin.link.clone();
        let epoch = pin.profile_epoch;
        let policy = pin.policy_epoch;
        let (port, profile) = {
            let state = self.shared.state.try_lock().ok()?;
            let link = pinned_onion(&state)?;
            if state.profile_epoch != epoch || state.route_policy_epoch != policy
                || !original.ptr_eq(&Arc::downgrade(&link)) { return None; }
            (link.backend.app_owner_port()?, state.profile.clone()?)
        };
        let descriptor = serde_json::to_string(&profile.profile).ok()?;
        let gateway = harwness_sdk::ConnectionProfile::from_json(&descriptor).ok()?;
        let stop = pin.stop.clone();
        let resolve = move |expected: &Installation| -> Option<Arc<RemotePort>> {
            if stop.is_cancelled() || profile.profile.server_node_id != expected.gateway {
                return None;
            }
            let shared = owner.upgrade()?;
            let link = original.upgrade()?;
            let state = shared.state.try_lock().ok()?;
            if state.profile_epoch != epoch || state.route_policy_epoch != policy
                || !state.profile.as_ref()?.same_route_authority(&profile)
                || !Arc::ptr_eq(&pinned_onion(&state)?, &link) { return None; }
            link.backend.app_owner_port()
        };
        // No locks, new transport or replacement connection. A distinct
        // companion peer still needs independent server-side caller proof.
        let visit = MobileVisit::capture(&port, pin.stop.clone(),
            self.runtime.as_ref()?.handle().clone(), installation.clone(),
            &self.local, registry, &gateway, resolve)?;
        let node = NodeEnrollment::from_mobile(visit, installation.clone(), custody)?;
        if !current() || !node.admit_mobile(reference, &binding, observe)
            || pin.enrollment.set(node.clone()).is_err() {
            node.disconnect();
            return None;
        }
        if !current() || source.approved(&binding).as_ref() != Some(&approved)
            || !node.install() || !current() {
            pin.retire();
            return None;
        }
        Some(())
    }

    /// A response reader or another reviewed job requires its own decision.
    /// The original registry, carrier, private keys and grant fence stay fixed.
    pub(crate) fn admit_app_reference(
        &self, pin: &Arc<MobileAppOwnerVisit>, reference: u64, binding: [u8; 32],
        observe: Option<ObservePage>,
    ) -> Option<()> {
        let current = || self.app_owner_for_review().is_some_and(|p| Arc::ptr_eq(&p, pin));
        if !current() { return None; }
        let node = pin.enrollment.get()?;
        if !node.admit_mobile(reference, &binding, observe) { return None; }
        if !current() { node.revoke(reference); return None; }
        Some(())
    }
}
