//! An independent read of one currently granted creator session. No shared
//! endpoint, transcript, turn identifiers, raw tool names or prompt text.
use harw_types::{RequestDiagnostics, SessionId};
use serde::{Deserialize, Serialize};

use super::{DiagnosticViewer, EndpointRef, MAX_LEASE_SECS};

pub const FEATURE: &str = "session.context.v1";
pub const METHOD: &str = "session.context";

/// Use the same bounded selector for the two local approvals and the wire.
#[must_use]
pub fn valid_session(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub session: SessionId,
    pub runtime_epoch: u64,
}

impl Request {
    #[must_use]
    pub fn valid(&self) -> bool {
        valid_session(self.session.as_str()) && self.runtime_epoch != 0
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub viewer: DiagnosticViewer,
    pub target: EndpointRef,
    pub session: SessionId,
    pub remaining_ms: u32,
    pub observation: Observation,
}

impl Reply {
    #[must_use]
    pub fn valid_for(&self, request: &Request) -> bool {
        request.valid()
            && self.viewer.valid()
            && self.target.valid()
            && self.target.runtime_epoch == request.runtime_epoch
            && self.session == request.session
            && (1..=u32::from(MAX_LEASE_SECS) * 1000).contains(&self.remaining_ms)
            && self
                .observation
                .round
                .as_ref()
                .and_then(|row| row.diagnostics.as_ref())
                .and_then(|diagnostics| diagnostics.inspector.as_deref())
                .is_none_or(harw_types::RequestInspector::valid_labels)
    }
}

/// Absence of a live measurement is distinct from a measured zero.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub round: Option<Round>,
    pub compaction: Option<Compaction>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Round {
    pub used_tokens: u64,
    pub window_tokens: u64,
    pub history_items_dropped: u32,
    pub estimated_next_tokens: Option<u64>,
    pub threshold_tokens: Option<u64>,
    pub reserve_tokens: Option<u64>,
    pub diagnostics: Option<RequestDiagnostics>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compaction {
    pub items_before: u32,
    pub items_after: u32,
    pub tokens_before: Option<u64>,
    pub tokens_after: Option<u64>,
    pub summarized: bool,
    pub elided_results: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ClientChannel;

    #[test]
    fn exact_context_feature_is_isolated_and_never_takes_an_actor_or_prompt() {
        assert!(ClientChannel::Endpoint.session_method_allowed(METHOD));
        for other in [
            ClientChannel::Assistant,
            ClientChannel::Session,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(METHOD));
        }
        let mut request = serde_json::json!({"session":"my-session", "runtime_epoch":1});
        assert!(serde_json::from_value::<Request>(request.clone()).is_ok_and(|r| r.valid()));
        request["viewer"] = serde_json::json!("someone-else");
        assert!(serde_json::from_value::<Request>(request).is_err());
        assert!(!valid_session(&"x".repeat(129)));
        for bad in ["../other", "x/y", "x\r", "x\u{202e}", ""] {
            assert!(!valid_session(bad));
        }
    }
}
