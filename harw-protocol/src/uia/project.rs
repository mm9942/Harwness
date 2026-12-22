//! Bind a fresh Assistant channel to one project conversation.
//!
//! This is the first and only bind on the channel, before any other request.
//! Later requests keep their shape. The IDs are a selection and no grant. A
//! refused bind never falls back to the canonical conversation.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, UiaProtocolError};
use crate::project_memory::{PartId, ProjectId, ProjectMemorySettings};

const MAX_PROJECT_LABEL_CHARS: usize = 256;

/// The exact selection. The server resolves the part itself.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProjectRequest {
    pub instance: AssistantInstanceRef,
    pub project_id: ProjectId,
}

impl AssistantProjectRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()
    }
}

/// The project conversation this channel now serves.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProjectReply {
    pub instance: AssistantInstanceRef,
    pub project_id: ProjectId,
    pub part_id: PartId,
    /// Policy revision observed at the bind.
    pub revision: NonZeroU64,
    pub label: String,
    pub settings: ProjectMemorySettings,
}

impl AssistantProjectReply {
    pub fn validate_for(&self, request: &AssistantProjectRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.project_id != request.project_id
            || !super::safe_text(&self.label, MAX_PROJECT_LABEL_CHARS)
            || !self.settings.valid()
        {
            return Err(UiaProtocolError::Project);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn instance() -> Value {
        json!({
            "key": {
                "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                          "tenant":"tenant","user_id":"member"},
                "instance_id":"assistant-1"
            },
            "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
        })
    }

    fn request() -> Value {
        json!({"instance": instance(), "project_id": "a1".repeat(16)})
    }

    fn reply() -> Value {
        json!({
            "instance": instance(), "project_id": "a1".repeat(16), "part_id": "b2".repeat(32),
            "revision": 3, "label": "Notes",
            "settings": {"read_general": false, "include_unknown_origin": false,
                         "read_projects": true, "released": false}
        })
    }

    fn check(reply: Value) -> TestResult<bool> {
        let request: AssistantProjectRequest =
            serde_json::from_value(request()).map_err(ctx("request"))?;
        let reply: AssistantProjectReply = serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    #[test]
    fn a_bind_round_trips_and_names_its_exact_selection() -> TestResult {
        let bind: AssistantProjectRequest =
            serde_json::from_value(request()).map_err(ctx("request"))?;
        bind.validate().map_err(ctx("valid request"))?;
        assert_eq!(
            serde_json::to_value(&bind).map_err(ctx("encode request"))?,
            request()
        );
        let bound: AssistantProjectReply = serde_json::from_value(reply()).map_err(ctx("reply"))?;
        bound.validate_for(&bind).map_err(ctx("valid reply"))?;
        assert_eq!(
            serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
            reply()
        );
        Ok(())
    }

    #[test]
    fn a_reply_for_another_project_or_instance_is_refused() -> TestResult {
        assert!(check(reply())?);
        let mut project = reply();
        project["project_id"] = json!("c3".repeat(16));
        assert!(!check(project)?);
        let mut other = reply();
        other["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!check(other)?);
        let mut epoch = reply();
        epoch["instance"]["coordinator"]["epoch"] = json!(2);
        assert!(!check(epoch)?);
        let mut name = reply();
        name["label"] = json!("two\nlines");
        assert!(!check(name)?);
        let mut settings = reply();
        settings["settings"]["include_unknown_origin"] = json!(true);
        assert!(!check(settings)?);
        Ok(())
    }

    #[test]
    fn unknown_fields_and_a_missing_revision_are_refused() {
        let mut bind = request();
        bind["part_id"] = json!("b2".repeat(32));
        assert!(serde_json::from_value::<AssistantProjectRequest>(bind).is_err());
        let mut bound = reply();
        bound["path"] = json!("x");
        assert!(serde_json::from_value::<AssistantProjectReply>(bound).is_err());
        let mut revision = reply();
        revision["revision"] = json!(0);
        assert!(serde_json::from_value::<AssistantProjectReply>(revision).is_err());
    }
}
