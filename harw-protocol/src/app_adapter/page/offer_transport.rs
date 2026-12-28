//! Bounded ciphertext-only candidate offer wire. Distinct from existing job
//! RPCs and from reviewed result delivery; decoding does not grant authority.
use super::Digest;
const MAGIC: &[u8; 8] = b"HBOFR001";
pub const MAX_CIPHERTEXT_BYTES: usize = 65_536;
pub const SIGNATURE_BYTES: usize = 3309;
const HEADER: usize = 8 + 4 * 32 + 4;
pub const MAX_WIRE_BYTES: usize = HEADER + MAX_CIPHERTEXT_BYTES + SIGNATURE_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OfferChallenge {
    pub association: Digest,
    pub visit: Digest,
    pub recipient: Digest,
    pub nonce: Digest,
}
impl OfferChallenge {
    pub fn valid(&self) -> bool {
        ![self.association, self.visit, self.recipient, self.nonce].contains(&[0; 32])
    }
    pub fn commitment(&self) -> Option<Digest> {
        if !self.valid() {
            return None;
        }
        let mut h =
            blake3::Hasher::new_derive_key("harwness.app-adapter.browser-offer-challenge.v1");
        for field in [self.association, self.visit, self.recipient, self.nonce] {
            h.update(&field);
        }
        Some(*h.finalize().as_bytes())
    }
}
/// Already recipient-encrypted bytes, not a plaintext source container.
pub struct OfferCiphertext(Vec<u8>);
impl OfferCiphertext {
    pub fn new(bytes: Vec<u8>) -> Option<Self> {
        (1..=MAX_CIPHERTEXT_BYTES)
            .contains(&bytes.len())
            .then_some(Self(bytes))
    }
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn signing_bytes(&self, challenge: OfferChallenge) -> Option<Vec<u8>> {
        let pin = challenge.commitment()?;
        let mut out = b"harwness.app-adapter.browser-offer-proof.v1\0".to_vec();
        out.extend(pin);
        out.extend((self.0.len() as u32).to_be_bytes());
        out.extend(blake3::derive_key(
            "harwness.app-adapter.browser-offer-ciphertext.v1",
            &self.0,
        ));
        Some(out)
    }
}
/// No Serde, generic command, plaintext, model route, or grant fields. Strict
/// length-prefixed binary; no trailing bytes or ambiguous duplicate fields.
pub struct SealedBrowserOffer {
    challenge: OfferChallenge,
    ciphertext: OfferCiphertext,
    signature: Vec<u8>,
}
impl SealedBrowserOffer {
    pub fn new(
        challenge: OfferChallenge,
        ciphertext: OfferCiphertext,
        signature: Vec<u8>,
    ) -> Option<Self> {
        (challenge.valid() && signature.len() == SIGNATURE_BYTES).then_some(Self {
            challenge,
            ciphertext,
            signature,
        })
    }
    pub fn challenge(&self) -> OfferChallenge {
        self.challenge
    }
    pub fn ciphertext(&self) -> &OfferCiphertext {
        &self.ciphertext
    }
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }
    pub fn encode(&self) -> Option<Vec<u8>> {
        if !self.challenge.valid() || self.signature.len() != SIGNATURE_BYTES {
            return None;
        }
        let mut out = Vec::with_capacity(HEADER + self.ciphertext.0.len() + SIGNATURE_BYTES);
        out.extend(MAGIC);
        for field in [
            self.challenge.association,
            self.challenge.visit,
            self.challenge.recipient,
            self.challenge.nonce,
        ] {
            out.extend(field);
        }
        out.extend((self.ciphertext.0.len() as u32).to_be_bytes());
        out.extend(self.ciphertext.bytes());
        out.extend(&self.signature);
        Some(out)
    }
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_WIRE_BYTES
            || bytes.len() < HEADER + SIGNATURE_BYTES + 1
            || bytes.get(..8)? != MAGIC
        {
            return None;
        }
        let challenge = OfferChallenge {
            association: bytes[8..40].try_into().ok()?,
            visit: bytes[40..72].try_into().ok()?,
            recipient: bytes[72..104].try_into().ok()?,
            nonce: bytes[104..136].try_into().ok()?,
        };
        let size = u32::from_be_bytes(bytes[136..140].try_into().ok()?) as usize;
        if !(1..=MAX_CIPHERTEXT_BYTES).contains(&size)
            || bytes.len() != HEADER + size + SIGNATURE_BYTES
        {
            return None;
        }
        Self::new(
            challenge,
            OfferCiphertext::new(bytes[HEADER..HEADER + size].to_vec())?,
            bytes[HEADER + size..].to_vec(),
        )
    }
}
