//! Reconnect-safe, read-only lookup of one explicit Assistant submit.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, UiaProtocolError,
    submit_wire::{valid_item, valid_request_id},
};

/// A correlated read on a new authenticated carrier. The server independently
/// checks the full expected instance, current grant and configuration.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSubmitStatusRequest {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical: Option<AssistantHistoricalReceiptWitness>,
}

/// Original local receipt provenance. This is correlated with the canonical
/// row, and cannot authorize a request or assert the server's original epoch.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantHistoricalReceiptWitness {
    pub original_epoch: NonZeroU64,
    pub text_digest: ContentDigest,
}

impl AssistantSubmitStatusRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        if !valid_request_id(&self.request_id)
            || self
                .historical
                .is_some_and(|witness| witness.original_epoch >= self.instance.coordinator.epoch)
        {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

/// A result from the authorized canonical log, without plaintext.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSubmitStatus {
    /// This snapshot did not confirm the user's record. The original turn
    /// might still be running, so this never authorizes another submission.
    Unknown,
    UserCommitted {
        user_message: ItemId,
    },
    Completed {
        user_message: ItemId,
        assistant_message: ItemId,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSubmitStatusReply {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub request_id: String,
    pub status: AssistantSubmitStatus,
}

impl AssistantSubmitStatusReply {
    /// The caller also matches the exact expected instance, config and request
    /// ID before interpreting this reply.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        if !valid_request_id(&self.request_id) {
            return Err(UiaProtocolError::Submit);
        }
        let status_is_valid = match &self.status {
            AssistantSubmitStatus::Unknown => true,
            AssistantSubmitStatus::UserCommitted { user_message } => valid_item(user_message),
            AssistantSubmitStatus::Completed {
                user_message,
                assistant_message,
            } => {
                user_message != assistant_message
                    && valid_item(user_message)
                    && valid_item(assistant_message)
            }
        };
        if !status_is_valid {
            return Err(UiaProtocolError::Submit);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn receipt_lookup_contains_no_submit_proof_or_message() -> TestResult {
        let issuer_key_fingerprint = [1u8; 32];
        let key_fingerprint = [2u8; 32];
        let mut request = json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "hub",
                        "issuer_key_fingerprint": issuer_key_fingerprint,
                        "tenant": "tenant",
                        "user_id": "member",
                    },
                    "instance_id": "assistant-1",
                },
                "coordinator": { "node": "host", "key_fingerprint": key_fingerprint, "epoch": 1 },
            },
            "config_revision": 5,
            "request_id": "fixture_request-1",
        });
        let typed: AssistantSubmitStatusRequest =
            serde_json::from_value(request.clone()).map_err(ctx("decode status request"))?;
        typed.validate().map_err(ctx("validate status request"))?;
        assert!(typed.historical.is_none());
        let mut historical = request.clone();
        historical["historical"] = json!({
            "original_epoch": 1,
            "text_digest": ContentDigest::of(b"original message"),
        });
        let invalid: AssistantSubmitStatusRequest =
            serde_json::from_value(historical.clone()).map_err(ctx("historical request"))?;
        assert!(invalid.validate().is_err());
        historical["instance"]["coordinator"]["epoch"] = json!(2);
        let historical: AssistantSubmitStatusRequest =
            serde_json::from_value(historical).map_err(ctx("new epoch request"))?;
        historical.validate().map_err(ctx("historical status"))?;
        request["text"] = json!("An explicit submit body is invalid here");
        assert!(serde_json::from_value::<AssistantSubmitStatusRequest>(request).is_err());
        let reply = AssistantSubmitStatusReply {
            instance: typed.instance,
            config_revision: typed.config_revision,
            request_id: typed.request_id,
            status: AssistantSubmitStatus::Unknown,
        };
        reply.validate().map_err(ctx("validate status reply"))?;
        let value = serde_json::to_value(reply).map_err(ctx("encode status reply"))?;
        assert_eq!(value["status"], json!({ "state": "unknown" }));
        Ok(())
    }
}
