//! Local owner intake of a recipient-sealed, independently signed Browser
//! candidate. No RPC, source-site request, job admission or model dispatch here.
//! Caller must derive the current scope from the authenticated registry and
//! foreground visit, not from wire claims. Only the owner holds decryption.
use aws_lc_rs::{
    rand::{SecureRandom, SystemRandom},
    signature::{ML_DSA_65, UnparsedPublicKey},
};
use harw_node_transport::node_key_fingerprint;
use harw_protocol::app_adapter::companion::Association;
use harw_protocol::app_adapter::page::{
    Digest,
    offer::BrowserSourceOffer,
    offer_transport::{
        OfferChallenge, OfferCiphertext, SIGNATURE_BYTES, SealedBrowserOffer,
    },
};
use harw_secrets::{DekWrapper, PublicHpkeDekWrapper};
use harw_app_offer_crypto::OfferCryptoError;
use harw_translation_memory::{Error, Result};
use std::time::{Duration, Instant};

/// Derived independently by the owner from a live authenticated installation.
/// The owner intake recipient is separate from the installation result key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OwnerOfferScope {
    association: Digest,
    visit: Digest,
    recipient: Digest,
    recipient_identity: Digest,
    installation_key: Digest,
}
impl OwnerOfferScope {
    /// `registered` is the independently read enrolled association, not a
    /// deserialized wire claim. Never use its app output/intent key for the
    /// inverse owner intake. Keep the owner visit outside the app challenge.
    pub fn from_registered(
        registered: &Association,
        visit: Digest,
        owner_recipient: Digest,
        owner_public_pin: Digest,
    ) -> Option<Self> {
        let association = registered.commitment()?;
        if [visit, owner_recipient, owner_public_pin].contains(&[0; 32])
            || owner_recipient == registered.recipient_pin
            || owner_recipient == registered.intent_pin
        {
            return None;
        }
        Some(Self {
            association,
            visit,
            recipient: owner_public_pin,
            recipient_identity: owner_recipient,
            installation_key: registered.installation_key,
        })
    }
    /// Require both the independently registered identity and the actual
    /// wrapping key pin. A label/generation alone is not a recipient key.
    pub fn recipient_matches(&self, wrapper:&dyn DekWrapper) -> bool {
        crate::delivery::recipient(wrapper).ok() == Some(self.recipient_identity)
            && wrapper.public_wrap_pin() == Some(self.recipient)
    }
}

/// One owner-issued live challenge. Consume by value even on malformed proof;
/// no replay, clone, resumed transfer or durable bearer authority.
pub struct PendingOffer {
    scope: OwnerOfferScope,
    challenge: OfferChallenge,
    public: Vec<u8>,
    deadline: Instant,
}
impl PendingOffer {
    pub fn issue(
        scope: OwnerOfferScope,
        public: Vec<u8>,
        current: impl FnOnce() -> Option<OwnerOfferScope>,
    ) -> Result<Self> {
        if current() != Some(scope) || node_key_fingerprint(&public) != Some(scope.installation_key)
        {
            return Err(Error::Denied);
        }
        let mut nonce = [0u8; 32];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| Error::Custody)?;
        let challenge = OfferChallenge {
            association: scope.association,
            visit: scope.visit,
            recipient: scope.recipient,
            nonce,
        };
        if !challenge.valid() {
            return Err(Error::Denied);
        }
        Ok(Self {
            scope,
            challenge,
            public,
            deadline: Instant::now() + Duration::from_secs(30),
        })
    }
    pub fn challenge(&self) -> OfferChallenge {
        self.challenge
    }
    /// No opening before the exact installation signature and current
    /// owner/visit/recipient have been authenticated. Independent source
    /// review and Workbench admission are still required after this return.
    pub fn open(
        self,
        signed: SealedBrowserOffer,
        wrapper: &dyn DekWrapper,
        current: impl Fn() -> Option<OwnerOfferScope>,
    ) -> Result<BrowserSourceOffer> {
        let live = || {
            Instant::now() < self.deadline
                && current() == Some(self.scope)
                && self.scope.recipient_matches(wrapper)
        };
        if !live()
            || signed.challenge() != self.challenge
            || signed.signature().len() != SIGNATURE_BYTES
        {
            return Err(Error::Stale);
        }
        let bytes = signed
            .ciphertext()
            .signing_bytes(self.challenge)
            .ok_or(Error::Invalid)?;
        UnparsedPublicKey::new(&ML_DSA_65, self.public.as_slice())
            .verify(&bytes, signed.signature())
            .map_err(|_| Error::Denied)?;
        if !live() {
            return Err(Error::Stale);
        }
        let offer=harw_app_offer_crypto::open_candidate(self.challenge,signed.ciphertext(),wrapper)
            .map_err(crypto_error)?;
        if !live() {
            return Err(Error::Stale);
        }
        Ok(offer)
    }
}
/// The trusted native foreground producer supplies a wrap-only owner recipient
/// capability; the app must never receive the owner's unwrap key. The caller
/// must independently confirm permission to disclose this exact loaded IR.
pub fn seal_candidate(
    challenge: OfferChallenge,
    offer: &BrowserSourceOffer,
    wrapper: &PublicHpkeDekWrapper,
) -> Result<OfferCiphertext> {
    harw_app_offer_crypto::seal_candidate(challenge,offer,wrapper).map_err(crypto_error)
}
fn crypto_error(error:OfferCryptoError)->Error{
    match error{
        OfferCryptoError::Invalid=>Error::Invalid,
        OfferCryptoError::Denied=>Error::Denied,
        OfferCryptoError::Custody=>Error::Custody,
    }
}
