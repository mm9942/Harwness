//! Background policy, budgets and retention of one assistant. It can only
//! narrow what grants and enrollments already allow. No credential, route or
//! permission enters here, and an unreadable policy stops background work.

use std::num::NonZeroU64;

use harw_types::SessionId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    notices::{AssistantNoticeKind, body, lower_hex, reviewable, token, unique, zone},
    scope_id,
    workbench::text_valid,
};
use crate::session_wire::{StepUpChallenge, StepUpConfirmParams};

const MAX_TOPICS: usize = 32;
const MAX_TOPIC_BYTES: usize = 64;
const MAX_SOURCES: usize = 32;
const MAX_HOST_BYTES: usize = 253;
const MAX_PROJECTS: usize = 16;
const MAX_SESSIONS: usize = 32;
const MAX_RETENTION_DAYS: u16 = 3650;

fn stepup_id(value: &str) -> bool {
    value.len() == 32 && lower_hex(value)
}

/// The shape of a step-up challenge. Client and host each verify that its
/// hash commits to the displayed text. This check does not.
pub(super) fn challenge(
    value: &StepUpChallenge,
    checked_at: Timestamp,
    expires_at: Timestamp,
) -> bool {
    let line = |text: &str, max| !text.trim().is_empty() && text_valid(text, max, false);
    stepup_id(&value.stepup_id)
        && token(&value.nonce)
        && token(&value.hash)
        && line(&value.action, 64)
        && line(&value.target, 256)
        && body(&value.text, 4096)
        && checked_at < value.expires_at
        && value.expires_at <= expires_at
}

/// The shape of an answer, never evidence that it was confirmed.
pub(super) fn confirmation(value: &StepUpConfirmParams) -> bool {
    stepup_id(&value.stepup_id) && token(&value.hash)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantBackgroundMode {
    Off,
    Observe,
    ApprovedWork,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantResearchMode {
    SuggestOnly,
    Authorized,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantBudgetResource {
    ModelCalls,
    Tokens,
    CostMicroUsd,
    WallSeconds,
    WebRequests,
    Wakes,
    Concurrent,
}

/// Where an effective limit or mode comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPolicyLimitSource {
    Policy,
    BuiltIn,
    Grant,
    OwnerPool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPolicyStatus {
    /// Never set, so the behaviour of an existing installation continues.
    Default,
    Stored,
    /// Damaged or missing data. No background work starts.
    Unreadable,
}

/// Daily limits, and one for concurrent work. None sets no own limit, while
/// built-in ceilings still apply. Zero allows nothing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micro_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_requests: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wakes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrent: Option<u16>,
}

/// None keeps the records until they are deleted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyRetention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_days: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research_days: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_days: Option<u16>,
}

impl AssistantPolicyRetention {
    fn valid(&self) -> bool {
        [self.memory_days, self.research_days, self.notice_days]
            .into_iter()
            .flatten()
            .all(|days| (1..=MAX_RETENTION_DAYS).contains(&days))
    }
}

/// For each list, None adds no restriction and an empty list allows nothing.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicySettings {
    pub background: AssistantBackgroundMode,
    pub memory_capture: bool,
    pub research: AssistantResearchMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<String>>,
    /// Exact lowercase host names, without wildcards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<SessionId>>,
    pub budget: AssistantPolicyBudget,
    pub retention: AssistantPolicyRetention,
    /// These notices stay in the inbox, only without an alert. Mandatory
    /// security alerts are not affected.
    #[serde(default)]
    pub quiet_notices: Vec<AssistantNoticeKind>,
}

impl AssistantPolicySettings {
    /// The same bounds as on the wire, for a host which stores the settings.
    ///
    /// # Errors
    /// Refuses a list, name or retention outside its bounds.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.valid()
            .then_some(())
            .ok_or(UiaProtocolError::Capabilities)
    }

    fn valid(&self) -> bool {
        listed(self.topics.as_deref(), MAX_TOPICS, |topic| {
            !topic.is_empty() && topic.trim() == topic && text_valid(topic, MAX_TOPIC_BYTES, false)
        }) && listed(self.sources.as_deref(), MAX_SOURCES, |name| host(name))
            && listed(self.projects.as_deref(), MAX_PROJECTS, |id| scope_id(id))
            && listed(self.sessions.as_deref(), MAX_SESSIONS, |id| {
                scope_id(id.as_str())
            })
            && self.retention.valid()
            && unique(&self.quiet_notices)
    }
}

fn listed<T: PartialEq>(rows: Option<&[T]>, max: usize, valid: impl Fn(&T) -> bool) -> bool {
    rows.is_none_or(|rows| rows.len() <= max && unique(rows) && rows.iter().all(valid))
}

fn host(name: &str) -> bool {
    (1..=MAX_HOST_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && !name.starts_with(['.', '-'])
        && !name.ends_with(['.', '-'])
        && !name.contains("..")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyUsage {
    pub resource: AssistantBudgetResource,
    /// None means no limit applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_source: Option<AssistantPolicyLimitSource>,
    /// None means unknown, for example an unknown price, and is never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<u64>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyView {
    pub status: AssistantPolicyStatus,
    pub paused: bool,
    /// The separate pause of new work. It is only shown here and changes
    /// through the lifecycle request. None means it was not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_paused: Option<bool>,
    /// None for exactly an unreadable policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<AssistantPolicySettings>,
    /// The effective mode after grants and ceilings.
    pub background: AssistantBackgroundMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_source: Option<AssistantPolicyLimitSource>,
    pub usage: Vec<AssistantPolicyUsage>,
    /// The zone whose local day the daily limits follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
}

impl AssistantPolicyView {
    fn valid(&self, revision: Option<u64>, checked_at: Timestamp) -> bool {
        let status = match (self.status, revision, &self.settings) {
            (AssistantPolicyStatus::Unreadable, None, None) => {
                self.background == AssistantBackgroundMode::Off
            }
            (AssistantPolicyStatus::Default, Some(0), Some(settings)) => {
                !self.paused && settings.valid()
            }
            (AssistantPolicyStatus::Stored, Some(1..), Some(settings)) => settings.valid(),
            _ => false,
        };
        status
            && self.usage.iter().enumerate().all(|(index, row)| {
                row.limit_source.is_some() == row.limit.is_some()
                    && !self.usage[..index]
                        .iter()
                        .any(|other| other.resource == row.resource)
            })
            && self.time_zone.as_deref().is_none_or(zone)
            && self.resets_at.is_none_or(|time| time > checked_at)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPolicyChange {
    Replace {
        settings: Box<AssistantPolicySettings>,
    },
    Resume,
}

impl AssistantPolicyChange {
    fn valid(&self) -> bool {
        match self {
            Self::Replace { settings } => settings.valid(),
            Self::Resume => true,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPolicyAction {
    Inspect,
    /// Pauses all background work. Idempotent and without an expected
    /// revision, because stopping must not fail on a stale view.
    Pause,
    Preview {
        expected: u64,
        change: AssistantPolicyChange,
    },
    Apply {
        expected: u64,
        change: AssistantPolicyChange,
        review: String,
        review_until: Timestamp,
        /// The answer to the challenge of a review that relaxes a limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_up: Option<StepUpConfirmParams>,
    },
}

impl AssistantPolicyAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Pause | Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtain the local owner's sharing revision on the first view, then bind
    /// it to every further action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantPolicyAction,
}

impl AssistantPolicyRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantPolicyAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let shared = self.sharing_revision.is_some();
        let valid = match &self.action {
            Inspect => true,
            Pause => shared,
            Preview { expected, change } => shared && *expected < u64::MAX && change.valid(),
            Apply {
                expected,
                change,
                review,
                step_up,
                ..
            } => {
                shared
                    && *expected < u64::MAX
                    && change.valid()
                    && token(review)
                    && step_up.as_ref().is_none_or(confirmation)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// What the next maintenance run deletes. None means not counted.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyDeletion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memories: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notices: Option<u32>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPolicyResult {
    View {
        view: Box<AssistantPolicyView>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// The change allows more than the stored policy and needs a step-up.
        relaxes: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_up: Option<Box<StepUpChallenge>>,
        /// None means the retention does not shorten.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deletes: Option<AssistantPolicyDeletion>,
    },
    Applied {
        revision: u64,
    },
    /// The assistant was already paused.
    Unchanged,
    Conflict,
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    /// None means the stored policy is unreadable. Zero means never set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<u64>,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantPolicyResult,
}

impl AssistantPolicyReply {
    pub fn validate_for(&self, request: &AssistantPolicyRequest) -> Result<(), UiaProtocolError> {
        use AssistantPolicyAction as A;
        use AssistantPolicyResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let current = |until| reviewable(until, self.checked_at, self.expires_at);
        let applied =
            |revision: u64| self.writable && revision > 0 && self.policy_revision == Some(revision);
        let valid = match (&request.action, &self.result) {
            (A::Inspect, R::View { view }) => view.valid(self.policy_revision, self.checked_at),
            (
                A::Preview { expected, change },
                R::Review {
                    review,
                    review_until,
                    relaxes,
                    step_up,
                    ..
                },
            ) => {
                self.writable
                    && self.policy_revision == Some(*expected)
                    && token(review)
                    && current(*review_until)
                    && (*relaxes || !matches!(change, AssistantPolicyChange::Resume))
                    && match step_up {
                        Some(value) => challenge(value, self.checked_at, self.expires_at),
                        None => !*relaxes,
                    }
            }
            (A::Pause, R::Applied { revision }) => applied(*revision),
            (
                A::Apply {
                    expected,
                    review_until,
                    ..
                },
                R::Applied { revision },
            ) => applied(*revision) && *revision == expected + 1 && current(*review_until),
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Conflict) => {
                self.policy_revision != Some(*expected)
            }
            (A::Pause, R::Unchanged)
            | (A::Pause | A::Preview { .. } | A::Apply { .. }, R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{
        TestResult, at, bindings, fits, request, round, strict, wide,
    };
    use serde_json::{Value, json};

    fn select(action: AssistantPolicyAction) -> TestResult<AssistantPolicyRequest> {
        Ok(serde_json::from_value(request(Some(7), &action))?)
    }

    fn settings() -> AssistantPolicySettings {
        AssistantPolicySettings {
            background: AssistantBackgroundMode::Observe,
            memory_capture: true,
            research: AssistantResearchMode::SuggestOnly,
            topics: Some(vec!["Garden".into()]),
            sources: Some(vec!["docs.example.org".into()]),
            projects: None,
            sessions: Some(Vec::new()),
            budget: AssistantPolicyBudget {
                tokens: Some(0),
                ..Default::default()
            },
            retention: AssistantPolicyRetention::default(),
            quiet_notices: vec![AssistantNoticeKind::Research],
        }
    }

    fn view() -> TestResult<AssistantPolicyView> {
        Ok(AssistantPolicyView {
            status: AssistantPolicyStatus::Stored,
            paused: false,
            work_paused: Some(false),
            settings: Some(settings()),
            background: AssistantBackgroundMode::Observe,
            background_source: Some(AssistantPolicyLimitSource::Policy),
            usage: vec![AssistantPolicyUsage {
                resource: AssistantBudgetResource::CostMicroUsd,
                limit: Some(500),
                limit_source: Some(AssistantPolicyLimitSource::Policy),
                used: None,
                reserved: Some(0),
            }],
            time_zone: Some("Europe/Berlin".into()),
            resets_at: Some(at(500)?),
        })
    }

    fn stepup() -> TestResult<StepUpChallenge> {
        Ok(StepUpChallenge {
            stepup_id: "ab".repeat(16),
            action: "assistant.policy".into(),
            target: "one".into(),
            text: "Allow 20 web requests a day".into(),
            nonce: "cd".repeat(32),
            hash: "ef".repeat(32),
            expires_at: at(180)?,
        })
    }

    fn reply(
        request: &AssistantPolicyRequest,
        policy_revision: Option<u64>,
        result: AssistantPolicyResult,
    ) -> TestResult<AssistantPolicyReply> {
        Ok(AssistantPolicyReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            policy_revision,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            writable: true,
            result,
        })
    }

    fn view_valid(revision: Option<u64>, view: AssistantPolicyView) -> TestResult<bool> {
        let request = select(AssistantPolicyAction::Inspect)?;
        let result = AssistantPolicyResult::View {
            view: Box::new(view),
        };
        let answer = reply(&request, revision, result)?;
        Ok(answer.validate_for(&request).is_ok())
    }

    #[test]
    fn a_view_keeps_unknown_unset_and_zero_apart() -> TestResult {
        let request = select(AssistantPolicyAction::Inspect)?;
        let answer = reply(
            &request,
            Some(3),
            AssistantPolicyResult::View {
                view: Box::new(view()?),
            },
        )?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &[""])?;
        strict(
            &answer,
            &[
                "",
                "/result",
                "/result/view",
                "/result/view/settings",
                "/result/view/settings/budget",
                "/result/view/settings/retention",
                "/result/view/usage/0",
            ],
        )?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantPolicyReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;
        let wire = json!(answer);
        let budget = &wire["result"]["view"]["settings"]["budget"];
        assert_eq!(budget["tokens"], json!(0));
        assert!(budget.get("wakes").is_none());
        assert!(wire["result"]["view"]["usage"][0].get("used").is_none());

        let mut unset = view()?;
        unset.status = AssistantPolicyStatus::Default;
        assert!(view_valid(Some(0), unset.clone())?);
        assert!(!view_valid(Some(1), unset.clone())?);
        assert!(!view_valid(None, unset.clone())?);
        unset.paused = true;
        assert!(!view_valid(Some(0), unset)?);

        let mut damaged = view()?;
        damaged.status = AssistantPolicyStatus::Unreadable;
        damaged.background = AssistantBackgroundMode::Off;
        assert!(!view_valid(None, damaged.clone())?);
        damaged.settings = None;
        assert!(view_valid(None, damaged.clone())?);
        assert!(!view_valid(Some(3), damaged.clone())?);
        damaged.background = AssistantBackgroundMode::Observe;
        assert!(!view_valid(None, damaged)?);

        let mut unsourced = view()?;
        unsourced.usage[0].limit_source = None;
        assert!(!view_valid(Some(3), unsourced)?);
        let mut twice = view()?;
        twice.usage.push(twice.usage[0]);
        assert!(!view_valid(Some(3), twice)?);
        Ok(())
    }

    #[test]
    fn relaxing_needs_a_step_up_but_pausing_does_not() -> TestResult {
        let replace = || AssistantPolicyChange::Replace {
            settings: Box::new(settings()),
        };
        let preview = |change| {
            select(AssistantPolicyAction::Preview {
                expected: 0,
                change,
            })
        };
        let step = || -> TestResult<Option<Box<StepUpChallenge>>> { Ok(Some(Box::new(stepup()?))) };
        for (change, relaxes, step_up, valid) in [
            (replace(), true, step()?, true),
            (replace(), true, None, false),
            (replace(), false, None, true),
            (AssistantPolicyChange::Resume, false, None, false),
            (AssistantPolicyChange::Resume, true, step()?, true),
        ] {
            let request = preview(change)?;
            let result = AssistantPolicyResult::Review {
                review: "cd".repeat(32),
                review_until: at(150)?,
                relaxes,
                step_up,
                deletes: Some(AssistantPolicyDeletion {
                    memories: Some(0),
                    research: None,
                    notices: None,
                }),
            };
            let answer = reply(&request, Some(0), result.clone())?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
            round(&answer)?;
            let changed = reply(&request, Some(1), result)?;
            assert!(changed.validate_for(&request).is_err());
        }
        let mut late = stepup()?;
        late.expires_at = at(1001)?;
        assert!(!challenge(&late, at(100)?, at(1000)?));

        let apply = select(AssistantPolicyAction::Apply {
            expected: 0,
            change: replace(),
            review: "cd".repeat(32),
            review_until: at(150)?,
            step_up: Some(StepUpConfirmParams {
                stepup_id: "ab".repeat(16),
                hash: "ef".repeat(32),
            }),
        })?;
        strict(
            &apply,
            &[
                "/action",
                "/action/change",
                "/action/change/settings",
                "/action/step_up",
            ],
        )?;
        let pause = select(AssistantPolicyAction::Pause)?;
        assert!(apply.action.writes() && pause.action.writes());
        let applied = |revision| AssistantPolicyResult::Applied { revision };
        reply(&apply, Some(1), applied(1))?.validate_for(&apply)?;
        assert!(
            reply(&apply, Some(2), applied(2))?
                .validate_for(&apply)
                .is_err()
        );
        reply(&pause, Some(9), applied(9))?.validate_for(&pause)?;
        assert!(
            reply(&pause, Some(0), applied(0))?
                .validate_for(&pause)
                .is_err()
        );
        reply(&pause, Some(9), AssistantPolicyResult::Unchanged)?.validate_for(&pause)?;
        let foreign = reply(&apply, Some(1), AssistantPolicyResult::Unchanged)?;
        assert!(foreign.validate_for(&apply).is_err());
        let shown = AssistantPolicyResult::View {
            view: Box::new(view()?),
        };
        let inspect = select(AssistantPolicyAction::Inspect)?;
        reply(&inspect, Some(3), shown.clone())?.validate_for(&inspect)?;
        let foreign = reply(&pause, Some(3), shown)?;
        assert!(foreign.validate_for(&pause).is_err());
        for (revision, valid) in [(None, true), (Some(1), true), (Some(0), false)] {
            let answer = reply(&apply, revision, AssistantPolicyResult::Conflict)?;
            assert_eq!(answer.validate_for(&apply).is_ok(), valid);
        }
        let mut unbound = pause;
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        Ok(())
    }

    #[test]
    fn sources_are_exact_hosts_and_retention_is_bounded() {
        assert!(settings().valid());
        for name in [
            "*.example.org",
            "Example.org",
            "example.org/path",
            ".example.org",
            "example.org.",
            "a..b",
            "-a.org",
            "",
        ] {
            let mut wrong = settings();
            wrong.sources = Some(vec![name.into()]);
            assert!(!wrong.valid(), "{name}");
        }
        for (days, valid) in [(0, false), (1, true), (3650, true), (3651, false)] {
            let mut changed = settings();
            changed.retention.memory_days = Some(days);
            assert_eq!(changed.valid(), valid);
        }
        let mut twice = settings();
        twice.topics = Some(vec!["Garden".into(), "Garden".into()]);
        assert!(!twice.valid());
    }

    #[test]
    fn full_escaped_settings_fit_one_message() -> TestResult {
        use AssistantBudgetResource::*;
        use AssistantNoticeKind::*;
        let quoted = |index: usize, bytes: usize| format!("{}{index:0>2}", "\"".repeat(bytes - 2));
        let full = AssistantPolicySettings {
            background: AssistantBackgroundMode::ApprovedWork,
            memory_capture: false,
            research: AssistantResearchMode::SuggestOnly,
            topics: Some(
                (0..MAX_TOPICS)
                    .map(|i| quoted(i, MAX_TOPIC_BYTES))
                    .collect(),
            ),
            sources: Some(
                (0..MAX_SOURCES)
                    .map(|i| format!("{}{i:0>2}", "a".repeat(MAX_HOST_BYTES - 2)))
                    .collect(),
            ),
            projects: Some((0..MAX_PROJECTS).map(|i| quoted(i, 192)).collect()),
            sessions: Some(
                (0..MAX_SESSIONS)
                    .map(|i| SessionId::from_str(quoted(i, 192)))
                    .collect(),
            ),
            budget: AssistantPolicyBudget {
                model_calls: Some(u32::MAX),
                tokens: Some(u64::MAX),
                cost_micro_usd: Some(u64::MAX),
                wall_seconds: Some(u64::MAX),
                web_requests: Some(u32::MAX),
                wakes: Some(u32::MAX),
                concurrent: Some(u16::MAX),
            },
            retention: AssistantPolicyRetention {
                memory_days: Some(MAX_RETENTION_DAYS),
                research_days: Some(MAX_RETENTION_DAYS),
                notice_days: Some(MAX_RETENTION_DAYS),
            },
            quiet_notices: vec![
                Reminder, Research, Outreach, Watch, Briefing, Proposal, Work, Approval, Security,
            ],
        };
        let apply: AssistantPolicyRequest = serde_json::from_value(wide(request(
            Some(7),
            &AssistantPolicyAction::Apply {
                expected: u64::MAX - 1,
                change: AssistantPolicyChange::Replace {
                    settings: Box::new(full.clone()),
                },
                review: "cd".repeat(32),
                review_until: at(150)?,
                step_up: Some(StepUpConfirmParams {
                    stepup_id: "ab".repeat(16),
                    hash: "ef".repeat(32),
                }),
            },
        )))?;
        apply.validate()?;
        fits(&apply)?;

        let inspect: AssistantPolicyRequest =
            serde_json::from_value(wide(request(Some(7), &AssistantPolicyAction::Inspect)))?;
        let mut shown = view()?;
        shown.settings = Some(full);
        shown.background = AssistantBackgroundMode::ApprovedWork;
        shown.usage = [
            ModelCalls,
            Tokens,
            CostMicroUsd,
            WallSeconds,
            WebRequests,
            Wakes,
            Concurrent,
        ]
        .map(|resource| AssistantPolicyUsage {
            resource,
            limit: Some(u64::MAX),
            limit_source: Some(AssistantPolicyLimitSource::OwnerPool),
            used: Some(u64::MAX),
            reserved: Some(u64::MAX),
        })
        .to_vec();
        shown.time_zone = Some("z".repeat(96));
        let answer = reply(
            &inspect,
            Some(u64::MAX),
            AssistantPolicyResult::View {
                view: Box::new(shown),
            },
        )?;
        answer.validate_for(&inspect)?;
        fits(&answer)
    }
}
