//! One independently reviewed pre-job source transfer in the native owner.
//! No foreign constructor, job admission, raw signing primitive or reconnect.
use super::{CurrentOwner, InstallationKey, MobileAppOwnerVisit};
use harw_app_paired_ffi::{
    companion::{Attachment, InstallationChallenge},
    node::Custody,
    offer::{BrowserOfferAttachment, BrowserOfferDecision, OfferSigningProof},
    registry::{AndroidCaller, Association, Decision},
};
use aws_lc_rs::signature::KeyPair;
use std::{sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant, SystemTime}};

// State is deliberately separate from the gateway's ticket. A remote ticket
// never grants local disclosure; neither opening it nor a denied submission
// makes a local decision reusable.
enum Claim {
    Reviewed(Arc<InstallationKey>),
    Claimed(Arc<InstallationKey>),
    Consumed,
    Retired,
}
struct ReviewState { claim: Mutex<Claim>, revoked: AtomicBool }
impl ReviewState {
    fn new(key: Arc<InstallationKey>) -> Self { Self { claim: Mutex::new(Claim::Reviewed(key)), revoked: AtomicBool::new(false) } }
    fn current(&self) -> bool {
        !self.revoked.load(Ordering::Acquire) && self.claim.try_lock().is_ok_and(|s| !matches!(*s, Claim::Retired)) && !self.revoked.load(Ordering::Acquire)
    }
    fn claim(&self) -> bool {
        let Ok(mut state) = self.claim.try_lock() else { return false; };
        if self.revoked.load(Ordering::Acquire) { *state = Claim::Retired; return false; }
        if !matches!(*state, Claim::Reviewed(_)) { return false; }
        if let Claim::Reviewed(key) = std::mem::replace(&mut *state, Claim::Retired) {
            *state = Claim::Claimed(key);
            if self.revoked.load(Ordering::Acquire) { *state = Claim::Retired; return false; }
            return true;
        }
        false
    }
    fn take(&self) -> Option<Arc<InstallationKey>> {
        let mut state = self.claim.try_lock().ok()?;
        if self.revoked.load(Ordering::Acquire) { *state = Claim::Retired; return None; }
        if !matches!(*state, Claim::Claimed(_)) { return None; }
        match std::mem::replace(&mut *state, Claim::Consumed) {
            Claim::Claimed(key) if !self.revoked.load(Ordering::Acquire) => Some(key), _ => None,
        }
    }
    fn retire(&self) {
        // Revocation is immediate even under contention. No callback or
        // I/O is ever made while this short private state lock is held.
        self.revoked.store(true, Ordering::Release);
        if let Ok(mut state) = self.claim.try_lock() { *state = Claim::Retired; }
    }
}

/// Live OS/enrollment callbacks are supplied by the existing authenticated
/// native owner and cannot be substituted with values from an action parcel.
/// The association and current foreground pin are bound once. This owner is
/// intentionally not a job owner: all job methods return None unconditionally.
pub(super) struct BrowserReviewOwner {
    pin: Weak<MobileAppOwnerVisit>,
    member: Association,
    attachment: BrowserOfferAttachment,
    deadline: Instant,
    state: ReviewState,
    installed: Box<dyn Fn() -> Option<AndroidCaller> + Send + Sync>,
    membership: Box<dyn Fn(&str) -> Option<Association> + Send + Sync>,
    custody: Box<dyn Fn(&Association) -> Option<Custody> + Send + Sync>,
}
impl BrowserReviewOwner {
    /// Call only from an authenticated native review executor, after the
    /// exact source commitment, recipient public pin, issuer ticket and
    /// installation were independently presented and approved. No holder of
    /// a serialized candidate or job approval can manufacture this via FFI.
    pub(super) fn from_review(
        pin: &Arc<MobileAppOwnerVisit>,
        member: Association,
        attachment: BrowserOfferAttachment,
        key: Arc<InstallationKey>,
        installed: impl Fn() -> Option<AndroidCaller> + Send + Sync + 'static,
        membership: impl Fn(&str) -> Option<Association> + Send + Sync + 'static,
        custody: impl Fn(&Association) -> Option<Custody> + Send + Sync + 'static,
    ) -> Option<Arc<Self>> {
        let d = &attachment.decision;
        let until = d.expires.duration_since(SystemTime::now()).ok()?;
        if until.is_zero() || until > Duration::from_secs(90)
            || !attachment.matches_review(&member, d.visit, d.source)
            || key.0.public_key().as_ref() != attachment.installation_public.as_slice() {
            return None;
        }
        let owner = Arc::new(Self { pin: Arc::downgrade(pin), member, attachment,
            deadline: Instant::now()+until.min(Duration::from_secs(30)),
            state: ReviewState::new(key), installed: Box::new(installed),
            membership: Box::new(membership), custody: Box::new(custody) });
        owner.active().map(|_| owner)
    }
    fn active(&self) -> Option<Arc<MobileAppOwnerVisit>> {
        // Native callback locks are outside the claim lock. All failure paths
        // leave disclosure unavailable; the pin cannot transfer to a successor.
        let check = || {
            if !self.state.current() || Instant::now() >= self.deadline
                || SystemTime::now() >= self.attachment.decision.expires { return None; }
            let pin = self.pin.upgrade()?;
            if !pin.foreground.load(Ordering::Acquire) || pin.closed.load(Ordering::Acquire)
                || pin.stop.is_cancelled() { return None; }
            let shared = pin.owner.upgrade()?;
            if !shared.app_owner_pin.try_lock().ok()?.ptr_eq(&self.pin) { return None; }
            {
                let state = shared.state.try_lock().ok()?;
                if state.profile_epoch != pin.profile_epoch || state.route_policy_epoch != pin.policy_epoch
                    || !pin.link.ptr_eq(&Arc::downgrade(&super::pinned_onion(&state)?)) { return None; }
            }
            if (self.installed)()? != self.member.caller
                || (self.membership)(&pin.profile_id)? != self.member
                || pin.caller_uid != self.member.caller.uid || pin.caller_package != self.member.caller.package
                || pin.signer != self.member.caller.current_certificate { return None; }
            Some(pin)
        };
        let active = check();
        if active.is_none() { self.state.retire(); }
        active
    }
    pub(super) fn retire(&self) { self.state.retire(); }
}
impl Drop for BrowserReviewOwner { fn drop(&mut self) { self.state.retire(); } }
impl CurrentOwner for BrowserReviewOwner {
    fn installed(&self) -> Option<AndroidCaller> {
        self.active()?; Some(self.member.caller.clone())
    }
    fn membership(&self, profile: &str) -> Option<Association> {
        let pin = self.active()?;
        (profile == pin.profile_id).then(|| self.member.clone())
    }
    fn existing_keys(&self, member: &Association) -> Option<Custody> {
        self.active()?;
        if member != &self.member { return None; }
        let keys = (self.custody)(member)?;
        self.active()?; Some(keys)
    }
    fn approved(&self, _: &[u8;32]) -> Option<Decision> { None }
    fn attachment(&self, _: &[u8;32]) -> Option<Attachment> { None }
    fn take_action(&self, _: &Arc<MobileAppOwnerVisit>, _: &InstallationChallenge<'_>) -> Option<Arc<InstallationKey>> { None }
    fn browser_offer_attachment(&self, visit: &[u8;32]) -> Option<BrowserOfferAttachment> {
        self.active()?;
        let a = &self.attachment;
        (&a.decision.visit == visit).then(|| BrowserOfferAttachment { decision: a.decision.clone(),
            installation_public: a.installation_public.clone(), recipient: a.recipient.clone() })
    }
    fn claim_browser_offer(&self, pin: &Arc<MobileAppOwnerVisit>, d: &BrowserOfferDecision) -> bool {
        let exact = || self.active().is_some_and(|p| Arc::ptr_eq(&p,pin));
        if d != &self.attachment.decision || !exact() { return false; }
        if !self.state.claim() { return false; }
        if !exact() { self.retire(); return false; }
        true
    }
    fn take_browser_offer_key(&self, pin: &Arc<MobileAppOwnerVisit>, proof: &OfferSigningProof<'_>) -> Option<Arc<InstallationKey>> {
        let exact = || self.active().is_some_and(|p| Arc::ptr_eq(&p,pin));
        let d = &self.attachment.decision;
        let challenge = proof.challenge();
        if !exact() || proof.decision() != d || challenge.association != self.member.companion_commitment()?
            || challenge.visit != d.visit || challenge.recipient != d.recipient_pin || !challenge.valid()
            || proof.ciphertext().signing_bytes(challenge)?.as_slice() != proof.transcript() {
            self.retire(); return None;
        }
        let key = self.state.take()?;
        if !exact() { self.retire(); return None; }
        Some(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
    fn key() -> Arc<InstallationKey> { Arc::new(InstallationKey(PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING,&[17;32]).unwrap())) }
    #[test]
    fn single_claim_single_key_and_retirement() {
        let k = key(); let state = ReviewState::new(k.clone());
        assert!(state.take().is_none()); assert!(state.claim()); assert!(!state.claim());
        assert!(Arc::ptr_eq(&state.take().unwrap(), &k)); assert!(state.take().is_none());
        assert!(state.current()); // Readback after signing, never new claim.
        assert!(!state.claim()); state.retire(); assert!(!state.current());
        assert!(state.take().is_none());
    }
    #[test]
    fn concurrent_claim_does_not_duplicate_custody() {
        let state = Arc::new(ReviewState::new(key()));
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let threads: Vec<_> = (0..16).map(|_| { let s=state.clone(); let b=barrier.clone();
            std::thread::spawn(move || { b.wait(); s.claim() }) }).collect();
        assert_eq!(threads.into_iter().map(|t|t.join().unwrap()).filter(|x|*x).count(),1);
        assert!(state.take().is_some()); assert!(state.take().is_none());
    }
    #[test]
    fn revocation_is_immediate_even_while_state_is_contended() {
        let state=ReviewState::new(key());
        let guard=state.claim.lock().unwrap();
        state.retire();
        assert!(!state.current());
        drop(guard);
        assert!(!state.claim());
        assert!(state.take().is_none());
    }
    #[test]
    fn retired_review_cannot_claim_or_take() {
        let state=ReviewState::new(key()); state.retire();
        assert!(!state.claim()); assert!(state.take().is_none()); assert!(!state.current());
    }
}
