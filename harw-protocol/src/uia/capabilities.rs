//! Read-only inventory of the tools of one assistant and why a tool is not
//! available. No argument, path, command, prompt or tool description can cross
//! this boundary. A row grants nothing: each call is still admitted on its
//! own. A page can be short, because the carrier limits its bytes.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, NodeId, PermissionTier};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    persona_editor::{fresh, labels, page},
    scope_id,
};

pub const ASSISTANT_CAPABILITIES_PAGE: usize = 100;
const MAX_TOOLS: u16 = 1024;
const MAX_TOOL_NAME_BYTES: usize = 128;
const MAX_FEATURE_BYTES: usize = 96;
const MAX_ROLES: usize = 8;

/// An identifier of a tool, never a command line or a path to run.
pub(super) fn tool_name(name: &str) -> bool {
    (1..=MAX_TOOL_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
}

fn feature_name(name: &str) -> bool {
    (1..=MAX_FEATURE_BYTES).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantCapabilitySurface {
    Conversation,
    Work,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantToolUnavailable {
    WorkSessionUnavailable,
    ExecutionScopeUnavailable,
    TurnDoesNotAllowTools,
    /// Also an unknown or unauthorized tool. The host does not tell them apart.
    ToolNotAdmitted,
    OperatorCommandNotAdmitted,
    NodeUnreachable,
    FeatureNotOffered,
    NotConfigured,
    NotGranted,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantToolAccess {
    Direct {},
    /// Only a worker with one of these roles can use the tool.
    Delegated {
        roles: Vec<String>,
    },
    /// Only a human can use it, with at least this tier.
    OperatorOnly {
        permission: PermissionTier,
    },
    Unavailable {
        reason: AssistantToolUnavailable,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feature: Option<String>,
    },
}

impl AssistantToolAccess {
    fn valid(&self) -> bool {
        match self {
            Self::Direct {} | Self::OperatorOnly { .. } => true,
            Self::Delegated { roles } => (1..=MAX_ROLES).contains(&roles.len()) && labels(roles),
            Self::Unavailable { node, feature, .. } => {
                node.as_ref().is_none_or(|node| scope_id(node.as_str()))
                    && feature.as_deref().is_none_or(feature_name)
            }
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantToolRow {
    pub name: String,
    pub access: AssistantToolAccess,
    /// Whether the tool is part of the baseline. None means that the host
    /// made no comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<bool>,
}

/// Coverage of the baseline, as information and never as a target to grant.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantToolParity {
    pub baseline: u16,
    pub available: u16,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantCapabilitiesAction {
    /// Later pages need the inventory digest of the first page.
    Inspect {
        surface: AssistantCapabilitySurface,
        offset: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inventory: Option<ContentDigest>,
    },
}

impl AssistantCapabilitiesAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        let Self::Inspect { .. } = self;
        false
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCapabilitiesRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantCapabilitiesAction,
}

impl AssistantCapabilitiesRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        let AssistantCapabilitiesAction::Inspect {
            offset, inventory, ..
        } = &self.action;
        (*offset < MAX_TOOLS && (*offset == 0 || inventory.is_some()))
            .then_some(())
            .ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantCapabilitiesResult {
    View {
        surface: AssistantCapabilitySurface,
        rows: Vec<AssistantToolRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
        /// Names this exact inventory, not a permission.
        inventory: ContentDigest,
        /// None means that the host made no comparison.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parity: Option<AssistantToolParity>,
    },
    /// The requested inventory is no longer current. Start again at zero.
    Changed {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCapabilitiesReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub result: AssistantCapabilitiesResult,
}

impl AssistantCapabilitiesReply {
    pub fn validate_for(
        &self,
        request: &AssistantCapabilitiesRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantCapabilitiesAction as A;
        use AssistantCapabilitiesResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || !fresh(self.checked_at, self.expires_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Inspect {
                    surface,
                    offset,
                    inventory: requested,
                },
                R::View {
                    surface: shown,
                    rows,
                    next_offset,
                    inventory,
                    parity,
                },
            ) => {
                shown == surface
                    && requested.is_none_or(|requested| requested == *inventory)
                    && page(
                        *offset,
                        rows.len(),
                        *next_offset,
                        ASSISTANT_CAPABILITIES_PAGE,
                        MAX_TOOLS,
                    )
                    && parity
                        .as_ref()
                        .is_none_or(|parity| parity.available <= parity.baseline)
                    && rows.iter().enumerate().all(|(i, row)| {
                        tool_name(&row.name)
                            && row.access.valid()
                            && row.baseline.is_some() == parity.is_some()
                            && !rows[..i].iter().any(|other| other.name == row.name)
                    })
            }
            (A::Inspect { inventory, .. }, R::Changed {}) => inventory.is_some(),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn request(offset: u16, inventory: Option<&str>) -> Value {
        let mut request = json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2,
            "action":{"kind":"inspect","surface":"work","offset":offset}
        });
        if let Some(inventory) = inventory {
            request["action"]["inventory"] = json!(inventory.repeat(32));
        }
        request
    }

    fn reply(result: Value) -> Value {
        let mut reply = request(0, None);
        if let Some(fields) = reply.as_object_mut() {
            fields.remove("action");
        }
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["result"] = result;
        reply
    }

    fn view(rows: Vec<Value>, next: Option<u16>) -> Value {
        let mut view = json!({"kind":"view","surface":"work","rows":rows,
                              "inventory":"a1".repeat(32)});
        if let Some(next) = next {
            view["next_offset"] = json!(next);
        }
        view
    }

    fn tool(name: &str) -> Value {
        json!({"name":name,"access":{"kind":"direct"}})
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantCapabilitiesRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantCapabilitiesRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantCapabilitiesReply =
            serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        let mut compared = view(
            vec![
                json!({"name":"files.read","access":{"kind":"direct"},"baseline":true}),
                json!({"name":"shell","access":{"kind":"delegated","roles":["worker"]},
                       "baseline":true}),
                json!({"name":"admin","access":{"kind":"operator_only","permission":"owner"},
                       "baseline":false}),
                json!({"name":"remote","access":{"kind":"unavailable",
                       "reason":"node_unreachable","node":"node-2","feature":"assistant.x.v1"},
                       "baseline":true}),
            ],
            Some(4),
        );
        compared["parity"] = json!({"baseline":3,"available":2});
        for (sent, answer) in [
            (request(0, None), reply(compared)),
            (
                request(100, Some("a1")),
                reply(view(vec![tool("last")], None)),
            ),
            (request(0, Some("a2")), reply(json!({"kind":"changed"}))),
        ] {
            let typed: AssistantCapabilitiesRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert!(!typed.action.writes());
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantCapabilitiesReply =
                serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
            bound.validate_for(&typed).map_err(ctx("valid reply"))?;
            assert_eq!(
                serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
                answer
            );
        }
        Ok(())
    }

    #[test]
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let good = || reply(view(vec![], None));
        assert!(accepts(request(0, None), good())?);
        let mut foreign = good();
        foreign["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(request(0, None), foreign)?);
        let mut definition = good();
        definition["definition"]["id"] = json!("other");
        assert!(!accepts(request(0, None), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
        ] {
            let mut other = good();
            other[field] = value;
            assert!(!accepts(request(0, None), other)?);
        }
        let mut surface = good();
        surface["result"]["surface"] = json!("conversation");
        assert!(!accepts(request(0, None), surface)?);
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantCapabilitiesReply>(value).is_ok();
        assert!(decoded(reply(view(vec![tool("a")], None))));
        let mut described = tool("a");
        described["description"] = json!("x");
        assert!(!decoded(reply(view(vec![described], None))));
        let mut command = tool("a");
        command["access"]["command"] = json!("x");
        assert!(!decoded(reply(view(vec![command], None))));
        assert!(!decoded(reply(json!({"kind":"changed","path":"x"}))));
        let mut top = request(0, None);
        top["actor"] = json!("owner");
        assert!(serde_json::from_value::<AssistantCapabilitiesRequest>(top).is_err());
        let mut action = request(0, None);
        action["action"]["tool"] = json!("x");
        assert!(serde_json::from_value::<AssistantCapabilitiesRequest>(action).is_err());
    }

    #[test]
    fn a_comparison_covers_every_row_or_none() -> TestResult {
        let mut row = tool("a");
        let mut parity = view(vec![row.clone()], None);
        parity["parity"] = json!({"baseline":1,"available":1});
        assert!(!accepts(request(0, None), reply(parity.clone()))?);
        row["baseline"] = json!(false);
        assert!(!accepts(
            request(0, None),
            reply(view(vec![row.clone()], None))
        )?);
        parity["rows"] = json!([row]);
        assert!(accepts(request(0, None), reply(parity.clone()))?);
        parity["parity"]["available"] = json!(2);
        assert!(!accepts(request(0, None), reply(parity))?);
        Ok(())
    }

    #[test]
    fn pages_are_bounded_and_follow_one_inventory() -> TestResult {
        let rows = |count: usize| -> Vec<Value> {
            (0..count).map(|i| tool(&format!("tool_{i}"))).collect()
        };
        assert!(accepts(
            request(0, None),
            reply(view(rows(100), Some(100)))
        )?);
        assert!(!accepts(request(0, None), reply(view(rows(101), None)))?);
        assert!(!accepts(
            request(0, None),
            reply(view(vec![tool("a"), tool("a")], None))
        )?);
        assert!(!valid(request(100, None))?);
        assert!(!valid(request(MAX_TOOLS, Some("a1")))?);
        assert!(!accepts(
            request(100, Some("a2")),
            reply(view(rows(1), None))
        )?);
        let changed = || reply(json!({"kind":"changed"}));
        assert!(accepts(request(100, Some("a2")), changed())?);
        assert!(!accepts(request(0, None), changed())?);
        Ok(())
    }

    #[test]
    fn names_roles_and_features_are_plain_identifiers() -> TestResult {
        for wrong in [
            tool(""),
            tool("rm -rf"),
            tool(&"a".repeat(129)),
            json!({"name":"a","access":{"kind":"delegated","roles":[]}}),
            json!({"name":"a","access":{"kind":"delegated","roles":["worker","worker"]}}),
            json!({"name":"a","access":{"kind":"unavailable","reason":"feature_not_offered",
                   "feature":"Not A Feature"}}),
        ] {
            assert!(!accepts(request(0, None), reply(view(vec![wrong], None)))?);
        }
        Ok(())
    }
}
