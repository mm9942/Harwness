//! Negotiated, read-only federated MemoryPort. A request addresses one
//! pre-approved immutable record. The authenticated channel and current
//! independent source policy are mandatory. A ticket is only a comparison
//! digest, never a bearer proof, query, path, selector or caller identity.

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::uia::AssistantInstanceId;

pub const PATH: &str = "/harw/agent-internal/v1/memory";
pub const CAPABILITY_HEADER: &str = "x-harw-internal-memory";
pub const CAPABILITY: &str = "scoped-record-v1";
pub const MEDIA_TYPE: &str = "application/vnd.harw.internal.memory-v1+json";
pub const MAX_REQUEST: usize = 1024;
pub const MAX_RESPONSE: usize = 16 * 1024;
pub const MAX_TEXT: usize = 3 * 1024 + 1;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Read,
    Recheck,
}

/// The consumer commitment includes the exact owner, instance, installation,
/// device revision, allowed processing route and both Internal identities.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRead {
    pub instance: AssistantInstanceId,
    pub share: ContentDigest,
    pub consumer: ContentDigest,
    pub operation: Operation,
    pub nonce: [u8; 16],
}

impl MemoryRead {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.nonce != [0; 16]
            && self.share.as_bytes() != &[0; 32]
            && self.consumer.as_bytes() != &[0; 32]
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryPage {
    pub request: MemoryRead,
    pub digest: ContentDigest,
    pub expires_at: Timestamp,
    pub text: Option<String>,
}

impl MemoryPage {
    #[must_use]
    pub fn current(&self, request: &MemoryRead) -> bool {
        self.matches(request, Timestamp::now())
    }

    /// This checks the frame. The receiving application separately checks the
    /// expected digest, expiry, current local mount and destination grant.
    #[must_use]
    pub fn matches(&self, request: &MemoryRead, now: Timestamp) -> bool {
        request.valid()
            && &self.request == request
            && self.digest.as_bytes() != &[0; 32]
            && self.expires_at > now
            && match (request.operation, &self.text) {
                (Operation::Read, Some(text)) => {
                    !text.is_empty()
                        && text.len() <= MAX_TEXT
                        && self.digest == ContentDigest::of(text.as_bytes())
                }
                (Operation::Recheck, None) => true,
                _ => false,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_fresh_read_and_content_free_recheck_do_not_interchange()
    -> Result<(), Box<dyn std::error::Error>> {
        let request = MemoryRead {
            instance: AssistantInstanceId::parse("source")?,
            share: ContentDigest::of(b"one grant"),
            consumer: ContentDigest::of(b"installation and purpose"),
            operation: Operation::Read,
            nonce: [3; 16],
        };
        let mut page = MemoryPage {
            request: request.clone(),
            digest: ContentDigest::of(b"indigo"),
            expires_at: Timestamp::MAX,
            text: Some("indigo".into()),
        };
        let now = Timestamp::now();
        assert!(page.matches(&request, now));
        let mut missing_nonce = request.clone();
        missing_nonce.nonce = [0; 16];
        assert!(!missing_nonce.valid());
        assert!(!page.matches(&request, Timestamp::MAX));
        page.request.nonce[0] ^= 1;
        assert!(!page.matches(&request, now));
        page.request = request.clone();
        page.text = Some("changed".into());
        assert!(!page.matches(&request, now));
        page.text = None;
        assert!(!page.matches(&request, now));
        page.request.operation = Operation::Recheck;
        assert!(!page.matches(&request, now));
        assert!(page.matches(&page.request, now));
        page.text = Some("indigo".into());
        assert!(!page.matches(&page.request, now));
        Ok(())
    }
}
