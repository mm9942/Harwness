//! Shared recipient-sealed Browser IR offer body. No RPC, source-site request,
//! job admission or model dispatch. The caller must independently verify a
//! current enrolled foreground disclosure and owner authorization. The owner
//! MUST verify the installation signature before calling open_candidate.
use harw_protocol::app_adapter::page::{
    Digest,
    offer::BrowserSourceOffer,
    offer_transport::{MAX_CIPHERTEXT_BYTES,OfferChallenge,OfferCiphertext},
};
use harw_secrets::{CryptoPolicy,DekWrapper,PublicHpkeDekWrapper,SecretId,SecretRecord,envelope};
use secrecy::ExposeSecret;
use zeroize::Zeroizing;
const BODY: &[u8]=b"harwness.browser-offer.body.v1\0";

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum OfferCryptoError { Invalid, Denied, Custody }
impl std::fmt::Display for OfferCryptoError {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.write_str(match self{
            Self::Invalid=>"Invalid browser offer",
            Self::Denied=>"Browser offer denied",
            Self::Custody=>"Browser offer custody unavailable",
        })
    }
}
impl std::error::Error for OfferCryptoError {}
type Result<T>=std::result::Result<T,OfferCryptoError>;

/// Requires a concrete public-only capability pinned by the authenticated
/// local owner. This function cannot unwrap or grant an agent access.
pub fn seal_candidate(
    challenge:OfferChallenge,
    offer:&BrowserSourceOffer,
    wrapper:&PublicHpkeDekWrapper,
)->Result<OfferCiphertext>{
    let pin=challenge.commitment().ok_or(OfferCryptoError::Invalid)?;
    if wrapper.public_wrap_pin()!=Some(challenge.recipient){return Err(OfferCryptoError::Denied);}
    let source=Zeroizing::new(offer.encode().ok_or(OfferCryptoError::Invalid)?);
    let mut body=Zeroizing::new(Vec::with_capacity(BODY.len()+64+source.len()));
    body.extend(BODY);
    body.extend(pin);
    body.extend(offer.commitment());
    body.extend_from_slice(&source);
    let record=envelope::seal_v3(wrapper,&CryptoPolicy::strongest(),SecretId::new(),&body)
        .map_err(|_|OfferCryptoError::Custody)?;
    let sealed=serde_json::to_vec(&record).map_err(|_|OfferCryptoError::Custody)?;
    if sealed.len()>MAX_CIPHERTEXT_BYTES || wrapper.public_wrap_pin()!=Some(challenge.recipient){
        return Err(OfferCryptoError::Denied);
    }
    OfferCiphertext::new(sealed).ok_or(OfferCryptoError::Invalid)
}

/// Cryptographic body opening only, to be called on the owner worker AFTER
/// verified installation signature and current owner/visit checks. This
/// routine deliberately does not establish those authorizations itself.
pub fn open_candidate(
    challenge:OfferChallenge,
    ciphertext:&OfferCiphertext,
    wrapper:&dyn DekWrapper,
)->Result<BrowserSourceOffer>{
    let pin=challenge.commitment().ok_or(OfferCryptoError::Invalid)?;
    if wrapper.public_wrap_pin()!=Some(challenge.recipient){return Err(OfferCryptoError::Denied);}
    let raw=ciphertext.bytes();
    let record:SecretRecord=serde_json::from_slice(raw).map_err(|_|OfferCryptoError::Invalid)?;
    let policy=CryptoPolicy::strongest();
    if record.kem_algo!=policy.kem || record.aead_algo!=policy.aead
        || record.key_generation!=Some(wrapper.key_generation())
        || serde_json::to_vec(&record).map_err(|_|OfferCryptoError::Invalid)?!=raw{
        return Err(OfferCryptoError::Denied);
    }
    let plaintext=envelope::open_v3(wrapper,&record).map_err(|_|OfferCryptoError::Custody)?;
    let plain=plaintext.expose_secret().strip_prefix(BODY).ok_or(OfferCryptoError::Denied)?;
    if plain.len()<65 || plain[..32]!=pin{return Err(OfferCryptoError::Denied);}
    let expected:Digest=plain[32..64].try_into().map_err(|_|OfferCryptoError::Invalid)?;
    let offer=BrowserSourceOffer::decode(&plain[64..],expected).ok_or(OfferCryptoError::Denied)?;
    if wrapper.public_wrap_pin()!=Some(challenge.recipient){return Err(OfferCryptoError::Denied);}
    Ok(offer)
}
