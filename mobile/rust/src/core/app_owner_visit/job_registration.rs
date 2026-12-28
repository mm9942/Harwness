//! Opaque native registration. There is deliberately no FFI constructor,
//! selector, credential, document or authority argument.
use super::{Arc, MobileAppOwnerVisit, MobileCore};

#[derive(uniffi::Object)]
pub struct MobileJobRegistration {
    #[cfg(feature = "paired-app-owner")]
    pub(super) owner: Arc<super::paired::job_owner::JobOwner>,
}

#[uniffi::export]
impl MobileJobRegistration {
    /// Only the public rendezvous pin and the OS facts needed by Binder.
    pub fn reviewed_caller(&self) -> Option<ReviewedJobCaller> {
        #[cfg(feature = "paired-app-owner")]
        { self.owner.caller() }
        #[cfg(not(feature = "paired-app-owner"))]
        { None }
    }

    pub fn registration_current(&self) -> bool {
        #[cfg(feature = "paired-app-owner")]
        { self.owner.current() }
        #[cfg(not(feature = "paired-app-owner"))]
        { false }
    }

    pub fn revoke_registration(&self) {
        #[cfg(feature = "paired-app-owner")]
        self.owner.revoke();
    }
}

#[derive(uniffi::Record)]
pub struct ReviewedJobCaller {
    pub package_name: String,
    pub signer_hex: String,
    pub correlation: String,
}

impl Drop for MobileJobRegistration {
    fn drop(&mut self) { self.revoke_registration(); }
}

#[uniffi::export]
impl MobileCore {
    pub fn attach_reviewed_job(
        &self, visit: Arc<MobileAppOwnerVisit>, registration: Arc<MobileJobRegistration>,
    ) -> bool {
        #[cfg(feature = "paired-app-owner")]
        { registration.owner.attach(self, &visit) }
        #[cfg(not(feature = "paired-app-owner"))]
        { let _ = (visit, registration); false }
    }
}

#[cfg(all(test, not(feature = "paired-app-owner")))]
#[test]
fn series_registration_without_owner_feature_never_opens() {
    let registration = MobileJobRegistration {};
    assert!(registration.reviewed_caller().is_none());
    assert!(!registration.registration_current());
    registration.revoke_registration();
    assert!(!registration.registration_current());
}
