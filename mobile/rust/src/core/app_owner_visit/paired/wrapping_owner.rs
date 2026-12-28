//! Bind the narrow wrapping callback to the actual MobileCore foreground
//! visit. This does not create an enrollment or a protected registry source.
use super::{MobileAppOwnerVisit, MobileCore, pinned_onion};
use harw_app_paired_ffi::enrollment::custody::{
    CurrentWrappingOwner, EnrollmentWrappingStorage, InstallationWrappingContext,
    PreparedInstallationWrapper, WrappingLoad, WrappingOwnerState, prepare_platform_wrapping,
};
use harw_node_transport::node_key_fingerprint;
use std::sync::{Arc, atomic::Ordering};

struct ForegroundWrappingOwner {
    pin: Arc<MobileAppOwnerVisit>,
    carrier: [u8; 32],
    source: Arc<dyn CurrentWrappingOwner>,
}
impl ForegroundWrappingOwner {
    fn live(&self) -> bool {
        let pin = &self.pin;
        let Some(shared) = pin.owner.upgrade() else {
            return false;
        };
        if !pin.foreground.load(Ordering::Acquire)
            || pin.closed.load(Ordering::Acquire)
            || pin.stop.is_cancelled()
        {
            return false;
        }
        if !shared
            .app_owner_pin
            .try_lock()
            .is_ok_and(|p| p.ptr_eq(&Arc::downgrade(pin)))
        {
            return false;
        }
        let Ok(state) = shared.state.try_lock() else {
            return false;
        };
        state.profile_epoch == pin.profile_epoch
            && state.route_policy_epoch == pin.policy_epoch
            && pinned_onion(&state).is_some_and(|link| pin.link.ptr_eq(&Arc::downgrade(&link)))
            && !pin.closed.load(Ordering::Acquire)
            && !pin.stop.is_cancelled()
    }
}
impl CurrentWrappingOwner for ForegroundWrappingOwner {
    fn current(&self) -> Option<WrappingOwnerState> {
        if !self.live() {
            return None;
        }
        let state = self.source.current()?;
        let caller = &state.context.caller;
        if caller.uid != self.pin.caller_uid
            || caller.package != self.pin.caller_package
            || caller.current_certificate != self.pin.signer
            || state.context.carrier_key != self.carrier
            || !self.live()
        {
            return None;
        }
        Some(state)
    }
    fn claim_create(&self, context: &InstallationWrappingContext) -> bool {
        let Some(current) = self.current() else {
            return false;
        };
        current.context == *context
            && current.expected_wrap_pin.is_none()
            && self.source.claim_create(context)
            && self.current().as_ref() == Some(&current)
    }
}

impl MobileCore {
    /// Existing foreground Android owner, not a foreign API. The protected
    /// installer supplies a profile-specific authenticated registry/review
    /// source; this function independently pins the live MobileCore visit,
    /// carrier and caller. Call off the UI/reactor. The source must retain the
    /// resulting public pin independently before an approved restore.
    pub(crate) fn prepare_companion_wrapping_from_owner(
        &self,
        pin: &Arc<MobileAppOwnerVisit>,
        source: Arc<dyn CurrentWrappingOwner>,
        storage: &dyn EnrollmentWrappingStorage,
        mode: WrappingLoad,
    ) -> Option<PreparedInstallationWrapper> {
        if !pin.owner.ptr_eq(&Arc::downgrade(&self.shared))
            || !self
                .app_owner_for_review()
                .is_some_and(|p| Arc::ptr_eq(&p, pin))
        {
            return None;
        }
        let owner = Arc::new(ForegroundWrappingOwner {
            pin: pin.clone(),
            carrier: node_key_fingerprint(&self.local.identity.public_key)?,
            source,
        });
        prepare_platform_wrapping(storage, owner, mode)
    }
}
