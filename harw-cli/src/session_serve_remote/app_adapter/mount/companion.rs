//! A companion transports an installation's proof. Its own authenticated
//! node key can never vouch for the calling package. No enrollment by RPC.
use super::*;
use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_node_transport::{ML_DSA_65_SIGNATURE_LEN, node_key_fingerprint};
use harw_protocol::app_adapter::companion::{Association, Call, EnrollmentChallenge, Response, transcript};
use std::sync::{Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};
use harw_app_adapter_worker::installation_proof::PendingInstallationProof;
use harw_operations::OpContext;
use harw_ops::workbench::app_effect::{Review, Scope};
use harw_types::{ContentDigest, ItemId, ReviewDecision};

pub(in crate::session_serve_remote) type InstallationInspect = dyn Fn() -> Option<Association> + Send + Sync;

// The same independently observed member and host fields must match both
// enrollment and subsequent browser offer. This is not a membership lookup.
fn association_matches(index: &Index, member: &VerifiedUserMembership, a: &Association) -> bool {
    a.gateway == index.gateway.as_str() && a.gateway_key == index.gateway_key && a.profile == index.profile && a.host_epoch == index.epoch &&
        a.tenant == member.tenant.as_str() && a.user == member.user_id && a.member_node == member.node.as_str() &&
        a.member_key == member.key_fingerprint && a.device == member.device.as_str() && a.membership_revision == member.issued_revision
}

/// Local foreground presenter holds the actual candidate, one-time proof and
/// human approval request together. No transport handler can issue this.
pub(in crate::session_serve_remote) struct EnrollmentPresentation {
    review: Review,
    proof: PendingInstallationProof,
    visit: AppJobVisit,
    inspect: Arc<InstallationInspect>,
    session: SessionId,
    generation: u32,
    revision: ContentDigest,
}
impl EnrollmentPresentation {
    /// Display the exact association and transfer the challenge only via the
    /// independently authenticated installation owner channel. Not a grant.
    pub(in crate::session_serve_remote) fn review(&self) -> (&ItemId, [u8;32], &Association, EnrollmentChallenge) {
        (self.review.request(),self.proof.review_binding(),self.proof.association(),self.proof.challenge())
    }
}

impl Issuer {
    /// The caller is a protected local installer, not an RPC or a package's
    /// self-reported identity. Snapshot reader must validate current OS,
    /// installation custody and enrollment owner and be nonblocking under
    /// existing member/approval locks. No key is created or trusted on first use.
    pub(in crate::session_serve_remote) fn present_companion_enrollment(
        &self, ctx: &OpContext, visit: AppJobVisit, public: Vec<u8>,
        generation: u32, revision: ContentDigest, inspect: Arc<InstallationInspect>,
    ) -> Result<EnrollmentPresentation, HostError> {
        let session = ctx.session_id().clone();
        if !self.source_current(&visit,&session,generation,revision) {return Err(HostError::Revoked);}
        let member=visit.member();
        let association=inspect().ok_or(HostError::Revoked)?;
        if !association_matches(&self.0,member,&association) {return Err(HostError::Revoked);}
        let workspace=ctx.sandbox().workspace().workspace().clone();
        let context=blake3::derive_key("harwness.companion-enrollment.context.v1",&serde_json::to_vec(&(
            association.commitment().ok_or(HostError::Revoked)?,&session,generation,&workspace,revision,
        )).map_err(|_|HostError::Revoked)?);
        let proof=PendingInstallationProof::issue(association,public,context,||inspect()).map_err(|_|HostError::Revoked)?;
        let expires=Timestamp::now().checked_add(SignedDuration::from_secs(90)).map_err(|_|HostError::Revoked)?;
        let profile=harw_home::profile_dir(&self.0.home,&self.0.profile).map_err(|_|HostError::Revoked)?;
        let review=Review::begin_companion_enrollment(ctx,Scope{binding:proof.review_binding(),tenant:member.tenant.clone(),workspace,session:session.clone(),revision,expires},&harw_home::knowledge_dir(&profile)).ok_or(HostError::Revoked)?;
        Ok(EnrollmentPresentation{review,proof,visit,inspect,session,generation,revision})
    }

    /// Consume both exact possession proof and the independent human owner
    /// decision. No job permission, disclosure, transport or durable record
    /// is granted; the existing enrollment owner must retain the live handle.
    pub(in crate::session_serve_remote) fn approve_companion_enrollment(
        &self, ctx: &OpContext, presented: EnrollmentPresentation, request: &ItemId,
        answer: ReviewDecision, signature: &[u8],
    ) -> Result<Arc<Enrollment>,HostError> {
        let EnrollmentPresentation{review,proof,visit,inspect,session,generation,revision}=presented;
        if !self.source_current(&visit,&session,generation,revision) {return Err(HostError::Revoked);}
        let binding=proof.review_binding();
        let possession=proof.verify(signature,||inspect()).map_err(|_|HostError::Revoked)?;
        let (association,public)=possession.into_parts();
        if !association_matches(&self.0,visit.member(),&association) {return Err(HostError::Revoked);}
        review.decide(ctx,request,binding,answer,|approved|{
            if !approved.matches(binding)||!visit.current(){return Err(HostError::Revoked);}
            let expected=association.commitment().ok_or(HostError::Revoked)?;
            if inspect().and_then(|a|a.commitment())!=Some(expected){return Err(HostError::Revoked);}
            let owner=Enrollment::pin(association,public,move||inspect())?;
            if !visit.current(){return Err(HostError::Revoked);}
            Ok(owner)
        }).ok_or(HostError::Revoked)?
    }
}


/// Only the trusted reviewed installation owner can construct this. The
/// callback reads its authenticated revocation snapshot without taking
/// membership, job, listener or grant locks. Absence permanently retires it.
pub(in crate::session_serve_remote) struct Enrollment {
    association: Association,
    digest: [u8; 32],
    public: Vec<u8>,
    inspect: Box<dyn Fn() -> Option<Association> + Send + Sync>,
    retired: AtomicBool,
}

impl Enrollment {
    pub(in crate::session_serve_remote) fn pin(
        association: Association, public: Vec<u8>,
        inspect: impl Fn() -> Option<Association> + Send + Sync + 'static,
    ) -> Result<Arc<Self>, HostError> {
        if node_key_fingerprint(&public) != Some(association.installation_key) {
            return Err(HostError::Revoked);
        }
        let digest = association.commitment().ok_or(HostError::Revoked)?;
        let owner = Arc::new(Self {
            association, digest, public, inspect: Box::new(inspect),
            retired: AtomicBool::new(false),
        });
        owner.current()?;
        Ok(owner)
    }

    pub(super) fn current(&self) -> Result<(), HostError> {
        if self.retired.load(Ordering::Acquire) { return Err(HostError::Revoked); }
        if (self.inspect)().and_then(|a| a.commitment()) != Some(self.digest) {
            self.retired.store(true, Ordering::Release);
        }
        if self.retired.load(Ordering::Acquire) { return Err(HostError::Revoked); }
        Ok(())
    }

    pub(super) fn registered_association(&self)->&Association {&self.association}

    /// Pre-job offer uses the same enrolled application identity, independent
    /// of the later provider/route and Workbench job approval.
    pub(super) fn browser_offer_scope(&self,index:&Index,member:&VerifiedUserMembership,visit:[u8;32],recipient:[u8;32],public_pin:[u8;32])
        ->Result<(harw_app_adapter_worker::offer_custody::OwnerOfferScope,Vec<u8>,[u8;32]),HostError>{
        let a=&self.association;
        if !association_matches(index,member,a){return Err(HostError::Revoked);}
        self.current()?;
        let scope=harw_app_adapter_worker::offer_custody::OwnerOfferScope::from_registered(a,visit,recipient,public_pin).ok_or(HostError::Revoked)?;
        Ok((scope,self.public.clone(),self.digest))
    }
    pub(super) fn reviewed(
        &self, index: &Index, member: &VerifiedUserMembership, review: &ReviewedInstallation<'_>,
    ) -> Result<[u8; 32], HostError> {
        let a = &self.association;
        let p = &review.stage.admission.principal;
        if a.gateway != index.gateway.as_str() || a.gateway_key != index.gateway_key
            || a.profile != index.profile || a.host_epoch != index.epoch
            || a.tenant != member.tenant.as_str() || a.user != member.user_id
            || a.member_node != member.node.as_str() || a.member_key != member.key_fingerprint
            || a.device != member.device.as_str() || a.membership_revision != member.issued_revision
            || a.package != p.package || a.uid != p.uid || a.signer != p.signing_lineage
            || a.installation_key != review.installation_key || a.partition != review.partition
            || a.recipient_pin != review.recipient
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        Ok(self.digest)
    }
}

/// A fresh instance per grant attachment. Dropping or replacing the visit
/// discards every outstanding challenge. One outstanding operation per job.
pub(super) struct Session {
    owner: Arc<Enrollment>,
    pending: Mutex<Option<(Instant, Vec<u8>)>>,
}

impl Session {
    pub(super) fn new(owner: Arc<Enrollment>) -> Arc<Self> {
        Arc::new(Self { owner, pending: Mutex::new(None) })
    }

    pub(super) fn association_id(&self) -> [u8; 32] { self.owner.digest }

    pub(super) fn current(&self, digest: [u8; 32]) -> bool {
        self.owner.digest == digest && self.owner.current().is_ok()
    }

    /// Called under the same membership and grant guard as the operation.
    /// Release the challenge mutex before signatures, callbacks and effects.
    pub(super) fn handle(
        &self, approved: [u8; 32], call: &Call,
        effect: impl FnOnce() -> Result<Reply, HostError>,
    ) -> Result<Response, HostError> {
        self.owner.current()?;
        match call {
            Call::Challenge { association, binding, request } => {
                if *binding != approved || *association != self.owner.digest {
                    return Err(HostError::Revoked);
                }
                let mut nonce = [0; 32];
                getrandom::fill(&mut nonce).map_err(|_| HostError::Revoked)?;
                let bytes = transcript(*association, *binding, request, nonce)
                    .ok_or(HostError::Revoked)?;
                let mut slot = self.pending.lock().map_err(|_| HostError::Revoked)?;
                let now = Instant::now();
                if slot.as_ref().is_some_and(|(end, _)| now < *end) {
                    return Err(HostError::Revoked);
                }
                *slot = Some((now + Duration::from_secs(30), bytes));
                Ok(Response::Challenge { nonce })
            }
            Call::Prove { association, binding, request, nonce, signature } => {
                // Consume before checking. A failed, concurrent or uncertain
                // attempt can never use the same challenge for a second effect.
                let (end, expected) = self.pending.lock().map_err(|_| HostError::Revoked)?
                    .take().ok_or(HostError::Revoked)?;
                if Instant::now() >= end || *binding != approved || *association != self.owner.digest
                    || signature.len() != ML_DSA_65_SIGNATURE_LEN
                    || transcript(*association, *binding, request, *nonce).as_ref() != Some(&expected)
                {
                    return Err(HostError::Revoked);
                }
                UnparsedPublicKey::new(&ML_DSA_65, self.owner.public.as_slice())
                    .verify(&expected, signature).map_err(|_| HostError::Revoked)?;
                self.owner.current()?;
                if Instant::now() >= end { return Err(HostError::Revoked); }
                let reply = effect()?;
                self.owner.current()?;
                Ok(Response::Completed { reply })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use std::cell::Cell;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const BINDING: [u8; 32] = [21; 32];

    fn enrolled() -> TestResult<(Association, PqdsaKeyPair)> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[9; 32])?;
        let installation_key = node_key_fingerprint(key.public_key().as_ref()).ok_or("key")?;
        Ok((Association {
            gateway: "gateway".into(), gateway_key: [1; 32], profile: "default".into(),
            host_epoch: 1, tenant: "tenant".into(), user: "owner".into(),
            member_node: "phone".into(), member_key: [2; 32], device: "device".into(),
            membership_revision: 2, package: "test.reader".into(), uid: 10001, android_user: 0,
            instance: [3; 32], current_certificate: [4; 32], signer: [5; 32], installation_key,
            partition: [6; 32], revision: 3, intent_pin: [7; 32], recipient_pin: [8; 32],
        }, key))
    }

    fn signed(session: &Session, key: &PqdsaKeyPair, job: &WorkId) -> TestResult<Call> {
        let association = session.association_id();
        let action = || Request::Pause { job: job.clone(), revision: 7 };
        let call = Call::Challenge { association, binding: BINDING, request: action() };
        let Response::Challenge { nonce } = session.handle(BINDING, &call, || Err(HostError::Revoked))?
            else { return Err("challenge expected".into()); };
        assert!(session.handle(BINDING, &call, || Err(HostError::Revoked)).is_err());
        let bytes = transcript(association, BINDING, &action(), nonce).ok_or("transcript")?;
        let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
        assert_eq!(key.sign(&bytes, &mut signature)?, signature.len());
        Ok(Call::Prove { association, binding: BINDING, request: action(), nonce, signature })
    }

    #[test]
    fn proof_is_single_use_and_bound_to_the_original_visit_and_action() -> TestResult {
        let (a, key) = enrolled()?;
        let owner = Enrollment::pin(a.clone(), key.public_key().as_ref().to_vec(),
            move || Some(a.clone()))?;
        let session = Session::new(owner.clone());
        let replacement = Session::new(owner);
        let job = WorkId::new();
        let calls = Cell::new(0);
        let effect = || {
            calls.set(calls.get() + 1);
            Ok(Reply::Status { state: Status::Pending, revision: 8 })
        };
        let proof = signed(&session, &key, &job)?;
        assert!(replacement.handle(BINDING, &proof, effect).is_err());
        assert!(matches!(session.handle(BINDING, &proof, effect)?, Response::Completed { .. }));
        assert!(session.handle(BINDING, &proof, effect).is_err());
        let mut changed = signed(&session, &key, &job)?;
        if let Call::Prove { request, .. } = &mut changed {
            *request = Request::Pause { job: job.clone(), revision: 8 };
        }
        assert!(session.handle(BINDING, &changed, effect).is_err());
        let other = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[8; 32])?;
        let wrong_key = signed(&session, &other, &job)?;
        assert!(session.handle(BINDING, &wrong_key, effect).is_err());
        let uncertain = signed(&session, &key, &job)?;
        assert!(session.handle(BINDING, &uncertain, || Err(HostError::Revoked)).is_err());
        assert!(session.handle(BINDING, &uncertain, effect).is_err());
        assert_eq!(calls.get(), 1);
        Ok(())
    }

    #[test]
    fn independent_registration_and_current_certificate_are_mandatory() -> TestResult {
        let (mut a, key) = enrolled()?;
        let original = a.clone();
        a.member_key = a.installation_key;
        assert!(a.commitment().is_none());
        a = original.clone();
        a.recipient_pin = a.intent_pin;
        assert!(a.commitment().is_none());
        let view = Arc::new(Mutex::new(original.clone()));
        let inspect = view.clone();
        let owner = Enrollment::pin(original.clone(), key.public_key().as_ref().to_vec(),
            move || inspect.lock().ok().map(|a| a.clone()))?;
        let session = Session::new(owner.clone());
        let proof = signed(&session, &key, &WorkId::new())?;
        view.lock().map_err(|_| "registry")?.current_certificate = [11; 32];
        let effect = || Ok(Reply::Status { state: Status::Pending, revision: 1 });
        assert!(session.handle(BINDING, &proof, effect).is_err());
        *view.lock().map_err(|_| "registry")? = original;
        assert!(owner.current().is_err());
        Ok(())
    }
}
