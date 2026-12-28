//! One native foreground registration, created only by the independent
//! enrolled installer. Neither the app parcel nor the offer path is an issuer.
use super::{AndroidCaller, Association, Attachment, CallerRegistry, CurrentOwner, Custody,
    Decision, InstallationChallenge, InstallationKey, MobileAppOwnerVisit, MobileCore,
    ObservePage, node_key_fingerprint, pinned_onion};
use super::super::{Link, MobileJobRegistration, Shared, job_registration::ReviewedJobCaller};
use harw_app_paired_ffi::lookup_registered_app;
use std::{sync::{Arc, Mutex, OnceLock, Weak, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant, SystemTime}};

type ClaimAction = dyn Fn(&Arc<MobileAppOwnerVisit>, &InstallationChallenge<'_>)
    -> Option<Arc<InstallationKey>> + Send + Sync;

pub(in crate::core::app_owner_visit) struct JobOwner {
    core: Weak<Shared>,
    link: Weak<Link>,
    profile_epoch: u64,
    policy_epoch: u64,
    local_profile: String,
    registry: Weak<CallerRegistry>,
    expected: Attachment,
    custody: Mutex<Option<Custody>>,
    reference: u64,
    correlation: String,
    deadline: Instant,
    observe: Mutex<Option<ObservePage>>,
    visit: OnceLock<Weak<MobileAppOwnerVisit>>,
    revoked: AtomicBool,
    claim: Box<ClaimAction>,
    #[cfg(feature = "app-provider-management")]
    review: Option<super::series::JobReview>,
}

impl MobileCore {
    /// Native installer entry after its protected job review. The registry
    /// must belong to that review, be independently attached and remain
    /// owned by the installer. It must never call back into this registration.
    /// Profile is the local mapping selected by the owner. It is distinct
    /// from the remote profile committed by the enrolled association.
    pub(crate) fn prepare_reviewed_job(
        &self, registry: &Arc<CallerRegistry>, local_profile: String,
        binding: [u8; 32], reference: u64, custody: Custody, observe: ObservePage,
        claim: impl Fn(&Arc<MobileAppOwnerVisit>, &InstallationChallenge<'_>)
            -> Option<Arc<InstallationKey>> + Send + Sync + 'static,
        #[cfg(feature = "app-provider-management")]
        series: Option<(&Arc<crate::ProviderStore>, &Arc<std::sync::RwLock<Option<super::series::Snapshot>>>)>,
    ) -> Option<Arc<MobileJobRegistration>> {
        let expected = registry.reviewed_page(&binding)?;
        let member = &expected.decision.association;
        let installation = &member.installation;
        if reference == 0 || local_profile.trim().is_empty() || local_profile.len() > 64
            || member.member_node.as_str() != self.enrollment.node_id.as_str()
            || node_key_fingerprint(&self.local.identity.public_key)? != member.member_key
        { return None; }
        let ttl = expected.decision.issued.expires.duration_since(SystemTime::now()).ok()?;
        if ttl.is_zero() || ttl > Duration::from_secs(900) { return None; }
        let (link, profile_epoch, policy_epoch) = {
            let state = self.shared.state.try_lock().ok()?;
            let profile = &state.profile.as_ref()?.profile;
            let server_key = hex::decode(&profile.server_public_key_hex).ok()?;
            if profile.server_node_id != installation.gateway
                || node_key_fingerprint(&server_key)? != installation.gateway_key
            { return None; }
            (Arc::downgrade(&pinned_onion(&state)?), state.profile_epoch, state.route_policy_epoch)
        };
        // Public rendezvous only. Never expose the binding or numeric handle.
        let mut h = blake3::Hasher::new_derive_key("harwness.paired.foreground-job.v1");
        h.update(&expected.association);
        h.update(&binding);
        h.update(&reference.to_be_bytes());
        #[cfg(feature = "app-provider-management")]
        let review = series.and_then(|(store, journal)|
            super::series::JobReview::pin(store, journal, &expected, &observe));
        let owner = Arc::new(JobOwner {
            core: Arc::downgrade(&self.shared), link, profile_epoch, policy_epoch, local_profile,
            registry: Arc::downgrade(registry), expected, custody: Mutex::new(Some(custody)), reference,
            correlation: hex::encode(h.finalize().as_bytes()),
            deadline: Instant::now().checked_add(ttl)?, observe: Mutex::new(Some(observe)),
            visit: OnceLock::new(), revoked: AtomicBool::new(false), claim: Box::new(claim),
            #[cfg(feature = "app-provider-management")]
            review,
        });
        owner.live()?;
        Some(Arc::new(MobileJobRegistration { owner }))
    }
}

impl JobOwner {
    fn decision(&self) -> &Decision { &self.expected.decision }

    fn live(&self) -> Option<Attachment> {
        if self.revoked.load(Ordering::Acquire) || Instant::now() >= self.deadline { return None; }
        let shared = self.core.upgrade()?;
        {
            let state = shared.state.try_lock().ok()?;
            if state.profile_epoch != self.profile_epoch || state.route_policy_epoch != self.policy_epoch
                || !self.link.ptr_eq(&Arc::downgrade(&pinned_onion(&state)?)) { return None; }
        }
        if let Some(weak) = self.visit.get() {
            let pin = weak.upgrade()?;
            if !shared.app_owner_pin.try_lock().ok()?.ptr_eq(weak)
                || !pin.foreground.load(Ordering::Acquire)
                || pin.closed.load(Ordering::Acquire) || pin.stop.is_cancelled() { return None; }
        }
        let a = self.registry.upgrade()?.reviewed_page(&self.decision().issued.binding)?;
        (a.decision == *self.decision() && a.association == self.expected.association
            && a.public_key == self.expected.public_key && Instant::now() < self.deadline
            && !self.revoked.load(Ordering::Acquire)).then_some(a)
    }

    pub(in crate::core::app_owner_visit) fn current(&self) -> bool {
        if self.live().is_some() { return true; }
        self.revoke();
        false
    }

    pub(in crate::core::app_owner_visit) fn caller(&self) -> Option<ReviewedJobCaller> {
        let caller = self.installed()?;
        Some(ReviewedJobCaller { package_name: caller.package,
            signer_hex: hex::encode(caller.current_certificate), correlation: self.correlation.clone() })
    }

    pub(in crate::core::app_owner_visit) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        // Synchronous deny, including during attach. Do not wait for an
        // enrollment lock from a grant callback or cancel the phone link.
        if let Some(pin) = self.visit.get().and_then(Weak::upgrade) { pin.stop.cancel(); }
    }

    pub(in crate::core::app_owner_visit) fn attach(
        self: &Arc<Self>, core: &MobileCore, pin: &Arc<MobileAppOwnerVisit>,
    ) -> bool {
        let attach = || {
            let caller = self.installed()?;
            if !self.core.ptr_eq(&Arc::downgrade(&core.shared))
                || !Arc::ptr_eq(pin, &core.app_owner_for_review()?) || !pin.owner.ptr_eq(&self.core)
                || !pin.link.ptr_eq(&self.link) || pin.profile_epoch != self.profile_epoch
                || pin.policy_epoch != self.policy_epoch || pin.profile_id != self.local_profile
                || pin.caller_uid != caller.uid || pin.caller_package != caller.package
                || pin.signer != caller.current_certificate || pin.enrollment.get().is_some()
            { return None; }
            self.visit.set(Arc::downgrade(pin)).ok()?;
            let observer = self.observe.try_lock().ok()?.take()?;
            self.live()?;
            core.install_approved_app(pin, self.clone(), self.reference,
                self.decision().issued.binding, Some(observer))?;
            // Resolve the sealed intent from this exact installed lease.
            // This does not send, claim memory or manufacture a result.
            lookup_registered_app(self.reference)?.job()?;
            if !pin.enrollment.get()?.current_series_page(self.reference, self.decision()) {
                return None;
            }
            self.live()
        };
        if attach().is_some() { return true; }
        self.revoke();
        false
    }
}

impl CurrentOwner for JobOwner {
    fn installed(&self) -> Option<AndroidCaller> {
        self.current().then(|| self.decision().association.caller.clone())
    }

    fn membership(&self, profile: &str) -> Option<Association> {
        (profile == self.local_profile && self.current()).then(|| self.decision().association.clone())
    }

    fn approved(&self, binding: &[u8; 32]) -> Option<Decision> {
        (&self.decision().issued.binding == binding && self.current()).then(|| self.decision().clone())
    }

    fn attachment(&self, binding: &[u8; 32]) -> Option<Attachment> {
        if binding != &self.decision().issued.binding { return None; }
        let attachment = self.live();
        if attachment.is_none() { self.revoke(); }
        attachment
    }

    fn existing_keys(&self, member: &Association) -> Option<Custody> {
        if &self.decision().association != member || !self.current() { return None; }
        self.custody.try_lock().ok()?.take()
    }

    fn take_action(&self, pin: &Arc<MobileAppOwnerVisit>, proof: &InstallationChallenge<'_>)
        -> Option<Arc<InstallationKey>>
    {
        if !self.visit.get()?.ptr_eq(&Arc::downgrade(pin)) || !self.current()
            || proof.decision() != self.decision() || proof.association() != self.expected.association
            || proof.request().job() != &self.decision().issued.job { return None; }
        // The protected installer must consume the separately armed action.
        // Registration, including OPEN, never arms or signs anything.
        let key = (self.claim)(pin, proof)?;
        self.current().then_some(key)
    }

    #[cfg(feature = "app-provider-management")]
    fn series_snapshot(&self, reference: u64) -> Option<super::series::Snapshot> {
        let review = self.review.as_ref()?;
        if reference != self.reference || !self.current() { return None; }
        let pin = self.visit.get()?.upgrade()?;
        if !pin.enrollment.get()?.current_series_page(reference, self.decision()) { return None; }
        let snapshot = review.current(&self.expected)?;
        self.current().then_some(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_app_paired_ffi::{node::{Installation, Issued, JobPermissions}, registry::ApprovedAction};
    use harw_types::{SessionId, WorkId};
    use tokio_util::sync::CancellationToken;

    fn attachment(core: &MobileCore) -> Attachment {
        use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
        use harw_protocol::app_adapter::page::{PageProjection, source_digest};
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[24; 32]).unwrap();
        let public_key = key.public_key().as_ref().to_vec();
        let installation = Installation {
            partition: [4; 32], installation_key: node_key_fingerprint(&public_key).unwrap(), signer: [6; 32],
            device: "device".into(), tenant: "tenant".into(), profile: "profile".into(),
            gateway: "gateway".into(), gateway_key: [7; 32],
            membership_revision: 10, host_epoch: 2,
        };
        let member = Association {
            caller: AndroidCaller {
                uid: 10345, android_user: 0, package: "example.synthetic".into(),
                instance: [2; 32], current_certificate: [3; 32],
            },
            installation: installation.clone(), member_node: core.local.node_id().clone(),
            member_key: node_key_fingerprint(&core.local.identity.public_key).unwrap(),
            user: "owner".into(), revision: 1, intent_pin: [8; 32], recipient_pin: [9; 32],
        };
        Attachment {
            association: member.companion_commitment().unwrap(), public_key,
            decision: Decision {
                association: member,
                issued: Issued { installation, job: WorkId::new(), session: SessionId::new(),
                    generation: 1, binding: [12; 32],
                    expires: SystemTime::now() + Duration::from_secs(60) },
                action: ApprovedAction::Job { first_issue: true,
                    rights: JobPermissions { result: true, resolve: true, recipient: [9; 32],
                        ..Default::default() },
                    page: Some(PageProjection {
                        document: 1, revision: 2, slot_ids: vec![41],
                        originals: source_digest(1, 2, [(41, "abc")]).unwrap(),
                        manifest: [3;32], source_hash: [7;32], protected_group: [8;32],
                        input: [9;32], projection: [4;32], route: [5;32],
                    }),
                },
            },
        }
    }

    #[cfg(feature = "app-provider-management")]
    #[test]
    fn series_job_review_pins_store_and_permanently_retires_on_relogin() {
        use super::super::series::{Enrollment, JobReview, Snapshot};
        use crate::{AdapterCapability, ProviderStore, secrets::test_support::MemoryKeystore};
        use harw_protocol::app_adapter::series::OwnerSelection;
        let core = MobileCore::new(vec![23; 32], "synthetic".into()).unwrap();
        let expected = attachment(&core);
        let dir = tempfile::tempdir().unwrap();
        let store = ProviderStore::new(dir.path().to_str().unwrap().into(), MemoryKeystore::new()).unwrap();
        let other = ProviderStore::new(dir.path().to_str().unwrap().into(), MemoryKeystore::new()).unwrap();
        let observe = ObservePage::Browser(Box::new(|| panic!("enrollment must not capture text")));
        let snapshot = Snapshot {
            enrollment: Enrollment {
                selection: OwnerSelection {
                    binding: expected.decision.issued.binding, account: [2;32], owner: 1,
                    device: 2, profile: 3, tenant: 4, workspace: 5, installation: 6,
                    channel_epoch: 1, instance: 7, project: 8, series: 9, work: 10,
                    edition: 11, incarnation: 1, grant_epoch: 1, opted_in: true, allow_retention: false,
                },
                association: expected.association, login_epoch: 1, reader: None,
                capabilities: vec![AdapterCapability::AnalyzeContent, AdapterCapability::TranslateDocument],
            },
            store: Arc::downgrade(&store), access: None, evidence: None,
        };
        let journal = Arc::new(std::sync::RwLock::new(Some(snapshot.clone())));
        assert!(JobReview::pin(&other, &journal, &expected, &observe).is_none());
        let review = JobReview::pin(&store, &journal, &expected, &observe).unwrap();
        assert!(review.current(&expected).unwrap().access.is_none());
        journal.write().unwrap().as_mut().unwrap().enrollment.login_epoch += 1;
        assert!(review.current(&expected).is_none());
        *journal.write().unwrap() = Some(snapshot);
        assert!(review.current(&expected).is_none());
    }

    #[test]
    fn series_registration_rejects_detached_owner_even_with_matching_caller() {
        let core = MobileCore::new(vec![23; 32], "synthetic".into()).unwrap();
        let expected = attachment(&core);
        let member = &expected.decision.association;
        let pin = Arc::new(MobileAppOwnerVisit {
            owner: Arc::downgrade(&core.shared), link: Weak::new(),
            profile_epoch: 1, policy_epoch: 1, closed: AtomicBool::new(false),
            foreground: AtomicBool::new(true), stop: CancellationToken::new(),
            caller_uid: member.caller.uid, caller_package: member.caller.package.clone(),
            signer: member.caller.current_certificate, profile_id: "local".into(),
            enrollment: OnceLock::new(),
            #[cfg(feature = "app-provider-management")]
            series_service: OnceLock::new(),
            #[cfg(feature = "app-provider-management")]
            series_choice: OnceLock::new(),
        });
        let owner = Arc::new(JobOwner {
            core: Arc::downgrade(&core.shared), link: Weak::new(), profile_epoch: 1, policy_epoch: 1,
            local_profile: pin.profile_id.clone(), registry: Weak::new(), expected,
            custody: Mutex::new(None), reference: 7, correlation: "a".repeat(64),
            deadline: Instant::now() + Duration::from_secs(60),
            observe: Mutex::new(None), visit: OnceLock::new(), revoked: AtomicBool::new(false),
            claim: Box::new(|_, _| panic!("attach must not claim an action")),
            #[cfg(feature = "app-provider-management")]
            review: None,
        });
        let registration = Arc::new(MobileJobRegistration { owner: owner.clone() });
        assert!(!core.attach_reviewed_job(pin.clone(), registration.clone()));
        assert!(registration.reviewed_caller().is_none());
        assert!(!registration.registration_current());
        assert!(pin.enrollment.get().is_none());
        assert!(!pin.stop.is_cancelled());
        #[cfg(feature = "app-provider-management")]
        assert!(owner.series_snapshot(7).is_none());
        registration.revoke_registration();
        assert!(!core.attach_reviewed_job(pin, registration));
    }
}
