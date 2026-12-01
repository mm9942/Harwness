//! Immutable background data captured by the local producer.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{ContentDigest, ItemId, SessionId, ToolCallId};

pub const MAX_BACKGROUND_RESULT_BYTES: usize = 16 * 1024;

/// Which existing owner produced this data. These are provenance fields,
/// independent of any permission to read, execute or control the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackgroundSource {
    ChildCompletion {
        child: SessionId,
        handoff: Option<ToolCallId>,
    },
    ChildMessage {
        child: SessionId,
        question: bool,
    },
    Job {
        owner: SessionId,
        job_id: String,
    },
    OperatorShell {
        request: ItemId,
    },
}

/// One bounded snapshot intended for an exact recipient session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundResult {
    id: ItemId,
    recipient: SessionId,
    source: BackgroundSource,
    body: String,
    digest: ContentDigest,
}

impl BackgroundResult {
    pub fn capture(recipient: SessionId, source: BackgroundSource, body: String) -> Option<Self> {
        Self::capture_with_id(ItemId::new(), recipient, source, body)
    }

    /// Rebuild a record with its producer's original delivery identifier.
    pub fn capture_with_id(
        id: ItemId,
        recipient: SessionId,
        source: BackgroundSource,
        mut body: String,
    ) -> Option<Self> {
        if body.len() > MAX_BACKGROUND_RESULT_BYTES {
            let mut end = MAX_BACKGROUND_RESULT_BYTES - "…".len();
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body.truncate(end);
            body.push('…');
        }
        let digest = digest(&id, &recipient, &source, &body)?;
        let result = Self {
            id,
            recipient,
            source,
            body,
            digest,
        };
        result.is_valid().then_some(result)
    }

    #[must_use]
    pub fn id(&self) -> &ItemId {
        &self.id
    }

    #[must_use]
    pub fn recipient(&self) -> &SessionId {
        &self.recipient
    }

    #[must_use]
    pub fn source(&self) -> &BackgroundSource {
        &self.source
    }

    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }

    #[must_use]
    pub fn digest(&self) -> ContentDigest {
        self.digest
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        let id = |value: &str| {
            !value.is_empty()
                && value.len() <= 256
                && !value
                    .chars()
                    .any(|ch| ch.is_control() || ch.is_whitespace())
        };
        let source_valid = match &self.source {
            BackgroundSource::ChildCompletion { child, handoff } => {
                child != &self.recipient
                    && id(child.as_str())
                    && handoff.as_ref().is_none_or(|call| id(call.as_str()))
            }
            BackgroundSource::ChildMessage { child, .. } => {
                child != &self.recipient && id(child.as_str())
            }
            BackgroundSource::Job { owner, job_id } => id(owner.as_str()) && id(job_id),
            BackgroundSource::OperatorShell { request } => id(request.as_str()),
        };
        source_valid
            && id(self.id.as_str())
            && id(self.recipient.as_str())
            && !self.body.trim().is_empty()
            && self.body.len() <= MAX_BACKGROUND_RESULT_BYTES
            && digest(&self.id, &self.recipient, &self.source, &self.body) == Some(self.digest)
    }

    #[must_use]
    pub fn valid_for(&self, recipient: &SessionId) -> bool {
        &self.recipient == recipient && self.is_valid()
    }
}

impl fmt::Debug for BackgroundResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackgroundResult")
            .field("id", &self.id)
            .field("recipient", &self.recipient)
            .field("source", &self.source)
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

fn digest(
    id: &ItemId,
    recipient: &SessionId,
    source: &BackgroundSource,
    body: &str,
) -> Option<ContentDigest> {
    let encoded =
        serde_json::to_vec(&("harw/background-result/v1", id, recipient, source, body)).ok()?;
    Some(ContentDigest::of(&encoded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_digest_binds_producer_recipient_and_complete_utf8_content() {
        let session = SessionId::new();
        let body = format!("{}\noriginal tail", "ä".repeat(16 * 1024));
        let record = BackgroundResult::capture(
            session.clone(),
            BackgroundSource::ChildCompletion {
                child: SessionId::new(),
                handoff: None,
            },
            body.clone(),
        )
        .unwrap();
        assert!(record.valid_for(&session));
        assert!(!record.valid_for(&SessionId::new()));
        assert_eq!(record.body(), body);
        let changed_tail = BackgroundResult::capture_with_id(
            record.id().clone(),
            session,
            record.source().clone(),
            body.replace("original tail", "different tail"),
        )
        .unwrap();
        assert_ne!(record.digest(), changed_tail.digest());

        let mut encoded = serde_json::to_value(&record).unwrap();
        encoded["source"]["child"] = serde_json::json!(SessionId::new());
        let changed: BackgroundResult = serde_json::from_value(encoded).unwrap();
        assert!(!changed.is_valid());
    }
}
