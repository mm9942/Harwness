//! A one-use review of explicit, independently opted-in preference directives.
//! No transcript, owner policy secret, prompt, instruction, tool, or model state.

use std::{collections::HashSet, num::NonZeroU64};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};

pub const ASSISTANT_LEARNING_MAX_ROWS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningField {
    CommunicationStyle,
    Interests,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningScope {
    Instance,
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLearningValue {
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art,
}

impl AssistantLearningValue {
    #[must_use]
    pub const fn field(self) -> AssistantLearningField {
        match self {
            Self::Concise | Self::Detailed | Self::Conversational | Self::Formal => {
                AssistantLearningField::CommunicationStyle
            }
            Self::Music | Self::Science | Self::Literature | Self::Art => {
                AssistantLearningField::Interests
            }
        }
    }
}

fn valid_review(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLearningAction {
    #[serde(deserialize_with = "crate::wire::strict_empty")]
    List,
    Approve { review: String },
    Reject { review: String },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantLearningAction,
}

impl AssistantLearningRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        match &self.action {
            AssistantLearningAction::List => Ok(()),
            AssistantLearningAction::Approve { review }
            | AssistantLearningAction::Reject { review }
                if valid_review(review) =>
            {
                Ok(())
            }
            _ => Err(UiaProtocolError::Capabilities),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningProposal {
    pub review: String,
    pub field: AssistantLearningField,
    pub scope: AssistantLearningScope,
    pub value: AssistantLearningValue,
    pub prior: Option<AssistantLearningValue>,
    pub correction: bool,
}

impl AssistantLearningProposal {
    fn valid(&self) -> bool {
        valid_review(&self.review)
            && self.field == self.value.field()
            && self.prior.is_none_or(|value| value.field() == self.field)
            && (!self.correction || self.prior.is_some())
            && (self.field != AssistantLearningField::Interests
                || self.scope == AssistantLearningScope::Instance)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantLearningResult {
    Pending {
        rows: Vec<AssistantLearningProposal>,
    },
    #[serde(deserialize_with = "crate::wire::strict_empty")]
    Applied,
    #[serde(deserialize_with = "crate::wire::strict_empty")]
    Unchanged,
    #[serde(deserialize_with = "crate::wire::strict_empty")]
    Rejected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLearningReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub persona_revision: u64,
    pub result: AssistantLearningResult,
}

impl AssistantLearningReply {
    pub fn validate_for(&self, request: &AssistantLearningRequest) -> Result<(), UiaProtocolError> {
        use AssistantLearningAction as A;
        use AssistantLearningResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.checked_at >= self.expires_at
            || self.expires_at.as_nanosecond() - self.checked_at.as_nanosecond() > 90_000_000_000
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (A::List, R::Pending { rows }) => {
                let mut unique = HashSet::new();
                rows.len() <= ASSISTANT_LEARNING_MAX_ROWS
                    && rows
                        .iter()
                        .all(|row| row.valid() && unique.insert(&row.review))
            }
            (A::Approve { .. }, R::Applied) => self.persona_revision != 0,
            (A::Approve { .. }, R::Unchanged) | (A::Reject { .. }, R::Rejected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_learning_actions_and_results_reject_extra_fields() {
        let exact=serde_json::json!({"kind":"list"});
        assert_eq!(serde_json::to_value(AssistantLearningAction::List).unwrap(),exact);
        assert!(matches!(serde_json::from_value::<AssistantLearningAction>(exact),Ok(AssistantLearningAction::List)));
        assert!(serde_json::from_str::<AssistantLearningAction>(r#"{"kind":"list","review":null}"#).is_err());
        for (name,result) in [("applied",AssistantLearningResult::Applied),("unchanged",AssistantLearningResult::Unchanged),("rejected",AssistantLearningResult::Rejected)] {
            let exact=serde_json::json!({"kind":name});
            assert_eq!(serde_json::to_value(&result).unwrap(),exact);
            assert!(serde_json::from_value::<AssistantLearningResult>(exact).is_ok_and(|value|value==result));
            assert!(serde_json::from_value::<AssistantLearningResult>(serde_json::json!({"kind":name,"rows":[]})).is_err());
        }
    }

    #[test]
    fn only_typed_proposals_in_the_reviewed_field_are_allowed() {
        let mut row = AssistantLearningProposal {
            review: "ab".repeat(32),
            field: AssistantLearningField::CommunicationStyle,
            scope: AssistantLearningScope::Converse,
            value: AssistantLearningValue::Concise,
            prior: Some(AssistantLearningValue::Detailed),
            correction: true,
        };
        assert!(row.valid());
        row.prior = None;
        assert!(!row.valid());
        row.correction = false;
        row.value = AssistantLearningValue::Art;
        assert!(!row.valid());
        row.field = AssistantLearningField::Interests;
        assert!(!row.valid());
        row.scope = AssistantLearningScope::Instance;
        assert!(row.valid());
        row.review = "AB".repeat(32);
        assert!(!row.valid());
        assert!(
            serde_json::from_str::<AssistantLearningAction>(
                r#"{"kind":"list","source":"private"}"#
            )
            .is_err()
        );
    }
}
