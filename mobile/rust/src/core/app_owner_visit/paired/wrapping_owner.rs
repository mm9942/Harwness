//! Bind the narrow wrapping callback to the actual MobileCore foreground
//! visit. This does not create an enrollment or a protected registry source.
use super::{MobileAppOwnerVisit, MobileCore, pinned_onion};
use harw_app_paired_ffi::enrollment::custody::{
    CurrentWrappingOwner, CurrentWrappingReviewSource, DurableWrappingOwner,
    EnrollmentWrappingStorage, InstallationCreateApproval, InstallationKeyHandle,
    InstallationWrappingContext, PreparedInstallationWrapper, WrappingCreateApproval, WrappingLoad,
    WrappingOwnerState, prepare_platform_wrapping,
};
use harw_node_transport::node_key_fingerprint;
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};

struct ForegroundWrappingOwner {
    pin: Arc<MobileAppOwnerVisit>,
    carrier: [u8; 32],
    source: Arc<dyn CurrentWrappingOwner>,
}
fn visit_live(pin: &Arc<MobileAppOwnerVisit>) -> bool {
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
fn context_matches(
    pin: &Arc<MobileAppOwnerVisit>,
    carrier: [u8; 32],
    context: &InstallationWrappingContext,
) -> bool {
    let caller = &context.caller;
    caller.uid == pin.caller_uid
        && caller.package == pin.caller_package
        && caller.current_certificate == pin.signer
        && context.carrier_key == carrier
        && visit_live(pin)
}
impl CurrentWrappingOwner for ForegroundWrappingOwner {
    fn current(&self) -> Option<WrappingOwnerState> {
        if !visit_live(&self.pin) {
            return None;
        }
        let state = self.source.current()?;
        if !context_matches(&self.pin, self.carrier, &state.context) {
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

// The two distinct reviewed irreversible steps read the same live foreground
// context. No display label or FFI-provided record chooses an owner.
struct ForegroundReviewSource {
    pin: Arc<MobileAppOwnerVisit>,
    carrier: [u8; 32],
    source: Arc<dyn CurrentWrappingReviewSource>,
}
impl CurrentWrappingReviewSource for ForegroundReviewSource {
    fn context(&self) -> Option<InstallationWrappingContext> {
        if !visit_live(&self.pin) {
            return None;
        }
        let context = self.source.context()?;
        context_matches(&self.pin, self.carrier, &context).then_some(context)
    }
    fn approved_create(&self) -> Option<WrappingCreateApproval> {
        let context = self.context()?;
        let review = self.source.approved_create()?;
        (context.binding_hex().as_deref() == Some(review.binding.as_str())
            && self.context().as_ref() == Some(&context))
        .then_some(review)
    }
    fn approved_installation_create(&self) -> Option<InstallationCreateApproval> {
        let context = self.context()?;
        let review = self.source.approved_installation_create()?;
        (context.binding_hex().as_deref() == Some(review.binding.as_str())
            && self.context().as_ref() == Some(&context))
        .then_some(review)
    }
}

/// Opaque native custody for the exact owner visit. Installation generation
/// consumes its own distinct review; restore uses only the durable exact pin.
pub(crate) struct PreparedCompanionCustody {
    ledger: Arc<DurableWrappingOwner>,
    wrapper: PreparedInstallationWrapper,
}
impl PreparedCompanionCustody {
    pub(crate) fn create_installation(&self) -> Option<InstallationKeyHandle> {
        self.ledger.create_installation(&self.wrapper)
    }
    pub(crate) fn open_installation(&self) -> Option<InstallationKeyHandle> {
        self.ledger.open_installation(&self.wrapper)
    }
}
impl MobileCore {
    /// Compose the real foreground gate, platform callback and immutable
    /// review ledger. The caller is the protected profile-specific installer,
    /// not a foreign request. It must supply its live independently approved
    /// review source and already prepared app-private partition directory.
    pub(crate) fn prepare_companion_custody_from_review(
        &self,
        pin: &Arc<MobileAppOwnerVisit>,
        root: &Path,
        source: Arc<dyn CurrentWrappingReviewSource>,
        storage: &dyn EnrollmentWrappingStorage,
        mode: WrappingLoad,
    ) -> Option<PreparedCompanionCustody> {
        if !pin.owner.ptr_eq(&Arc::downgrade(&self.shared))
            || !self
                .app_owner_for_review()
                .is_some_and(|p| Arc::ptr_eq(&p, pin))
        {
            return None;
        }
        let source = Arc::new(ForegroundReviewSource {
            pin: pin.clone(),
            carrier: node_key_fingerprint(&self.local.identity.public_key)?,
            source,
        });
        let context = source.context()?;
        if root.file_name()?.to_str()? != hex::encode(context.partition) {
            return None;
        }
        let ledger = Arc::new(match mode {
            WrappingLoad::Create => DurableWrappingOwner::begin_reviewed(root, source),
            WrappingLoad::Restore => DurableWrappingOwner::open_existing(root, source),
        }?);
        let wrapper =
            self.prepare_companion_wrapping_from_owner(pin, ledger.clone(), storage, mode)?;
        if mode == WrappingLoad::Create && !ledger.commit_wrapper(&wrapper) {
            return None;
        }
        Some(PreparedCompanionCustody { ledger, wrapper })
    }
}
