use harw_app_offer_crypto::{open_candidate, seal_candidate};
use harw_protocol::app_adapter::page::{
    offer::BrowserSourceOffer,
    offer_transport::{OfferChallenge, OfferCiphertext},
};
use harw_secrets::{CryptoPolicy, DekWrapper, LocalHpkeDekWrapper, PublicHpkeDekWrapper};
use secrecy::SecretBox;

#[test]
fn public_producer_and_owner_consume_the_same_exact_body() -> Result<(), Box<dyn std::error::Error>> {
    let owner=LocalHpkeDekWrapper::new("fixture/browser-owner",3,CryptoPolicy::strongest(),SecretBox::new(vec![6;32].into_boxed_slice()))?;
    let pin=owner.public_wrap_pin().ok_or("pin")?;
    let public=PublicHpkeDekWrapper::from_pinned(owner.key_id(),owner.key_generation(),owner.policy(),owner.public_key_bytes().to_vec(),pin)?;
    let challenge=OfferChallenge{association:[1;32],visit:[2;32],recipient:pin,nonce:[3;32]};
    let offer=BrowserSourceOffer::capture(7,4,"de",[(77,"Café"),(18,"Yes")]).ok_or("offer")?;
    let sealed=seal_candidate(challenge,&offer,&public)?;
    assert!(!sealed.bytes().windows("Café".len()).any(|x|x=="Café".as_bytes()));
    assert_eq!(open_candidate(challenge,&sealed,&owner)?.commitment(),offer.commitment());
    assert!(open_candidate(challenge,&sealed,&public).is_err());
    let wrong_challenge=OfferChallenge{nonce:[4;32],..challenge};
    assert!(open_candidate(wrong_challenge,&sealed,&owner).is_err());
    let wrong=LocalHpkeDekWrapper::new(owner.key_id(),owner.key_generation(),owner.policy(),SecretBox::new(vec![8;32].into_boxed_slice()))?;
    let wrong_pin=wrong.public_wrap_pin().ok_or("wrong pin")?;
    let substituted=PublicHpkeDekWrapper::from_pinned(wrong.key_id(),wrong.key_generation(),wrong.policy(),wrong.public_key_bytes().to_vec(),wrong_pin)?;
    assert!(seal_candidate(challenge,&offer,&substituted).is_err());
    assert!(open_candidate(challenge,&sealed,&wrong).is_err());
    let mut trailing=sealed.bytes().to_vec();trailing.push(b' ');
    let trailing=OfferCiphertext::new(trailing).ok_or("ciphertext")?;
    assert!(open_candidate(challenge,&trailing,&owner).is_err());
    Ok(())
}
