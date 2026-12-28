//! Protected, pre-job foreground Browser source disclosure.
//! Only a trusted native installation owner can supply an independent
//! source disclosure decision. No UniFFI constructor or job approval reuse.
use crate::{node,registry::Association};
use aws_lc_rs::signature::{ML_DSA_65,UnparsedPublicKey};
use harw_node_transport::{SignFuture,ML_DSA_65_SIGNATURE_LEN,node_key_fingerprint};
use harw_protocol::{PortError,app_adapter::page::{
    offer::BrowserSourceOffer,
    offer_transport::{OfferChallenge,OfferCiphertext,SealedBrowserOffer},
}};
use harw_secrets::{DekWrapper,PublicHpkeDekWrapper};
use std::{sync::{Arc,atomic::{AtomicBool,Ordering}},time::{Duration,Instant,SystemTime}};

/// Independently reviewed local foreground operation. Not a wire request
/// or a job permit. Carries the exact source commitment, live server ticket,
/// enrolled installation and independently authenticated recipient keys.
#[derive(Clone,PartialEq,Eq)]
pub struct BrowserOfferDecision {
    pub association:Association,
    pub visit:[u8;32],
    pub source:[u8;32],
    pub recipient_identity:[u8;32],
    pub recipient_pin:[u8;32],
    pub expires:SystemTime,
}
pub struct BrowserOfferAttachment {
    pub decision:BrowserOfferDecision,
    pub installation_public:Vec<u8>,
    pub recipient:Arc<PublicHpkeDekWrapper>,
}
impl BrowserOfferAttachment {
    /// Reconstructs public-only custody from the authenticated owner-channel
    /// descriptor. `decision` and `installation_public` must already be
    /// independently pinned by the protected foreground review, not parsed
    /// from this descriptor. This does not create an approval or a signer.
    pub fn from_reviewed_descriptor(decision:BrowserOfferDecision, installation_public:Vec<u8>, descriptor:&[u8])->Result<Self,PortError> {
        let remaining=decision.expires.duration_since(SystemTime::now()).map_err(|_|PortError::Revoked)?;
        if remaining.is_zero()||remaining>Duration::from_secs(90){return Err(PortError::Revoked)}
        let recipient=Arc::new(PublicHpkeDekWrapper::decode_pinned_descriptor(descriptor,decision.recipient_pin).map_err(|_|PortError::Revoked)?);
        let attachment=Self{decision,installation_public,recipient};
        let d=&attachment.decision;
        if !attachment_matches(&attachment,&d.association,d.visit,d.source){return Err(PortError::Revoked)}
        Ok(attachment)
    }
    /// A native owner may check the exact independently enrolled recipient,
    /// installation and source before consuming its protected action. This
    /// is validation only, not a claim, signing capability or grant.
    pub fn matches_review(&self, association:&Association, visit:[u8;32], source:[u8;32])->bool {
        attachment_matches(self,association,visit,source)
    }
}
/// Implemented only by the protected native owner. Current must revalidate
/// OS caller/foreground/owner registry and cancellation, not caller extras.
/// Claim atomically consumes the exact local source approval before any
/// network request. Sign must validate the typed proof and claimed action
/// against the protected enrollment; never expose a generic signer.
pub trait BrowserOfferService:Send+Sync {
    fn current(&self,visit:&[u8;32])->Option<BrowserOfferAttachment>;
    fn claim(&self,decision:&BrowserOfferDecision)->bool;
    fn sign_offer<'a>(&'a self,proof:&'a OfferSigningProof<'a>)->SignFuture<'a>;
}

/// Private constructor. Only the exact claimed source/recipient/challenge
/// can produce this proof; no raw source text or generic signature endpoint.
pub struct OfferSigningProof<'a>{
    decision:&'a BrowserOfferDecision,
    challenge:OfferChallenge,
    ciphertext:&'a OfferCiphertext,
    transcript:Vec<u8>,
}
impl OfferSigningProof<'_>{
    pub fn decision(&self)->&BrowserOfferDecision{self.decision}
    pub fn challenge(&self)->OfferChallenge{self.challenge}
    pub fn ciphertext(&self)->&OfferCiphertext{self.ciphertext}
    pub fn transcript(&self)->&[u8]{&self.transcript}
}
pub(super) struct OfferPermit{
    service:Arc<dyn BrowserOfferService>,
    attachment:BrowserOfferAttachment,
    association:[u8;32],
    deadline:Instant,
}
fn attachment_matches(a:&BrowserOfferAttachment,association:&Association,visit:[u8;32],source:[u8;32])->bool{
    let d=&a.decision;
    d.association==*association && d.visit==visit && d.source==source
        && ![visit,source,d.recipient_identity,d.recipient_pin].contains(&[0;32])
        && d.recipient_identity!=association.intent_pin
        && d.recipient_identity!=association.recipient_pin
        && node::recipient(a.recipient.as_ref())==Some(d.recipient_identity)
        && a.recipient.public_wrap_pin()==Some(d.recipient_pin)
        && node_key_fingerprint(&a.installation_public)==Some(association.installation.installation_key)
}
impl OfferPermit{
    pub(super) fn pin(
        association:&Association,visit:[u8;32],source:&BrowserSourceOffer,
        service:Arc<dyn BrowserOfferService>,
    )->Result<Self,PortError>{
        let attachment=service.current(&visit).ok_or(PortError::Revoked)?;
        let remaining=attachment.decision.expires.duration_since(SystemTime::now()).map_err(|_|PortError::Revoked)?;
        if remaining.is_zero()||remaining>Duration::from_secs(90)
            || !attachment_matches(&attachment,association,visit,source.commitment()){
            return Err(PortError::Revoked);
        }
        let association=association.companion_commitment().ok_or(PortError::Revoked)?;
        let permit=Self{service,attachment,association,deadline:Instant::now()+remaining.min(Duration::from_secs(30))};
        if !permit.current(){return Err(PortError::Revoked);}
        Ok(permit)
    }
    fn current(&self)->bool{
        let d=&self.attachment.decision;
        Instant::now()<self.deadline && d.expires>SystemTime::now()
            && self.service.current(&d.visit).is_some_and(|a|
                &a.decision==d && a.installation_public==self.attachment.installation_public
                && attachment_matches(&a,&d.association,d.visit,d.source))
    }
    pub(super) fn claim(self)->Result<ClaimedOffer,PortError>{
        if !self.current()||!self.service.claim(&self.attachment.decision)||!self.current(){
            return Err(PortError::Revoked);
        }
        Ok(ClaimedOffer{permit:self,attempted:AtomicBool::new(false)})
    }
}
pub(super) struct ClaimedOffer{permit:OfferPermit,attempted:AtomicBool}
impl ClaimedOffer{
    pub(super) fn current(&self)->bool{self.permit.current()}
    pub(super) fn deadline(&self)->Instant{self.permit.deadline}
    /// Even a malformed challenge or a failed signer retires this attempt.
    pub(super) async fn seal_signed(&self,challenge:OfferChallenge,source:&BrowserSourceOffer)->Result<SealedBrowserOffer,PortError>{
        let p=&self.permit;let d=&p.attachment.decision;
        if self.attempted.swap(true,Ordering::AcqRel)||!self.current()
            || source.commitment()!=d.source || !challenge.valid()
            || challenge.association!=p.association || challenge.visit!=d.visit
            || challenge.recipient!=d.recipient_pin{return Err(PortError::Revoked);}
        let ciphertext=harw_app_offer_crypto::seal_candidate(challenge,source,p.attachment.recipient.as_ref())
            .map_err(|_|PortError::Revoked)?;
        let transcript=ciphertext.signing_bytes(challenge).ok_or(PortError::Revoked)?;
        let proof=OfferSigningProof{decision:d,challenge,ciphertext:&ciphertext,transcript};
        if !self.current(){return Err(PortError::Revoked);}
        let signature=p.service.sign_offer(&proof).await.map_err(|_|PortError::Revoked)?;
        if signature.len()!=ML_DSA_65_SIGNATURE_LEN||!self.current(){return Err(PortError::Revoked);}
        UnparsedPublicKey::new(&ML_DSA_65,p.attachment.installation_public.as_slice())
            .verify(proof.transcript(),&signature).map_err(|_|PortError::Revoked)?;
        if !self.current(){return Err(PortError::Revoked);}
        SealedBrowserOffer::new(challenge,ciphertext,signature).ok_or(PortError::Revoked)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair,ML_DSA_65_SIGNING,PqdsaKeyPair};
    use harw_secrets::{CryptoPolicy,DekWrapper,LocalHpkeDekWrapper,PublicHpkeDekWrapper};
    use harw_protocol::app_adapter::page::{offer::BrowserSourceOffer,offer_transport::{OfferChallenge,SealedBrowserOffer}};
    use harw_node_transport::{SignFuture,SignerError,node_key_fingerprint};
    use crate::{node::Installation,registry::{AndroidCaller,Association}};
    use secrecy::SecretBox;
    use std::{sync::{Arc,atomic::{AtomicBool,Ordering}},time::{Duration,SystemTime}};
    struct Service {
        decision:BrowserOfferDecision,
        public:Vec<u8>,
        recipient:Arc<PublicHpkeDekWrapper>,
        key:PqdsaKeyPair,
        used:AtomicBool,
        revoked:AtomicBool,
    }
    impl BrowserOfferService for Service {
        fn current(&self,visit:&[u8;32])->Option<BrowserOfferAttachment>{
            (!self.revoked.load(Ordering::Acquire)&&visit==&self.decision.visit).then(||BrowserOfferAttachment{
                decision:self.decision.clone(),installation_public:self.public.clone(),recipient:self.recipient.clone()
            })
        }
        fn claim(&self,decision:&BrowserOfferDecision)->bool{
            decision==&self.decision && !self.used.swap(true,Ordering::AcqRel)
        }
        fn sign_offer<'a>(&'a self,proof:&'a OfferSigningProof<'a>)->SignFuture<'a>{
            Box::pin(async move{
                if proof.decision()!=&self.decision||!self.used.load(Ordering::Acquire){return Err(SignerError::new("not claimed"));}
                let mut sig=vec![0;3309];self.key.sign(proof.transcript(),&mut sig).map_err(|_|SignerError::new("sign"))?;
                Ok(sig)
            })
        }
    }
    #[tokio::test]
    async fn exact_reviewed_offer_can_sign_once_and_never_uses_job_authority(){
        let key=PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING,&[9;32]).unwrap();
        let public=key.public_key().as_ref().to_vec();
        let signer=node_key_fingerprint(&public).unwrap();
        let association=Association{
            caller:AndroidCaller{uid:10345,android_user:0,package:"fixture.browser".into(),instance:[2;32],current_certificate:[3;32]},
            installation:Installation{partition:[4;32],installation_key:signer,signer:[6;32],device:"device".into(),tenant:"tenant".into(),profile:"profile".into(),gateway:"gateway".into(),gateway_key:[7;32],membership_revision:10,host_epoch:2},
            member_node:harw_types::NodeId::try_from_str("enrolled-node").unwrap(),member_key:[5;32],user:"owner".into(),revision:1,intent_pin:[8;32],recipient_pin:[9;32]
        };
        let owner=LocalHpkeDekWrapper::new("fixture/browser-owner",3,CryptoPolicy::strongest(),SecretBox::new(vec![6;32].into_boxed_slice())).unwrap();
        let pin=owner.public_wrap_pin().unwrap();
        let recipient=Arc::new(PublicHpkeDekWrapper::from_pinned(owner.key_id(),owner.key_generation(),owner.policy(),owner.public_key_bytes().to_vec(),pin).unwrap());
        let source=BrowserSourceOffer::capture(7,4,"de",[(77,"Café"),(18,"Yes")]).unwrap();
        let decision=BrowserOfferDecision{association:association.clone(),visit:[4;32],source:source.commitment(),recipient_identity:crate::node::recipient(&owner).unwrap(),recipient_pin:pin,expires:SystemTime::now()+Duration::from_secs(30)};
        let descriptor=recipient.encode_public_descriptor().unwrap();
        let received=BrowserOfferAttachment::from_reviewed_descriptor(decision.clone(),public.clone(),&descriptor).unwrap();
        assert!(received.matches_review(&association,decision.visit,source.commitment()));
        let mut wrong=decision.clone();wrong.recipient_pin=[1;32];
        assert!(BrowserOfferAttachment::from_reviewed_descriptor(wrong,public.clone(),&descriptor).is_err());
        assert!(BrowserOfferAttachment::from_reviewed_descriptor(decision.clone(),vec![1;12],&descriptor).is_err());
        let service=Arc::new(Service{decision:decision.clone(),public,recipient:received.recipient,key,used:AtomicBool::new(false),revoked:AtomicBool::new(false)});
        let challenge=OfferChallenge{association:association.companion_commitment().unwrap(),visit:decision.visit,recipient:pin,nonce:[3;32]};
        let foreign=BrowserSourceOffer::capture(7,4,"de",[(77,"different"),(18,"Yes")]).unwrap();
        assert!(OfferPermit::pin(&association,decision.visit,&foreign,service.clone()).is_err());
        let permit=OfferPermit::pin(&association,decision.visit,&source,service.clone()).unwrap();
        let claimed=permit.claim().unwrap();
        let signed=claimed.seal_signed(challenge,&source).await.unwrap();
        assert!(claimed.seal_signed(challenge,&source).await.is_err());
        assert!(OfferPermit::pin(&association,decision.visit,&source,service.clone()).unwrap().claim().is_err());
        let wire=signed.encode().unwrap();
        assert!(!wire.windows("Café".len()).any(|x|x=="Café".as_bytes()));
        let signed=SealedBrowserOffer::decode(&wire).unwrap();
        assert_eq!(harw_app_offer_crypto::open_candidate(challenge,signed.ciphertext(),&owner).unwrap().commitment(),source.commitment());
        // A separate synthetic owner decision must still reject a wrong
        // remote visit before signing and retire the attempt even on failure.
        let second=Arc::new(Service{
            decision:decision.clone(),public:service.public.clone(),recipient:service.recipient.clone(),
            key:PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING,&[9;32]).unwrap(),
            used:AtomicBool::new(false),revoked:AtomicBool::new(false),
        });
        let claimed=OfferPermit::pin(&association,decision.visit,&source,second.clone()).unwrap().claim().unwrap();
        assert!(claimed.seal_signed(OfferChallenge{visit:[5;32],..challenge},&source).await.is_err());
        assert!(claimed.seal_signed(challenge,&source).await.is_err());
        service.revoked.store(true,Ordering::Release);
        assert!(OfferPermit::pin(&association,decision.visit,&source,service).is_err());
    }
}
