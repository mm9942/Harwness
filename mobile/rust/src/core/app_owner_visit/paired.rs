//! In-process Android owner only. No signer, session or approval crosses UniFFI.
use super::{MobileAppOwnerVisit, MobileCore, pinned_onion};
mod browser_review;
pub(super) mod job_owner;
mod wrapping_owner;
#[cfg(feature = "app-provider-management")]
pub(crate) mod series;
use harw_app_paired_ffi::enrollment::{EnrollmentDecision, custody::{InstallationKeyHandle, InstallationKeyScope}};
use harw_app_paired_ffi::{
    MobileVisit, ObservePage,
    node::{Custody, Installation, NodeEnrollment},
    registry::{AndroidCaller, Association, CallerRegistry, Decision},
};
use harw_session_remote::RemotePort;
use harw_app_paired_ffi::companion::{Attachment, InstallationChallenge, InstallationService};
use harw_app_paired_ffi::offer::{BrowserOfferAttachment, BrowserOfferDecision, BrowserOfferService, OfferSigningProof};
use harw_protocol::{PortError, app_adapter::page::offer::BrowserSourceOffer};
use harw_node_transport::{ML_DSA_65_SIGNATURE_LEN, SignFuture, SignerError, node_key_fingerprint};
use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair};
use std::sync::{Arc, atomic::Ordering};

/// Authenticated package service state. Callbacks must never re-enter the SDK
/// or MobileCore. A missing record, IPC death or lock contention returns None.
/// AndroidCaller comes from OS facts for the still-live, pinned incoming UID.
/// Membership is a separate enrolled owner decision, never platform extras.
pub(crate) trait CurrentOwner: Send + Sync + 'static {
    // Optional protected translation journal. A job grant alone never
    // enables a memory disclosure. No Binder-supplied numeric identity.
    #[cfg(feature = "app-provider-management")]
    fn series_snapshot(&self, _reference: u64) -> Option<series::Snapshot> { None }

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
    // Source transfer is pre-job, not a job approval alias. Existing native
    // job-only implementations remain closed until the owner implements all
    // three operations on its independent protected review ledger.
    fn browser_offer_attachment(&self, _visit: &[u8; 32]) -> Option<BrowserOfferAttachment> { None }
    fn claim_browser_offer(&self, _pin: &Arc<MobileAppOwnerVisit>, _decision: &BrowserOfferDecision) -> bool { false }
    fn take_browser_offer_key(&self, _pin: &Arc<MobileAppOwnerVisit>,
        _proof: &OfferSigningProof<'_>) -> Option<Arc<InstallationKey>> { None }
}

/// Independent pre-enrollment installer. It cannot grant a job or source
/// disclosure. Candidate and claim must come from the protected native owner
/// interaction and authenticated installer channel, never Binder extras.
pub(crate) trait CurrentEnrollmentReview: Send + Sync {
    fn installed(&self) -> Option<AndroidCaller>;
    fn current(&self, android_profile: &str) -> Option<EnrollmentDecision>;
    fn custody_scope(&self, android_profile: &str) -> Option<InstallationKeyScope>;
    fn claim(&self, visit: &Arc<MobileAppOwnerVisit>, decision: &EnrollmentDecision) -> bool;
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

pub(super) struct AppAttribution {
    pin: std::sync::Weak<MobileAppOwnerVisit>,
    source: Arc<dyn CurrentOwner>,
    member: Association,
    job_access: bool,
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
            let a = InstallationService::current(self, &binding)?;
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

    fn current_offer(&self, visit: &[u8; 32]) -> Option<BrowserOfferAttachment> {
        if self.job_access { return None; }
        self.active()?;
        let attachment = self.source.browser_offer_attachment(visit)?;
        let decision = &attachment.decision;
        if decision.expires <= std::time::SystemTime::now()
            || !attachment.matches_review(&self.member, *visit, decision.source) { return None; }
        self.active()?;
        Some(attachment)
    }

    fn sign_reviewed_offer(&self, proof: &OfferSigningProof<'_>) -> Option<Vec<u8>> {
        let decision = proof.decision();
        let challenge = proof.challenge();
        if challenge.association != self.member.companion_commitment()?
            || challenge.visit != decision.visit || challenge.recipient != decision.recipient_pin
            || !challenge.valid() { return None; }
        let exact = || {
            let attachment = self.current_offer(&decision.visit)?;
            (&attachment.decision == decision).then_some(attachment.installation_public)
        };
        let public = exact()?;
        let transcript = proof.ciphertext().signing_bytes(challenge)?;
        if transcript.as_slice() != proof.transcript() { return None; }
        let pin = self.active()?;
        // Protected owner must consume this typed claimed action, never a
        // job decision nor an arbitrary source-provided signing key.
        let key = self.source.take_browser_offer_key(&pin, proof)?;
        if key.0.public_key().as_ref() != public.as_slice() || exact()? != public { return None; }
        let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
        if key.0.sign(&transcript, &mut signature).ok()? != signature.len() || exact()? != public {
            return None;
        }
        Some(signature)
    }
}

impl BrowserOfferService for AppAttribution {
    fn current(&self, visit: &[u8; 32]) -> Option<BrowserOfferAttachment> {
        self.current_offer(visit)
    }

    fn claim(&self, decision: &BrowserOfferDecision) -> bool {
        let Some(before) = self.current_offer(&decision.visit) else { return false; };
        if &before.decision != decision { return false; }
        let Some(pin) = self.active() else { return false; };
        // The native protected owner atomically consumes the exact source
        // approval. Failure, cancellation or lost receipt never re-arms it.
        self.source.claim_browser_offer(&pin, decision)
            && self.current_offer(&decision.visit).is_some_and(|after|
                &after.decision == decision && after.installation_public == before.installation_public)
    }

    fn sign_offer<'a>(&'a self, proof: &'a OfferSigningProof<'a>) -> SignFuture<'a> {
        Box::pin(async move {
            self.sign_reviewed_offer(proof).ok_or_else(|| SignerError::new("browser disclosure action unavailable"))
        })
    }
}

impl InstallationService for AppAttribution {
    fn current(&self, binding: &[u8; 32]) -> Option<Attachment> {
        if !self.job_access { return None; }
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
    /// Pre-enrollment possession proof from the protected native installer.
    /// No raw signing FFI, key import, job admission or reconnect. The exact
    /// local review is consumed by its independent owner. The existing
    /// foreground Onion connection, OS installation and carrier remain pinned.
    pub(crate) fn sign_companion_enrollment_from_review(
        &self, pin: &Arc<MobileAppOwnerVisit>, expected: &EnrollmentDecision,
        key: &InstallationKeyHandle, source: &dyn CurrentEnrollmentReview,
    ) -> Option<Vec<u8>> {
        let current = || {
            let active = self.app_owner_for_review()?;
            if !Arc::ptr_eq(&active, pin) || !pin.owner.ptr_eq(&Arc::downgrade(&self.shared))
                || expected.member.caller.uid != pin.caller_uid
                || expected.member.caller.package != pin.caller_package
                || expected.member.caller.current_certificate != pin.signer
                || expected.member.member_node.as_str() != self.enrollment.node_id.as_str()
                || node_key_fingerprint(&self.local.identity.public_key)? != expected.member.member_key
            { return None; }
            {
                let state = self.shared.state.try_lock().ok()?;
                let profile = &state.profile.as_ref()?.profile;
                let gateway_key = hex::decode(&profile.server_public_key_hex).ok()?;
                if state.profile_epoch != pin.profile_epoch || state.route_policy_epoch != pin.policy_epoch
                    || !pin.link.ptr_eq(&Arc::downgrade(&pinned_onion(&state)?))
                    || profile.server_node_id != expected.member.installation.gateway
                    || node_key_fingerprint(&gateway_key)? != expected.member.installation.gateway_key
                { return None; }
            }
            if source.installed()? != expected.member.caller { return None; }
            let reviewed = source.current(&pin.profile_id)?;
            (&reviewed == expected).then_some(reviewed)
        };
        key.sign_enrollment(expected, || source.custody_scope(&pin.profile_id),
            current, |decision| source.claim(pin, decision))
    }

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
        let (visit, custody, _service) = self.capture_enrolled_visit(pin, source.clone(), &member, true)?;
        if source.approved(&binding)? != approved { return None; }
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
        #[cfg(feature = "app-provider-management")]
        if pin.series_service.set(_service).is_err() {
            pin.retire();
            return None;
        }
        // A source-only or ordinary job remains usable without this optional
        // second confirmation. No selection is constructed from its fields.
        #[cfg(feature = "app-provider-management")]
        series::offer_read(pin, reference, &approved);
        Some(())
    }

    /// Reuse only the current authenticated foreground link and enrollment.
    /// Browser disclosure receives a registry that cannot resolve any job decision.
    fn capture_enrolled_visit(
        &self, pin: &Arc<MobileAppOwnerVisit>, source: Arc<dyn CurrentOwner>,
        member: &Association, job_access: bool,
    ) -> Option<(Arc<MobileVisit>, Custody, Arc<AppAttribution>)> {
        let current = self.app_owner_for_review()?;
        let caller = source.installed()?;
        if !Arc::ptr_eq(&current, pin) || !pin.owner.ptr_eq(&Arc::downgrade(&self.shared))
            || caller.uid != pin.caller_uid || caller.package != pin.caller_package
            || caller.current_certificate != pin.signer || caller != member.caller
            || source.membership(&pin.profile_id)?.ne(member)
            || member.member_node.as_str() != self.enrollment.node_id.as_str() { return None; }
        let installation = &member.installation;
        let custody = source.existing_keys(member)?;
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
            move |id| if job_access { decision.approved(id) } else { None })?;
        let service = Arc::new(AppAttribution {
            pin: Arc::downgrade(pin), source: source.clone(), member: member.clone(), job_access,
        });
        if member.member_key != installation.installation_key && !registry.attach_companion(service.clone()) { return None; }
        // Recheck the exact native facts around callback installation.
        if service.active().is_none() || !registry.current() {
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
        service.active()?;
        Some((visit, custody, service))
    }

    /// Native review executor entry point. The protected caller supplies an
    /// independently authenticated gateway attachment and a current OS and
    /// enrollment reader, not values decoded from an app parcel. The source
    /// review is retired after the single attempt (including errors).
    pub(crate) async fn send_browser_offer_from_review(
        &self,
        pin: &Arc<MobileAppOwnerVisit>,
        member: Association,
        attachment: BrowserOfferAttachment,
        key: Arc<InstallationKey>,
        installed: impl Fn() -> Option<AndroidCaller> + Send + Sync + 'static,
        membership: impl Fn(&str) -> Option<Association> + Send + Sync + 'static,
        custody: impl Fn(&Association) -> Option<Custody> + Send + Sync + 'static,
        candidate: BrowserSourceOffer,
    ) -> Result<[u8;32], PortError> {
        let ticket = attachment.decision.visit;
        if !attachment.matches_review(&member, ticket, candidate.commitment()) {
            return Err(PortError::Revoked);
        }
        let owner = browser_review::BrowserReviewOwner::from_review(pin, member, attachment,
            key, installed, membership, custody).ok_or(PortError::Revoked)?;
        // If this future is cancelled, Drop of the scope revokes the review
        // even while another temporary Arc still exists in the transport.
        struct Retire(Arc<browser_review::BrowserReviewOwner>);
        impl Drop for Retire { fn drop(&mut self) { self.0.retire(); } }
        let _retire = Retire(owner.clone());
        self.send_reviewed_browser_offer(pin, owner, ticket, candidate).await
    }

    /// Native-only source transfer before any job reservation. Does not install
    /// a job handle, grant an operation or reconnect. The foreground owner has
    /// independently reviewed the exact source commitment and server ticket.
    pub(crate) async fn send_reviewed_browser_offer(
        &self, pin: &Arc<MobileAppOwnerVisit>, source: Arc<dyn CurrentOwner>,
        ticket: [u8; 32], candidate: BrowserSourceOffer,
    ) -> Result<[u8; 32], PortError> {
        let member = source.membership(&pin.profile_id).ok_or(PortError::Revoked)?;
        let (visit, _custody, service) = self.capture_enrolled_visit(pin, source, &member, false)
            .ok_or(PortError::Revoked)?;
        let attachment = service.current_offer(&ticket).ok_or(PortError::Revoked)?;
        if !attachment.matches_review(&member, ticket, candidate.commitment()) { return Err(PortError::Revoked); }
        visit.send_browser_offer(ticket, candidate, service).await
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

#[cfg(test)]
mod offer_tests {
    use super::*;

    #[cfg(feature = "app-provider-management")]
    #[test]
    fn series_job_only_owner_has_no_memory_authority() {
        assert!(JobOnly.series_snapshot(1).is_none());
    }

    // Existing job-only owners must never implicitly authorize source disclosure.
    struct JobOnly;
    impl CurrentOwner for JobOnly {
        fn installed(&self) -> Option<AndroidCaller> { None }
        fn membership(&self, _: &str) -> Option<Association> { None }
        fn approved(&self, _: &[u8; 32]) -> Option<Decision> { panic!("job approval consulted for source transfer") }
        fn existing_keys(&self, _: &Association) -> Option<Custody> { None }
        fn attachment(&self, _: &[u8; 32]) -> Option<Attachment> { panic!("job attachment consulted for source transfer") }
        fn take_action(&self, _: &Arc<MobileAppOwnerVisit>, _: &InstallationChallenge<'_>) -> Option<Arc<InstallationKey>> { panic!("job signer consulted for source transfer") }
    }

    #[test]
    fn job_only_owner_cannot_supply_browser_offer_attachment() {
        assert!(JobOnly.browser_offer_attachment(&[9; 32]).is_none());
    }

    #[test]
    fn detached_native_attribution_cannot_claim_or_read_either_route() {
        let member = Association {
            caller: AndroidCaller { uid: 10345, android_user: 0, package: "fixture.browser".into(), instance: [2; 32], current_certificate: [3; 32] },
            installation: Installation { partition: [4; 32], installation_key: [5; 32], signer: [6; 32], device: "device".into(), tenant: "tenant".into(), profile: "profile".into(), gateway: "gateway".into(), gateway_key: [7; 32], membership_revision: 10, host_epoch: 2 },
            member_node: harw_types::NodeId::try_from_str("enrolled-node").unwrap(), member_key: [8; 32], user: "owner".into(), revision: 1, intent_pin: [9; 32], recipient_pin: [10; 32],
        };
        let decision = BrowserOfferDecision { association: member.clone(), visit: [11; 32], source: [12; 32], recipient_identity: [13; 32], recipient_pin: [14; 32], expires: std::time::SystemTime::now() + std::time::Duration::from_secs(30) };
        for job_access in [false, true] {
            let service = AppAttribution { pin: std::sync::Weak::new(), source: Arc::new(JobOnly), member: member.clone(), job_access };
            assert!(BrowserOfferService::current(&service, &decision.visit).is_none());
            assert!(!BrowserOfferService::claim(&service, &decision));
            assert!(InstallationService::current(&service, &[15; 32]).is_none());
        }
    }
}
