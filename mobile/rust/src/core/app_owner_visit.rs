//! Local liveness evidence only. Neither a grant nor an application transport.
//! Never serialize this object or use a matching display label as its substitute.
use super::{BackendKind, ConnectionPhase, ConnectionRoute, CoreState, Link, MobileCore, Shared};
use std::sync::atomic::{AtomicBool, Ordering};

use std::sync::{Arc, Weak};

#[cfg(feature = "paired-app-owner")]
pub(crate) mod paired;
mod job_registration;
#[cfg(feature = "paired-app-owner")]
pub(crate) use job_registration::MobileJobRegistration;

#[derive(uniffi::Object)]
pub struct MobileAppOwnerVisit {
    owner: Weak<Shared>,
    link: Weak<Link>,
    profile_epoch: u64,
    policy_epoch: u64,
    closed: AtomicBool,
    foreground: AtomicBool,
    stop: tokio_util::sync::CancellationToken,
    caller_uid: u32,
    caller_package: String,
    signer: [u8; 32],
    profile_id: String,
    #[cfg(feature = "paired-app-owner")]
    enrollment: std::sync::OnceLock<Arc<harw_app_paired_ffi::node::NodeEnrollment>>,
    #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
    series_service: std::sync::OnceLock<Arc<paired::AppAttribution>>,
    #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
    series_choice: std::sync::OnceLock<paired::series::Choice>,
}

fn pinned_onion(state: &CoreState) -> Option<Arc<Link>> {
    if state.phase != ConnectionPhase::Connected
        || state.route != Some(ConnectionRoute::Onion)
        || state.run.as_ref()?.is_cancelled()
        || state.profile.as_ref()?.onion.is_none()
    {
        return None;
    }
    let link = state.active().ok()?;
    if link.backend.kind() != BackendKind::Remote
        || link.backend.isolated_anchor().is_none()
        || link.backend.peer_revoked()
        || link.failure.borrow().is_some()
    {
        return None;
    }
    Some(link)
}

#[uniffi::export]
impl MobileCore {
    /// Bind a pre-existing, authenticated visit. Arguments only restrict the
    /// selection. The native owner supplies all identity and connection facts.
    pub fn pin_app_owner_visit(
        &self,
        expected_link: String,
        expected_device: String,
        expected_gateway: String,
        expected_key_hex: String,
        caller_uid: u32,
        caller_package: String,
        signer_hex: String,
        profile_id: String,
    ) -> Option<Arc<MobileAppOwnerVisit>> {
        if !cfg!(feature = "paired-app-owner") { return None; }
        let signer: [u8; 32] = hex::decode(signer_hex).ok()?.try_into().ok()?;
        if caller_package.trim().is_empty() || caller_package.len() > 255
            || signer == [0; 32] || caller_uid == 0 || profile_id.trim().is_empty() || profile_id.len() > 64 {
            return None;
        }
        let state = self.shared.state.try_lock().ok()?;
        let link = pinned_onion(&state)?;
        let profile = &state.profile.as_ref()?.profile;
        if expected_link.is_empty()
            || link.overview_id != expected_link
            || self.enrollment.node_id != expected_device
            || profile.server_node_id != expected_gateway
            || profile.server_public_key_hex != expected_key_hex
        {
            return None;
        }
        let pin = Arc::new(MobileAppOwnerVisit {
            owner: Arc::downgrade(&self.shared),
            link: Arc::downgrade(&link),
            profile_epoch: state.profile_epoch,
            policy_epoch: state.route_policy_epoch,
            closed: AtomicBool::new(false),
            foreground: AtomicBool::new(false),
            stop: link.stop.child_token(),
            caller_uid,
            caller_package,
            signer,
            profile_id,
            #[cfg(feature = "paired-app-owner")]
            enrollment: std::sync::OnceLock::new(),
            #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
            series_service: std::sync::OnceLock::new(),
            #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
            series_choice: std::sync::OnceLock::new(),
        });
        drop(state);
        #[cfg(feature = "paired-app-owner")]
        {
            let mut slot = self.shared.app_owner_pin.try_lock().ok()?;
            if slot.upgrade().is_some_and(|previous| !previous.stop.is_cancelled()) {
                return None;
            }
            *slot = Arc::downgrade(&pin);
        }
        Some(pin)
    }

    /// A planned successor may share an overview ID. Never transfer a pin to it.
    pub fn app_owner_visit_current(
        &self,
        visit: Arc<MobileAppOwnerVisit>,
        caller_uid: u32,
        caller_package: String,
        signer_hex: String,
        profile_id: String,
    ) -> bool {
        if visit.closed.load(Ordering::Acquire) || visit.stop.is_cancelled()
            || visit.caller_uid != caller_uid || visit.caller_package != caller_package
            || visit.profile_id != profile_id
            || hex::encode(visit.signer) != signer_hex
        {
            visit.retire();
            return false;
        }
        let Ok(state) = self.shared.state.try_lock() else {
            visit.retire();
            return false;
        };
        let current = visit.owner.ptr_eq(&Arc::downgrade(&self.shared))
            && state.profile_epoch == visit.profile_epoch
            && state.route_policy_epoch == visit.policy_epoch
            && pinned_onion(&state)
                .is_some_and(|link| visit.link.ptr_eq(&Arc::downgrade(&link)));
        drop(state);
        if !current {
            visit.retire();
        }
        current && !visit.closed.load(Ordering::Acquire)
    }
}

#[uniffi::export]
impl MobileAppOwnerVisit {
    /// Publication fence after the Android owner checked the returned visit.
    /// This does not grant an operation or replace authenticated issuance.
    pub fn mark_foreground(&self) -> bool {
        !self.stop.is_cancelled() && !self.closed.load(Ordering::Acquire)
            && self.foreground.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// An owner-local veto on an already authenticated read. The UI cannot
    /// provide an app, work, permission, recipient or reference here.
    pub fn series_read_prompt(&self) -> Option<String> {
        #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
        { self.series_choice.get()?.present(self) }
        #[cfg(not(all(feature = "paired-app-owner", feature = "app-provider-management")))]
        { None }
    }

    pub fn answer_series_read(&self, accept: bool) -> bool {
        #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
        { self.series_choice.get().is_some_and(|choice| choice.answer(self, accept)) }
        #[cfg(not(all(feature = "paired-app-owner", feature = "app-provider-management")))]
        { let _ = accept; false }
    }

    pub fn retire(&self) {
        self.closed.store(true, Ordering::Release);
        self.stop.cancel();
        #[cfg(feature = "paired-app-owner")]
        if let Some(enrollment) = self.enrollment.get() {
            enrollment.disconnect();
        }
    }
}

impl Drop for MobileAppOwnerVisit {
    fn drop(&mut self) {
        self.retire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn reported_connected_without_a_live_link_is_insufficient() {
        let state = CoreState {
            phase: ConnectionPhase::Connected,
            route: Some(ConnectionRoute::Onion),
            run: Some(CancellationToken::new()),
            ..CoreState::default()
        };
        assert!(pinned_onion(&state).is_none());
    }

    #[test]
    fn revoking_an_app_must_not_disconnect_the_phone() {
        let phone = CancellationToken::new();
        let pin = MobileAppOwnerVisit {
            owner: Weak::new(),
            link: Weak::new(),
            profile_epoch: 1,
            policy_epoch: 1,
            closed: AtomicBool::new(false),
            foreground: AtomicBool::new(false),
            stop: phone.child_token(),
            caller_uid: 10123,
            caller_package: "example.synthetic".into(),
            signer: [1; 32],
            profile_id: "synthetic".into(),
            #[cfg(feature = "paired-app-owner")]
            enrollment: std::sync::OnceLock::new(),
            #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
            series_service: std::sync::OnceLock::new(),
            #[cfg(all(feature = "paired-app-owner", feature = "app-provider-management"))]
            series_choice: std::sync::OnceLock::new(),
        };
        let child = pin.stop.clone();
        pin.retire();
        pin.retire();
        assert!(child.is_cancelled());
        assert!(!phone.is_cancelled());
    }
}
