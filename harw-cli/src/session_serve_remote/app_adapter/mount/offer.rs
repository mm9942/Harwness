//! Bounded encrypted mailbox attached to the existing authenticated owner
//! connection. Remote calls never decrypt, admit a job or select a model.
//! The local presenter issues independent source-disclosure approval first.
use super::*;
use harw_app_adapter_worker::offer_custody::{OwnerOfferScope, PendingOffer};
use harw_operations::OpContext;
use harw_ops::workbench::app_effect::{Review, Scope};
use harw_protocol::app_adapter::page::{
    offer::BrowserSourceOffer,
    offer_transport::{OfferCall, OfferChallenge, OfferReply, SealedBrowserOffer},
};
use harw_secrets::{DekWrapper, LocalHpkeDekWrapper, PublicHpkeDekWrapper};
use harw_types::{ContentDigest, ItemId, ReviewDecision};
use std::{
    collections::BTreeMap,
    sync::{Mutex, atomic::{AtomicU8, Ordering}},
    time::{Duration, Instant},
};
type Digest = [u8; 32];
pub(in crate::session_serve_remote) type OfferInspect = dyn Fn() -> Option<Digest> + Send + Sync;
const MAX_INBOX: usize = 16;
// The owner must transmit the exact approved ticket over its existing
// authenticated installation channel before any wire challenge is admitted.
// Dropping the owner ticket immediately retires even an in-flight mailbox.
#[derive(Default)]
struct OfferLife(AtomicU8);
impl OfferLife {
    fn current(&self) -> bool { self.0.load(Ordering::Acquire) != 2 }
    fn claim_delivery(&self) -> bool {
        self.0.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
    fn delivered(&self) -> bool { self.0.load(Ordering::Acquire) == 1 }
    fn retire(&self) { self.0.store(2, Ordering::Release); }
}
#[derive(Default)]
pub(super) struct Inbox(Mutex<BTreeMap<Digest, Arc<Entry>>>);
struct State {
    pending: Option<PendingOffer>,
    issued: bool,
    submitted: bool,
    queued: Option<SealedBrowserOffer>,
}
struct Entry {
    visit: AppJobVisit,
    owner: Arc<companion::Enrollment>,
    scope: OwnerOfferScope,
    challenge: OfferChallenge,
    wrapper: Arc<dyn DekWrapper>,
    inspect: Arc<OfferInspect>,
    decision: Digest,
    deadline: Instant,
    session: SessionId,
    generation: u32,
    revision: ContentDigest,
    state: Mutex<State>,
    life: OfferLife,
}
impl Entry {
    fn live(&self) -> bool {
        self.life.current() && Instant::now() < self.deadline
            && self.visit.current()
            && self.owner.current().is_ok()
            && (self.inspect)() == Some(self.decision)
            && self.scope.recipient_matches(self.wrapper.as_ref())
            && self.wrapper.public_wrap_pin() == Some(self.challenge.recipient)
            && self.life.current()
    }
}
impl Inbox {
    fn insert(&self, entry: Arc<Entry>) -> Result<(), HostError> {
        let mut rows = self.0.lock().map_err(|_| HostError::Revoked)?;
        rows.retain(|_, e| e.life.current() && Instant::now() < e.deadline);
        if rows.len() >= MAX_INBOX || rows.contains_key(&entry.challenge.visit) {
            return Err(HostError::Revoked);
        }
        rows.insert(entry.challenge.visit, entry);
        Ok(())
    }
    pub(super) fn handle(
        &self,
        visit: &AppJobVisit,
        call: OfferCall,
    ) -> Result<OfferReply, HostError> {
        let entry = self
            .0
            .lock()
            .map_err(|_| HostError::Revoked)?
            .get(&call.visit())
            .cloned()
            .ok_or(HostError::Revoked)?;
        if !entry.visit.same_connection(visit) || !entry.life.delivered() || !entry.live() {
            return Err(HostError::Revoked);
        }
        // Decode ciphertext metadata only. The expensive signature/decryption
        // takes place in the local owner worker, not under host/member locks.
        let reply = match call {
            OfferCall::Challenge { .. } => {
                let mut s = entry.state.lock().map_err(|_| HostError::Revoked)?;
                if s.issued || s.pending.is_none() {
                    return Err(HostError::Revoked);
                }
                s.issued = true;
                OfferReply::Challenge {
                    challenge: entry.challenge,
                }
            }
            OfferCall::Submit { wire, .. } => {
                // Retire the submission slot before inspecting the wire.
                // A malformed or mismatched first proof is not retryable.
                {
                    let mut s = entry.state.lock().map_err(|_| HostError::Revoked)?;
                    if !s.issued || s.submitted || s.pending.is_none() || s.queued.is_some() {
                        return Err(HostError::Revoked);
                    }
                    s.submitted = true;
                }
                let signed = SealedBrowserOffer::decode(&wire).ok_or(HostError::Revoked)?;
                if signed.challenge() != entry.challenge {
                    return Err(HostError::Revoked);
                }
                let receipt = blake3::derive_key("harwness.browser-offer.queued.v1", &wire);
                let mut s = entry.state.lock().map_err(|_| HostError::Revoked)?;
                if !s.submitted || s.pending.is_none() || s.queued.is_some() {
                    return Err(HostError::Revoked);
                }
                s.queued = Some(signed);
                OfferReply::Accepted { receipt }
            }
        };
        if !entry.life.delivered() || !entry.live() {
            return Err(HostError::Revoked);
        }
        Ok(reply)
    }
}
/// Local presenter only. Its exact connection, recipient, session and source
/// disclosure are reviewed independently of the subsequent translation job.
pub(in crate::session_serve_remote) struct OfferPresentation {
    review: Review,
    decision: Digest,
    visit: AppJobVisit,
    owner: Arc<companion::Enrollment>,
    scope: OwnerOfferScope,
    public: Vec<u8>,
    wrapper: Arc<dyn DekWrapper>,
    session: SessionId,
    generation: u32,
    revision: ContentDigest,
}
impl OfferPresentation {
    // The local presenter must display the actual enrolled package, session,
    // revision and distinct owner recipient, not merely an opaque digest.
    pub(in crate::session_serve_remote) fn review(
        &self,
    ) -> (
        &ItemId,
        Digest,
        &harw_protocol::app_adapter::companion::Association,
        &SessionId,
        u32,
        ContentDigest,
        Option<Digest>,
    ) {
        (
            self.review.request(),
            self.decision,
            self.owner.registered_association(),
            &self.session,
            self.generation,
            self.revision,
            self.wrapper.public_wrap_pin(),
        )
    }
}
/// Private local owner handle. The opaque visit pin may be handed to the
/// protected enrolled installation, never a generic tool or untrusted page.
pub(in crate::session_serve_remote) struct OfferTicket(Arc<Entry>);
/// Local, authenticated owner-channel handoff only. The wrapper is public-key
/// custody: it cannot decrypt or export the gateway's seed. No job authority.
pub(in crate::session_serve_remote) struct OfferDelivery {
    pub association: harw_protocol::app_adapter::companion::Association,
    pub visit: Digest,
    /// Independently authenticated pin; not an authority from descriptor bytes.
    pub recipient_pin: Digest,
    pub recipient_descriptor: Vec<u8>,
}
impl OfferTicket {
    /// A failed or cancelled handoff cannot be retried. The callback must be
    /// supplied by the existing authenticated enrollment owner, not a model,
    /// RPC handler or arbitrary caller-supplied route. The ticket is not a
    /// bearer grant: the existing AppJobVisit and ML-DSA checks still apply.
    pub(super) fn deliver_public(
        &self, recipient: &LocalHpkeDekWrapper,
        current: impl Fn() -> bool,
        deliver: impl FnOnce(OfferDelivery) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let e = &self.0;
        let attempt = || {
            if !current() || !e.live() || !e.scope.recipient_matches(recipient) ||
                !e.life.claim_delivery() { return Err(HostError::Revoked); }
            let pin = recipient.public_wrap_pin().ok_or(HostError::Revoked)?;
            if pin != e.challenge.recipient { return Err(HostError::Revoked); }
            let public = PublicHpkeDekWrapper::from_pinned(recipient.key_id(), recipient.key_generation(),
                recipient.policy(), recipient.public_key_bytes().to_vec(), pin).map_err(|_| HostError::Revoked)?;
            if !current() || !e.live() || !e.scope.recipient_matches(&public) { return Err(HostError::Revoked); }
            let descriptor=public.encode_public_descriptor().map_err(|_|HostError::Revoked)?;
            if !current() || !e.live() { return Err(HostError::Revoked); }
            deliver(OfferDelivery { association: e.owner.registered_association().clone(),
                visit: e.challenge.visit, recipient_pin:pin, recipient_descriptor:descriptor })?;
            if !current() || !e.live() || !e.life.delivered() { return Err(HostError::Revoked); }
            Ok(())
        };
        let result=attempt();
        if result.is_err() { e.life.retire(); }
        result
    }
    pub(in crate::session_serve_remote) fn ready(&self) -> bool {
        self.0.life.delivered() && self.0.live() && self.0.state.lock().is_ok_and(|s| s.queued.is_some())
    }
}
impl Drop for OfferTicket {
    fn drop(&mut self) { self.0.life.retire(); }
}
impl Issuer {
    pub(super) fn source_current(
        &self,
        visit: &AppJobVisit,
        session: &SessionId,
        generation: u32,
        revision: ContentDigest,
    ) -> bool {
        if !visit.belongs_to(&self.1)
            || !visit.current()
            || self.1.epoch() != self.0.epoch
            || self.1.is_draining()
        {
            return false;
        }
        let member = visit.member();
        self.0
            .members
            .with_endpoint_members(std::slice::from_ref(member), &mut || Ok(()))
            .is_ok()
            && crate::personal_uia_grant::require_delegate_owner(&self.0.remote, member).is_ok()
            && self
                .0
                .live_session(member, session, generation, revision)
                .is_ok()
    }
    pub(in crate::session_serve_remote) fn present_browser_offer(
        &self,
        ctx: &OpContext,
        visit: AppJobVisit,
        owner: Arc<companion::Enrollment>,
        wrapper: Arc<dyn DekWrapper>,
        generation: u32,
        revision: ContentDigest,
    ) -> Result<OfferPresentation, HostError> {
        let session = ctx.session_id().clone();
        let member = visit.member();
        if !self.source_current(&visit, &session, generation, revision) {
            return Err(HostError::Revoked);
        }
        let mut visit_pin = [0; 32];
        getrandom::fill(&mut visit_pin).map_err(|_| HostError::Revoked)?;
        let recipient = harw_app_adapter_worker::delivery::recipient(wrapper.as_ref())
            .map_err(|_| HostError::Revoked)?;
        let public_pin = wrapper.public_wrap_pin().ok_or(HostError::Revoked)?;
        let (scope, public, association) =
            owner.browser_offer_scope(&self.0, member, visit_pin, recipient, public_pin)?;
        let workspace = ctx.sandbox().workspace().workspace().clone();
        let expires = Timestamp::now()
            .checked_add(SignedDuration::from_secs(90))
            .map_err(|_| HostError::Revoked)?;
        let decision = blake3::derive_key(
            "harwness.browser-offer.disclosure-review.v1",
            &serde_json::to_vec(&(
                association,
                visit_pin,
                recipient,
                public_pin,
                &session,
                generation,
                &workspace,
                revision,
                expires,
            ))
            .map_err(|_| HostError::Revoked)?,
        );
        let profile = harw_home::profile_dir(&self.0.home, &self.0.profile)
            .map_err(|_| HostError::Revoked)?;
        let review = Review::begin_browser_offer(
            ctx,
            Scope {
                binding: decision,
                tenant: member.tenant.clone(),
                workspace,
                session: session.clone(),
                revision,
                expires,
            },
            &harw_home::knowledge_dir(&profile),
        )
        .ok_or(HostError::Revoked)?;
        Ok(OfferPresentation {
            review,
            decision,
            visit,
            owner,
            scope,
            public,
            wrapper,
            session,
            generation,
            revision,
        })
    }
    pub(in crate::session_serve_remote) fn approve_browser_offer(
        &self,
        ctx: &OpContext,
        presented: OfferPresentation,
        request: &ItemId,
        answer: ReviewDecision,
        inspect: Arc<OfferInspect>,
    ) -> Result<OfferTicket, HostError> {
        let OfferPresentation {
            review,
            decision,
            visit,
            owner,
            scope,
            public,
            wrapper,
            session,
            generation,
            revision,
        } = presented;
        if !self.source_current(&visit, &session, generation, revision) {
            return Err(HostError::Revoked);
        }
        review
            .decide(ctx, request, decision, answer, |proof| {
                if !proof.matches(decision)
                    || !visit.current()
                    || owner.current().is_err()
                    || !scope.recipient_matches(wrapper.as_ref())
                    || (inspect)() != Some(decision)
                {
                    return Err(HostError::Revoked);
                }
                let pending = PendingOffer::issue(scope, public, || {
                    ((inspect)() == Some(decision) && visit.current() && owner.current().is_ok()
                        && scope.recipient_matches(wrapper.as_ref()))
                        .then_some(scope)
                })
                .map_err(|_| HostError::Revoked)?;
                let challenge = pending.challenge();
                let entry = Arc::new(Entry {
                    visit,
                    owner,
                    scope,
                    challenge,
                    wrapper,
                    inspect,
                    decision,
                    deadline: Instant::now() + Duration::from_secs(30),
                    session,
                    generation,
                    revision,
                    life: OfferLife::default(),
                    state: Mutex::new(State {
                        pending: Some(pending),
                        issued: false,
                        submitted: false,
                        queued: None,
                    }),
                });
                self.0.offers.insert(entry.clone())?;
                Ok(OfferTicket(entry))
            })
            .ok_or(HostError::Revoked)?
    }
    /// Ticket handoff is a local-owner operation, outside wire handling. It
    /// rechecks the exact host/member/session/Workbench revision before and
    /// after the authenticated installer-channel callback.
    pub(super) fn deliver_browser_offer(
        &self, ticket: &OfferTicket, recipient: &LocalHpkeDekWrapper,
        deliver: impl FnOnce(OfferDelivery) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let e=&ticket.0;
        ticket.deliver_public(recipient, || self.source_current(&e.visit, &e.session, e.generation, e.revision), deliver)
    }
    /// Call on the local owner worker only after the mailbox acknowledges
    /// ciphertext. Recheck actual host/member/session/owner before and after
    /// expensive crypto; never hold the inbox or membership lock during it.
    pub(in crate::session_serve_remote) fn take_browser_offer(
        &self,
        ticket: OfferTicket,
    ) -> Result<BrowserSourceOffer, HostError> {
        let e = ticket.0.clone();
        let current = || {
            (e.life.delivered() && e.live() && self.source_current(&e.visit, &e.session, e.generation, e.revision))
                .then_some(e.scope)
        };
        if current().is_none() {
            return Err(HostError::Revoked);
        }
        {
            let mut rows = self.0.offers.0.lock().map_err(|_| HostError::Revoked)?;
            if !rows
                .get(&e.challenge.visit)
                .is_some_and(|x| Arc::ptr_eq(x, &e))
            {
                return Err(HostError::Revoked);
            }
            rows.remove(&e.challenge.visit);
        }
        let (pending, signed) = {
            let mut state = e.state.lock().map_err(|_| HostError::Revoked)?;
            (
                state.pending.take().ok_or(HostError::Revoked)?,
                state.queued.take().ok_or(HostError::Revoked)?,
            )
        };
        pending
            .open(signed, e.wrapper.as_ref(), current)
            .map_err(|_| HostError::Revoked)
    }
}

#[cfg(test)]
mod life_tests {
    use super::*;
    #[test]
    fn wire_delivery_is_single_use_and_retirement_wins() {
        let life=OfferLife::default();assert!(life.current());assert!(!life.delivered());
        assert!(life.claim_delivery());assert!(life.delivered());assert!(!life.claim_delivery());
        life.retire();assert!(!life.current());assert!(!life.delivered());assert!(!life.claim_delivery());
    }
    #[test]
    fn concurrent_delivery_claims_only_once() {
        let life=Arc::new(OfferLife::default());let barrier=Arc::new(std::sync::Barrier::new(16));
        let handles:Vec<_>=(0..16).map(|_|{let l=life.clone();let b=barrier.clone();std::thread::spawn(move||{b.wait();l.claim_delivery()})}).collect();
        assert_eq!(handles.into_iter().map(|h|h.join().unwrap()).filter(|x|*x).count(),1);
        life.retire();assert!(!life.delivered());
    }
}
