//! Explicit attribution on app_adapter.job.v1. Old endpoints reject this
//! shape. Never retry a failed attributed request as a dedicated-peer call.
use super::{Reply, Request};
use serde::{Deserialize, Serialize};

/// Reconstruct locally from the authenticated installation registry. These
/// fields are never accepted as wire claims. Signing lineage is independent
/// of the OS certificate and both custody keys are independent of transport.
#[derive(Clone, Serialize)]
pub struct Association {
    pub gateway: String,
    pub gateway_key: [u8; 32],
    pub profile: String,
    pub host_epoch: u64,
    pub tenant: String,
    pub user: String,
    pub member_node: String,
    pub member_key: [u8; 32],
    pub device: String,
    pub membership_revision: u64,
    pub package: String,
    pub uid: u32,
    pub android_user: u32,
    pub instance: [u8; 32],
    pub current_certificate: [u8; 32],
    pub signer: [u8; 32],
    pub installation_key: [u8; 32],
    pub partition: [u8; 32],
    pub revision: u64,
    pub intent_pin: [u8; 32],
    pub recipient_pin: [u8; 32],
}

impl Association {
    /// A correlation digest only. No key, signature or permission is issued.
    #[must_use]
    pub fn commitment(&self) -> Option<[u8; 32]> {
        if self.host_epoch == 0 || self.membership_revision == 0 || self.revision == 0
            || self.uid == 0 || self.member_key == self.installation_key
            || self.member_key == self.gateway_key || self.installation_key == self.gateway_key
            || self.intent_pin == self.recipient_pin
            || [self.member_key, self.gateway_key, self.instance, self.current_certificate,
                self.signer, self.installation_key, self.partition, self.intent_pin,
                self.recipient_pin].contains(&[0; 32])
            || [&self.gateway, &self.profile, &self.tenant, &self.user, &self.member_node,
                &self.device, &self.package].iter().any(|s| {
                    s.trim().is_empty() || s.len() > 512 || s.chars().any(char::is_control)
                })
        {
            return None;
        }
        Some(blake3::derive_key("harwness.paired.companion.association.v1",
            &serde_json::to_vec(self).ok()?))
    }
}

/// Enrollment-only possession challenge. It is not a job call, bearer
/// capability, installer identity or approval. The protected native owner
/// must independently bind the association, context and fresh local review.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EnrollmentChallenge {
    pub association: [u8;32],
    pub context: [u8;32],
    pub nonce: [u8;32],
}
impl EnrollmentChallenge {
    #[must_use]
    pub fn transcript(&self) -> Option<Vec<u8>> {
        if [self.association,self.context,self.nonce].contains(&[0;32]) {return None;}
        let mut bytes=b"harwness.paired.companion.enrollment.v1\0".to_vec();
        bytes.extend(self.association); bytes.extend(self.context); bytes.extend(self.nonce); Some(bytes)
    }
    #[must_use]
    pub fn review_binding(&self) -> Option<[u8;32]> {
        Some(blake3::derive_key("harwness.paired.companion.enrollment-review.v1",&self.transcript()?))
    }
}

/// Build locally from the exact approved operation and owner-issued binding.
/// Only the independently enrolled installation signs this transcript.
#[must_use]
pub fn transcript(
    association: [u8; 32], binding: [u8; 32], request: &Request, nonce: [u8; 32],
) -> Option<Vec<u8>> {
    if [association, binding, nonce].contains(&[0; 32]) { return None; }
    let mut bytes = b"harwness.paired.companion.job.v1\0".to_vec();
    bytes.extend(association);
    bytes.extend(binding);
    bytes.extend(nonce);
    bytes.extend(serde_json::to_vec(request).ok()?);
    Some(bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "attribution", rename_all = "snake_case", deny_unknown_fields)]
pub enum Call {
    Challenge {
        association: [u8; 32],
        binding: [u8; 32],
        request: Request,
    },
    Prove {
        association: [u8; 32],
        binding: [u8; 32],
        request: Request,
        nonce: [u8; 32],
        #[serde(deserialize_with = "signature")]
        signature: Vec<u8>,
    },
}

impl Call {
    #[must_use]
    pub fn request(&self) -> &Request {
        match self {
            Self::Challenge { request, .. } | Self::Prove { request, .. } => request,
        }
    }
}

// ML-DSA-65. Bound the signature before producing the typed request.
fn signature<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    use serde::de::{Error as _, SeqAccess, Visitor};
    struct Signature;
    impl<'de> Visitor<'de> for Signature {
        type Value = Vec<u8>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("one ML-DSA-65 signature")
        }
        fn visit_seq<S: SeqAccess<'de>>(self, mut s: S) -> Result<Vec<u8>, S::Error> {
            let mut bytes = Vec::with_capacity(3309);
            for _ in 0..3309 {
                bytes.push(s.next_element()?.ok_or_else(|| S::Error::custom("short signature"))?);
            }
            if s.next_element::<u8>()?.is_some() {
                return Err(S::Error::custom("oversized signature"));
            }
            Ok(bytes)
        }
    }
    d.deserialize_seq(Signature)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "attribution", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Challenge { nonce: [u8; 32] },
    Completed { reply: Reply },
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::WorkId;

    #[test]
    fn enrollment_challenge_has_exact_distinct_typed_transcript() {
        let c=EnrollmentChallenge{association:[1;32],context:[2;32],nonce:[3;32]};
        let mut expected=b"harwness.paired.companion.enrollment.v1\0".to_vec();
        expected.extend([1;32]);expected.extend([2;32]);expected.extend([3;32]);
        assert_eq!(c.transcript().unwrap(),expected);
        assert_eq!(c.review_binding(),Some(blake3::derive_key("harwness.paired.companion.enrollment-review.v1",&expected)));
        for changed in [EnrollmentChallenge{association:[4;32],..c},EnrollmentChallenge{context:[4;32],..c},EnrollmentChallenge{nonce:[4;32],..c}] {
            assert_ne!(changed.review_binding(),c.review_binding());
        }
        assert!(EnrollmentChallenge{nonce:[0;32],..c}.transcript().is_none());
        assert!(EnrollmentChallenge{context:[0;32],..c}.review_binding().is_none());
        let action=Request::Status{job:WorkId::new()};
        assert_ne!(transcript(c.association,c.context,&action,c.nonce).unwrap(),expected);
    }

    #[test]
    fn attributed_calls_have_no_legacy_fallback_or_mixed_shape() -> Result<(), serde_json::Error> {
        let request = Request::Submit { job: WorkId::new() };
        assert!(serde_json::from_value::<Call>(serde_json::to_value(&request)?).is_err());
        let mut value = serde_json::to_value(Call::Prove {
            association: [1; 32], binding: [2; 32], request,
            nonce: [3; 32], signature: vec![0; 3309],
        })?;
        assert!(serde_json::from_value::<Request>(value.clone()).is_err());
        serde_json::from_value::<Call>(value.clone())?;
        value["action"] = serde_json::json!("submit");
        assert!(serde_json::from_value::<Call>(value.clone()).is_err());
        if let Some(map) = value.as_object_mut() { map.remove("action"); }
        for n in [0, 3308, 3310] {
            value["signature"] = serde_json::json!(vec![0; n]);
            assert!(serde_json::from_value::<Call>(value.clone()).is_err());
        }
        Ok(())
    }
}
