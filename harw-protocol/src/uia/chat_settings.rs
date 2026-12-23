//! Owner settings of one personal chat: default purpose, restriction, working
//! context and model routes. No prompt, key, price, path or authority can
//! cross this boundary. No action grants a disclosure or raises a budget: a
//! disclosure can only be revoked, and the budget is a read-only remainder.

use std::num::NonZeroU64;

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, AssistantModelChoice, DefinitionRef, MAX_ASSISTANT_MODEL_CHOICES,
    UiaProtocolError,
    persona_editor::{fresh, token},
    submit_wire::valid_request_id,
    submit2::{AssistantTurnPurpose, AssistantTurnRestriction},
};

const MAX_PURPOSES: usize = 11;
const MAX_DISCLOSURES: usize = 16;
const MAX_BUDGET_ROWS: usize = 6;

impl AssistantTurnPurpose {
    /// Reflection and reports start on the host and are never a user choice.
    /// Only the text `/setup <question>` opens a setup question, so a choice of
    /// that purpose alone would do nothing.
    #[must_use]
    pub const fn selectable(self) -> bool {
        !matches!(self, Self::Reflect | Self::Report | Self::Setup)
    }
}

/// An explicit statement of what the route follows.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantChatRoute {
    FollowAssistant {},
    Model { choice: AssistantModelChoice },
}

impl AssistantChatRoute {
    fn valid(&self) -> bool {
        match self {
            Self::FollowAssistant {} => true,
            Self::Model { choice } => choice.validate().is_ok(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkingContext {
    /// The owner has granted none on the host. This is not a switch.
    NotGranted,
    Off,
    On,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantChatDisclosureKind {
    Persona,
    WorkingContext,
    Memory,
}

/// A standing disclosure that the owner approved on the host.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChatDisclosure {
    pub kind: AssistantChatDisclosureKind,
    /// Names exactly this disclosure in a revocation.
    pub reference: ContentDigest,
    pub purposes: Vec<AssistantTurnPurpose>,
    /// None means that the host does not report the route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<AssistantModelChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted_at: Option<Timestamp>,
    /// None means until it is revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// False for a disclosure of an earlier route or definition. The host
    /// does not use it.
    pub current: bool,
}

impl AssistantChatDisclosure {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.purposes.len() <= MAX_PURPOSES
            && self
                .purposes
                .iter()
                .enumerate()
                .all(|(i, purpose)| !self.purposes[..i].contains(purpose))
            && self
                .route
                .as_ref()
                .is_none_or(|choice| choice.validate().is_ok())
            && self.granted_at.is_none_or(|time| time <= checked_at)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantChatBudgetResource {
    Tokens,
    WallSeconds,
    /// In millionths of the currency of the budget.
    Cost,
    WebRequests,
    Wakes,
    Concurrency,
}

/// None in `limit` means no own limit. None in `used` or `reserved` means
/// unknown, which is not zero.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChatBudgetRow {
    pub resource: AssistantChatBudgetResource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<u64>,
    /// Present only if the three other values are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<u64>,
}

impl AssistantChatBudgetRow {
    fn valid(&self) -> bool {
        self.remaining
            .is_none_or(|remaining| match (self.limit, self.used, self.reserved) {
                (Some(limit), Some(used), Some(reserved)) => {
                    remaining == limit.saturating_sub(used.saturating_add(reserved))
                }
                _ => false,
            })
    }
}

/// A read-only view. The owner changes budgets in the policy settings.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChatBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
    /// ISO 4217 code. None means that the currency is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    pub rows: Vec<AssistantChatBudgetRow>,
}

impl AssistantChatBudget {
    fn valid(&self) -> bool {
        self.currency
            .as_deref()
            .is_none_or(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase()))
            && self.rows.len() <= MAX_BUDGET_ROWS
            && self.rows.iter().enumerate().all(|(i, row)| {
                row.valid()
                    && !self.rows[..i]
                        .iter()
                        .any(|other| other.resource == row.resource)
            })
    }
}

const MAX_TOOL_CLASSES: usize = 7;

/// A group of tools that the assistant may use in a conversation. Enabling one replaces no right of a device.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantChatToolClass {
    Status,
    Sessions,
    Web,
    Work,
    Proposals,
    /// The approved files of the hosts of the owner.
    HostFiles,
    /// The fixed commands of the hosts of the owner.
    HostCommands,
}

impl AssistantChatToolClass {
    /// Whether an older client can read the name of this class. Only the
    /// answer to `inspect_all` names another one.
    #[must_use]
    pub const fn in_first_view(self) -> bool {
        !matches!(self, Self::HostFiles | Self::HostCommands)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChatTool {
    pub class: AssistantChatToolClass,
    pub enabled: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantChatSettingsChange {
    DefaultPurpose {
        /// None lets the local rules of the host choose again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purpose: Option<AssistantTurnPurpose>,
    },
    Restriction {
        /// None removes this setting. It lifts no limit of the configuration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restriction: Option<AssistantTurnRestriction>,
    },
    /// Switch an existing grant on or off. This never creates one.
    WorkingContext {
        enabled: bool,
    },
    WorkerRoute {
        route: AssistantChatRoute,
    },
    ReflectionRoute {
        route: AssistantChatRoute,
    },
    RevokeDisclosure {
        reference: ContentDigest,
    },
    /// Enabled until it is withdrawn.
    Tool {
        class: AssistantChatToolClass,
        enabled: bool,
    },
}

impl AssistantChatSettingsChange {
    fn valid(&self) -> bool {
        match self {
            Self::DefaultPurpose { purpose } => {
                purpose.is_none_or(AssistantTurnPurpose::selectable)
            }
            Self::WorkerRoute { route } | Self::ReflectionRoute { route } => route.valid(),
            Self::Restriction { .. }
            | Self::WorkingContext { .. }
            | Self::RevokeDisclosure { .. }
            | Self::Tool { .. } => true,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantChatSettingsAction {
    Inspect {},
    /// Like `inspect`, and also names the tool classes that an older client
    /// cannot read. An older host refuses it.
    InspectAll {},
    Preview {
        expected: u64,
        change: AssistantChatSettingsChange,
    },
    Apply {
        expected: u64,
        change: AssistantChatSettingsChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
}

impl AssistantChatSettingsAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChatSettingsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantChatSettingsAction,
}

impl AssistantChatSettingsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantChatSettingsAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            A::Inspect {} | A::InspectAll {} => true,
            A::Preview { expected, change } => *expected < u64::MAX && change.valid(),
            A::Apply {
                expected,
                change,
                review,
                request_id,
                ..
            } => {
                *expected < u64::MAX
                    && change.valid()
                    && token(review)
                    && valid_request_id(request_id)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantChatSettingsRefusal {
    ChoiceNotOffered,
    NotGranted,
    NotSupported,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantChatSettingsResult {
    View {
        /// None means that the local rules of the host choose.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_purpose: Option<AssistantTurnPurpose>,
        /// None means that the owner set no restriction.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restriction: Option<AssistantTurnRestriction>,
        working_context: AssistantWorkingContext,
        worker: AssistantChatRoute,
        reflection: AssistantChatRoute,
        /// The only models that a route change can name.
        choices: Vec<AssistantModelChoice>,
        disclosures: Vec<AssistantChatDisclosure>,
        /// None means that the host does not report a budget.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<Box<AssistantChatBudget>>,
        /// None means that the host reports no tools, not that all are off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<AssistantChatTool>>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// Disclosures that the change ends, such as those of an old route.
        invalidates: u16,
    },
    Applied {
        revision: u64,
        receipt: ContentDigest,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
    Unchanged {},
    Refused {
        reason: AssistantChatSettingsRefusal,
    },
    Conflict {},
    /// This device may read but not write here.
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChatSettingsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Zero means that the owner never changed these settings.
    pub settings_revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantChatSettingsResult,
}

impl AssistantChatSettingsReply {
    pub fn validate_for(
        &self,
        request: &AssistantChatSettingsRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantChatSettingsAction as A;
        use AssistantChatSettingsResult as R;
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
                inspect @ (A::Inspect {} | A::InspectAll {}),
                R::View {
                    default_purpose,
                    worker,
                    reflection,
                    choices,
                    disclosures,
                    budget,
                    tools,
                    ..
                },
            ) => {
                default_purpose.is_none_or(AssistantTurnPurpose::selectable)
                    && worker.valid()
                    && reflection.valid()
                    && choices.len() <= MAX_ASSISTANT_MODEL_CHOICES
                    && choices.iter().enumerate().all(|(i, choice)| {
                        choice.validate().is_ok() && !choices[..i].contains(choice)
                    })
                    && disclosures.len() <= MAX_DISCLOSURES
                    && disclosures.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && !disclosures[..i]
                                .iter()
                                .any(|other| other.reference == row.reference)
                    })
                    && budget.as_ref().is_none_or(|budget| budget.valid())
                    && tools.as_ref().is_none_or(|tools| {
                        tools.len() <= MAX_TOOL_CLASSES
                            && tools.iter().enumerate().all(|(i, tool)| {
                                (tool.class.in_first_view() || matches!(inspect, A::InspectAll {}))
                                    && !tools[..i].iter().any(|other| other.class == tool.class)
                            })
                    })
            }
            (
                A::Preview { expected, .. },
                R::Review {
                    review,
                    review_until,
                    ..
                },
            ) => {
                self.writable
                    && self.settings_revision == *expected
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
            }
            (
                A::Apply {
                    expected,
                    review_until,
                    ..
                },
                R::Applied {
                    revision, replayed, ..
                },
            ) => {
                self.writable
                    && *revision == expected + 1
                    && self.settings_revision >= *revision
                    && (*replayed
                        || (self.settings_revision == *revision
                            && fresh(self.checked_at, *review_until)))
            }
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Unchanged {}) => {
                *expected == self.settings_revision
            }
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Conflict {}) => {
                *expected != self.settings_revision
            }
            (A::Preview { .. } | A::Apply { .. }, R::Refused { .. } | R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn request(action: Value) -> Value {
        json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "action":action
        })
    }

    fn reply(revision: u64, result: Value) -> Value {
        let mut reply = request(Value::Null);
        if let Some(fields) = reply.as_object_mut() {
            fields.remove("action");
        }
        reply["settings_revision"] = json!(revision);
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["writable"] = json!(true);
        reply["result"] = result;
        reply
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantChatSettingsRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantChatSettingsRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantChatSettingsReply =
            serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn inspect() -> Value {
        request(json!({"kind":"inspect"}))
    }

    fn preview(change: Value) -> Value {
        request(json!({"kind":"preview","expected":0,"change":change}))
    }

    fn apply(expected: u64) -> Value {
        request(json!({
            "kind":"apply","expected":expected,
            "change":{"kind":"restriction","restriction":"no_tools"},
            "review":"cd".repeat(32),"review_until":"2026-01-02T10:01:00Z",
            "request_id":"request-1"
        }))
    }

    fn applied(revision: u64, replayed: bool) -> Value {
        json!({"kind":"applied","revision":revision,"receipt":"ef".repeat(32),
               "replayed":replayed})
    }

    fn choice(model: &str) -> Value {
        json!({"provider":"provider","model":model})
    }

    fn view() -> Value {
        json!({
            "kind":"view","default_purpose":"explain","restriction":"read_only",
            "working_context":"not_granted","worker":{"kind":"model","choice":choice("a")},
            "reflection":{"kind":"follow_assistant"},"choices":[choice("a"), choice("b")],
            "disclosures":[
                {"kind":"persona","reference":"a1".repeat(32),"purposes":["converse"],
                 "route":choice("a"),"granted_at":"2026-01-01T10:00:00Z","current":true}
            ],
            "budget":{"resets_at":"2026-01-03T00:00:00Z","currency":"EUR","rows":[
                {"resource":"tokens","limit":100,"used":30,"reserved":20,"remaining":50},
                {"resource":"cost","limit":5}
            ]}
        })
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        let unset = json!({
            "kind":"view","working_context":"off","worker":{"kind":"follow_assistant"},
            "reflection":{"kind":"follow_assistant"},"choices":[],"disclosures":[]
        });
        for (sent, answer) in [
            (inspect(), reply(3, view())),
            (inspect(), reply(0, unset)),
            (
                preview(
                    json!({"kind":"worker_route","route":{"kind":"model","choice":choice("b")}}),
                ),
                reply(
                    0,
                    json!({"kind":"review","review":"cd".repeat(32),
                           "review_until":"2026-01-02T10:01:00Z","invalidates":1}),
                ),
            ),
            (
                preview(json!({"kind":"revoke_disclosure","reference":"a1".repeat(32)})),
                reply(0, json!({"kind":"protected"})),
            ),
            (apply(0), reply(1, applied(1, false))),
            (
                preview(json!({"kind":"working_context","enabled":true})),
                reply(0, json!({"kind":"refused","reason":"not_granted"})),
            ),
        ] {
            let typed: AssistantChatSettingsRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantChatSettingsReply =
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
    fn a_new_tool_class_is_only_named_to_a_client_that_asks_for_all() -> TestResult {
        let all = || request(json!({"kind":"inspect_all"}));
        let shown = |classes: &[&str]| {
            let mut view = view();
            view["tools"] = classes
                .iter()
                .map(|class| json!({"class":class,"enabled":false}))
                .collect();
            reply(3, view)
        };
        let first = ["status", "sessions", "web", "work", "proposals"];
        let new = ["host_files", "host_commands"];
        for sent in [inspect(), all()] {
            let typed: AssistantChatSettingsRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert!(typed.validate().is_ok() && !typed.action.writes());
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            assert!(accepts(sent.clone(), reply(3, view()))?);
            assert!(accepts(sent, shown(&first))?);
        }
        for class in new {
            assert!(!accepts(inspect(), shown(&[class]))?, "{class}");
            assert!(accepts(all(), shown(&[class]))?, "{class}");
            assert!(!accepts(all(), shown(&[class, class]))?, "{class}");
        }
        let answer = shown(&[&first[..], &new[..]].concat());
        assert!(accepts(all(), answer.clone())?);
        assert!(!accepts(inspect(), answer.clone())?);
        let typed: AssistantChatSettingsReply =
            serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
        assert_eq!(
            serde_json::to_value(&typed).map_err(ctx("encode reply"))?,
            answer
        );
        assert!(!accepts(all(), reply(0, json!({"kind":"unchanged"})))?);
        assert!(valid(preview(
            json!({"kind":"tool","class":"host_files","enabled":true})
        ))?);
        Ok(())
    }

    #[test]
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let mut foreign = reply(3, view());
        foreign["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(inspect(), foreign)?);
        let mut definition = reply(3, view());
        definition["definition"]["id"] = json!("other");
        assert!(!accepts(inspect(), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
        ] {
            let mut other = reply(3, view());
            other[field] = value;
            assert!(!accepts(inspect(), other)?);
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantChatSettingsRequest>(value).is_ok();
        assert!(decoded(inspect()));
        assert!(!decoded(request(json!({"kind":"inspect","key":"x"}))));
        let mut top = inspect();
        top["actor"] = json!("owner");
        assert!(!decoded(top));
        let mut action = apply(0);
        action["action"]["budget"] = json!(1);
        assert!(!decoded(action));
        assert!(!decoded(preview(json!({
            "kind":"worker_route","route":{"kind":"follow_assistant","endpoint":"x"}
        }))));
    }

    #[test]
    fn an_apply_needs_an_exact_review_and_request_id() -> TestResult {
        assert!(valid(apply(0))?);
        assert!(!valid(apply(u64::MAX))?);
        for (field, value) in [
            ("review", json!("CD".repeat(32))),
            ("request_id", json!("a b")),
        ] {
            let mut wrong = apply(0);
            wrong["action"][field] = value;
            assert!(!valid(wrong)?);
        }
        let mut missing = apply(0);
        if let Some(action) = missing["action"].as_object_mut() {
            action.remove("request_id");
        }
        assert!(serde_json::from_value::<AssistantChatSettingsRequest>(missing).is_err());
        Ok(())
    }

    #[test]
    fn a_result_is_new_and_fresh_or_an_explicit_replay() -> TestResult {
        assert!(!accepts(apply(0), reply(2, applied(2, false)))?);
        assert!(!accepts(apply(0), reply(2, applied(1, false)))?);
        let mut stale = apply(0);
        stale["action"]["review_until"] = json!("2026-01-02T10:00:00Z");
        assert!(!accepts(stale.clone(), reply(1, applied(1, false)))?);
        assert!(accepts(stale, reply(2, applied(1, true)))?);
        assert!(accepts(apply(0), reply(1, json!({"kind":"conflict"})))?);
        assert!(!accepts(apply(0), reply(0, json!({"kind":"conflict"})))?);
        assert!(accepts(apply(0), reply(0, json!({"kind":"unchanged"})))?);
        assert!(!accepts(inspect(), reply(0, json!({"kind":"unchanged"})))?);
        Ok(())
    }

    #[test]
    fn only_a_selectable_purpose_and_a_valid_route_can_be_set() -> TestResult {
        let purpose = |value: &str| preview(json!({"kind":"default_purpose","purpose":value}));
        for value in ["converse", "research", "execute", "follow_up"] {
            assert!(valid(purpose(value))?, "{value}");
        }
        for value in ["reflect", "report", "setup"] {
            assert!(!valid(purpose(value))?, "{value}");
            let mut wrong = view();
            wrong["default_purpose"] = json!(value);
            assert!(!accepts(inspect(), reply(3, wrong))?, "{value}");
        }
        assert!(valid(preview(json!({"kind":"default_purpose"})))?);
        assert!(valid(preview(json!({"kind":"restriction"})))?);
        assert!(!valid(preview(json!({
            "kind":"reflection_route","route":{"kind":"model","choice":choice("")}
        })))?);
        Ok(())
    }

    #[test]
    fn an_unknown_use_never_becomes_a_remainder() -> TestResult {
        let row = |row: Value| {
            let mut view = view();
            view["budget"]["rows"] = json!([row]);
            reply(3, view)
        };
        for known in [
            json!({"resource":"tokens"}),
            json!({"resource":"tokens","limit":5}),
            json!({"resource":"tokens","limit":5,"used":0,"reserved":0}),
            json!({"resource":"tokens","limit":5,"used":9,"reserved":0,"remaining":0}),
        ] {
            assert!(accepts(inspect(), row(known))?);
        }
        for wrong in [
            json!({"resource":"tokens","limit":5,"remaining":5}),
            json!({"resource":"tokens","limit":5,"used":1,"remaining":4}),
            json!({"resource":"tokens","used":1,"reserved":0,"remaining":4}),
            json!({"resource":"tokens","limit":5,"used":1,"reserved":0,"remaining":5}),
        ] {
            assert!(!accepts(inspect(), row(wrong))?);
        }
        let mut currency = view();
        currency["budget"]["currency"] = json!("eur");
        assert!(!accepts(inspect(), reply(3, currency))?);
        Ok(())
    }

    #[test]
    fn view_lists_are_bounded_and_unique() -> TestResult {
        let models: Vec<Value> = (0..=MAX_ASSISTANT_MODEL_CHOICES)
            .map(|i| choice(&format!("m{i}")))
            .collect();
        let mut many = view();
        many["choices"] = json!(models[..MAX_ASSISTANT_MODEL_CHOICES]);
        assert!(accepts(inspect(), reply(3, many.clone()))?);
        many["choices"] = json!(models);
        assert!(!accepts(inspect(), reply(3, many))?);
        let mut same = view();
        same["choices"] = json!([choice("a"), choice("a")]);
        assert!(!accepts(inspect(), reply(3, same))?);
        let mut disclosures = view();
        let row = disclosures["disclosures"][0].clone();
        disclosures["disclosures"] = json!([row, row]);
        assert!(!accepts(inspect(), reply(3, disclosures))?);
        let mut budget = view();
        let row = budget["budget"]["rows"][0].clone();
        budget["budget"]["rows"] = json!([row, row]);
        assert!(!accepts(inspect(), reply(3, budget))?);
        Ok(())
    }
}
