//! Owner-reviewed terms under which one named assistant accompanies security
//! findings. No finding content, evidence, host path, credential, actor,
//! owner or tenant can enter a request, and it always concerns the selected
//! instance. Mandatory High and Critical alerts and the human tickets are
//! independent of every field here. Answering tickets, enforcement and
//! signing stay human actions that no duty can name.

use std::num::NonZeroU64;

use harw_types::ImpactSeverity;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceId, AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    automation::zone,
    is_safe_display_name,
    notebook2::{distinct, fresh, token},
    safe_text,
};

/// Earlier limit of an assignment. It no longer limits anything and is removed
/// together with its export.
pub const ASSISTANT_DEFENSE_HOURS: i64 = 24;
pub const ASSISTANT_DEFENSE_ASSIGNMENTS: usize = 16;
pub const ASSISTANT_DEFENSE_SCOPE_ROWS: usize = 16;
const CHOICE_RULES: usize = 64;
const CHOICE_ROWS: usize = 32;
const CHOICE_PROCESSORS: usize = 8;
const DAY_SECS: u32 = 86_400;
const DAY_MINUTES: u16 = 24 * 60;

/// Finding rule, class or source name, as in the signed findings export.
fn rule(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn rules_valid(rows: &[String], max: usize) -> bool {
    rows.len() <= max && rows.iter().all(|row| rule(row)) && distinct(rows)
}

/// Separately granted assistance. Observation needs no duty.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseDuty {
    Orient,
    Recommend,
    Analyze,
    Recover,
    Learn,
    Notify,
    Correlate,
    Diagnose,
    ChatEvidence,
    Custody,
}

/// Actions that always need a human outside of this assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantHumanAction {
    AnswerTickets,
    Enforce,
    Sign,
}

impl AssistantHumanAction {
    pub const ALL: [Self; 3] = [Self::AnswerTickets, Self::Enforce, Self::Sign];
}

/// Classes and sources are names offered by the host. They have no meaning
/// beyond the findings the host already shows to this owner.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    /// An empty list does not narrow the sources of the rules and classes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

impl AssistantDefenseScope {
    /// Bounded, distinct names and at least one rule or class.
    #[must_use]
    pub fn valid(&self) -> bool {
        (!self.rules.is_empty() || !self.classes.is_empty())
            && [&self.rules, &self.classes, &self.sources]
                .into_iter()
                .all(|rows| rules_valid(rows, ASSISTANT_DEFENSE_SCOPE_ROWS))
    }
}

/// Local minutes after midnight. The window may span midnight.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantQuietHours {
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
}

/// Only limits optional messages of the assistant, never a mandatory alert.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseContact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet: Option<AssistantQuietHours>,
    pub min_interval_secs: u32,
    pub severity_floor: ImpactSeverity,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefensePolicy {
    pub cadence_secs: u32,
    pub max_runs: u16,
    /// Zero permits no model call at all.
    pub max_tokens: u32,
    pub concurrency: u8,
    pub contact: AssistantDefenseContact,
    /// None keeps the retention of the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_secs: Option<u32>,
}

impl AssistantDefensePolicy {
    /// Every limit lies within the range the host accepts.
    #[must_use]
    pub fn valid(&self) -> bool {
        (60..=DAY_SECS).contains(&self.cadence_secs)
            && (1..=288).contains(&self.max_runs)
            && (1..=4).contains(&self.concurrency)
            && self.contact.min_interval_secs <= DAY_SECS
            && self.contact.quiet.as_ref().is_none_or(|quiet| {
                zone(&quiet.time_zone)
                    && quiet.from_minute < DAY_MINUTES
                    && quiet.until_minute < DAY_MINUTES
                    && quiet.from_minute != quiet.until_minute
            })
    }
}

/// An approved model route and the place where the redacted summary goes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseProcessor {
    pub route: String,
    pub model: String,
    pub destination: String,
    pub revision: NonZeroU64,
}

impl AssistantDefenseProcessor {
    /// Bounded texts that are safe to display. Approves no route.
    #[must_use]
    pub fn valid(&self) -> bool {
        [&self.route, &self.model, &self.destination]
            .into_iter()
            .all(|text| safe_text(text, 256))
    }
}

/// A processor is usable only with a token budget.
fn terms_valid(
    scope: &AssistantDefenseScope,
    policy: Option<&AssistantDefensePolicy>,
    processor: Option<&AssistantDefenseProcessor>,
) -> bool {
    scope.valid()
        && policy.is_none_or(AssistantDefensePolicy::valid)
        && processor.is_none_or(|processor| {
            processor.valid() && policy.is_some_and(|policy| policy.max_tokens > 0)
        })
}

/// Effective duties of an assignment. An empty list is pure observation.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseGrant {
    pub revision: NonZeroU64,
    pub duties: Vec<AssistantDefenseDuty>,
    /// `Timestamp::MAX` means until revoked.
    pub expires_at: Timestamp,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseAssignment {
    pub id: String,
    pub revision: NonZeroU64,
    pub scope: AssistantDefenseScope,
    /// None for an older assignment of a single rule without stored limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<AssistantDefensePolicy>,
    /// None is local handling without any model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor: Option<AssistantDefenseProcessor>,
    /// `Timestamp::MAX` means until revoked.
    pub expires_at: Timestamp,
    /// None gives the assistant no right on these findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<AssistantDefenseGrant>,
}

impl AssistantDefenseAssignment {
    fn valid(&self) -> bool {
        token(&self.id)
            && terms_valid(&self.scope, self.policy.as_ref(), self.processor.as_ref())
            && self.grant.as_ref().is_none_or(|grant| {
                distinct(&grant.duties) && grant.expires_at <= self.expires_at
            })
    }

    /// An ended grant is not effective and must not be shown as one.
    fn effective(&self, checked_at: Timestamp) -> bool {
        self.grant
            .as_ref()
            .is_none_or(|grant| grant.expires_at > checked_at)
    }
}

/// Values the owner may select. Offering one approves nothing.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseChoices {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Empty if only local handling is available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processors: Vec<AssistantDefenseProcessor>,
}

impl AssistantDefenseChoices {
    fn valid(&self) -> bool {
        rules_valid(&self.rules, CHOICE_RULES)
            && rules_valid(&self.classes, CHOICE_ROWS)
            && rules_valid(&self.sources, CHOICE_ROWS)
            && self.processors.len() <= CHOICE_PROCESSORS
            && self
                .processors
                .iter()
                .all(AssistantDefenseProcessor::valid)
            && distinct(&self.processors)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseView {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<AssistantDefenseAssignment>,
    pub choices: AssistantDefenseChoices,
    /// Always exactly [`AssistantHumanAction::ALL`], so that no client can
    /// present a shortened list.
    pub human_only: Vec<AssistantHumanAction>,
}

impl AssistantDefenseView {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.assignments.len() <= ASSISTANT_DEFENSE_ASSIGNMENTS
            && self.assignments.iter().enumerate().all(|(index, row)| {
                row.valid()
                    && row.effective(checked_at)
                    && !self.assignments[..index]
                        .iter()
                        .any(|other| other.id == row.id)
            })
            && self.choices.valid()
            && self.human_only == AssistantHumanAction::ALL
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseChange {
    /// Create or replace the terms. Earlier duties always end with it.
    Assign {
        /// None exactly for a new assignment with `expected` zero.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        expected: u64,
        scope: AssistantDefenseScope,
        policy: AssistantDefensePolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        processor: Option<AssistantDefenseProcessor>,
        /// Always stated. `Timestamp::MAX` means until revoked.
        expires_at: Timestamp,
    },
    /// Replaces all duties of the exact assignment revision.
    Grant {
        id: String,
        expected: u64,
        duties: Vec<AssistantDefenseDuty>,
        /// Always stated and never after the end of the assignment.
        /// `Timestamp::MAX` means until revoked.
        expires_at: Timestamp,
    },
    Revoke {
        id: String,
        expected: u64,
    },
    Unassign {
        id: String,
        expected: u64,
    },
}

impl AssistantDefenseChange {
    fn valid(&self) -> bool {
        let current = |expected: &u64| (1..u64::MAX).contains(expected);
        match self {
            Self::Assign {
                id,
                expected,
                scope,
                policy,
                processor,
                ..
            } => {
                id.is_none() == (*expected == 0)
                    && *expected != u64::MAX
                    && id.as_deref().is_none_or(token)
                    && terms_valid(scope, Some(policy), processor.as_ref())
            }
            Self::Grant {
                id,
                expected,
                duties,
                ..
            } => token(id) && current(expected) && distinct(duties),
            Self::Revoke { id, expected } | Self::Unassign { id, expected } => {
                token(id) && current(expected)
            }
        }
    }

    fn ends_at(&self) -> Option<Timestamp> {
        match self {
            Self::Assign { expires_at, .. } | Self::Grant { expires_at, .. } => Some(*expires_at),
            Self::Revoke { .. } | Self::Unassign { .. } => None,
        }
    }

    fn applied(&self, row: Option<&AssistantDefenseAssignment>) -> bool {
        match (self, row) {
            (
                Self::Assign {
                    id,
                    expected,
                    scope,
                    policy,
                    processor,
                    expires_at,
                },
                Some(row),
            ) => {
                id.as_ref().is_none_or(|id| *id == row.id)
                    && row.revision.get() > *expected
                    && row.scope == *scope
                    && row.policy.as_ref() == Some(policy)
                    && row.processor == *processor
                    && row.expires_at == *expires_at
                    && row.grant.is_none()
            }
            (
                Self::Grant {
                    id,
                    expected,
                    duties,
                    expires_at,
                },
                Some(row),
            ) => {
                row.id == *id
                    && row.revision.get() > *expected
                    && row.grant.as_ref().is_some_and(|grant| {
                        grant.expires_at == *expires_at
                            && grant.duties.len() == duties.len()
                            && duties.iter().all(|duty| grant.duties.contains(duty))
                    })
            }
            (Self::Revoke { id, expected }, Some(row)) => {
                row.id == *id && row.revision.get() > *expected && row.grant.is_none()
            }
            (Self::Unassign { .. }, None) => true,
            _ => false,
        }
    }
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseAction {
    Inspect {},
    Preview {
        change: AssistantDefenseChange,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantDefenseChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantDefenseAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained by an Inspect, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantDefenseAction,
}

impl AssistantDefenseRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantDefenseAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = match &self.action {
            A::Inspect {} => true,
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseResult {
    View {
        view: Box<AssistantDefenseView>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        /// The stored assignment. None exactly after `Unassign`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assignment: Option<Box<AssistantDefenseAssignment>>,
        replay: bool,
    },
    /// Another assistant of this owner already covers part of the scope.
    Overlap {
        instance: AssistantInstanceId,
        display_name: String,
    },
    Conflict {},
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of this reply, at most one review window after the check.
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantDefenseResult,
}

impl AssistantDefenseReply {
    pub fn validate_for(&self, request: &AssistantDefenseRequest) -> Result<(), UiaProtocolError> {
        use AssistantDefenseAction as A;
        use AssistantDefenseResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || !fresh(self.expires_at, self.checked_at)
            || (matches!(request.action, A::Preview { .. } | A::Apply { .. }) && !self.writable)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (A::Inspect {}, R::View { view }) => view.valid(self.checked_at),
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
                    && change.ends_at().is_none_or(|end| end > self.checked_at)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { assignment, replay },
            ) => {
                let row = assignment.as_deref();
                row.is_none_or(|row| {
                    row.valid() && (*replay || row.effective(self.checked_at))
                }) && change.applied(row)
                    && (*replay || fresh(*review_until, self.checked_at))
            }
            (
                A::Preview { change } | A::Apply { change, .. },
                R::Overlap {
                    instance,
                    display_name,
                },
            ) => {
                matches!(change, AssistantDefenseChange::Assign { .. })
                    && *instance != self.instance.key.instance_id
                    && is_safe_display_name(display_name)
            }
            (A::Preview { .. } | A::Apply { .. }, R::Conflict {} | R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const DAY: i64 = 86_400;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn select(action: AssistantDefenseAction) -> TestResult<AssistantDefenseRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7, "action":action
        }))?)
    }

    fn result(
        request: &AssistantDefenseRequest,
        result: AssistantDefenseResult,
    ) -> TestResult<AssistantDefenseReply> {
        Ok(AssistantDefenseReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(90)?,
            writable: true,
            result,
        })
    }

    fn scope() -> AssistantDefenseScope {
        AssistantDefenseScope {
            rules: vec!["ssh.bruteforce".into()],
            classes: vec!["network".into()],
            sources: vec![],
        }
    }

    fn policy() -> AssistantDefensePolicy {
        AssistantDefensePolicy {
            cadence_secs: 300,
            max_runs: 24,
            max_tokens: 0,
            concurrency: 1,
            contact: AssistantDefenseContact {
                quiet: Some(AssistantQuietHours {
                    time_zone: "Europe/Berlin".into(),
                    from_minute: 1320,
                    until_minute: 420,
                }),
                min_interval_secs: 3600,
                severity_floor: ImpactSeverity::Medium,
            },
            retain_secs: None,
        }
    }

    fn processor() -> AssistantDefenseProcessor {
        AssistantDefenseProcessor {
            route: "security".into(),
            model: "local model".into(),
            destination: "this host".into(),
            revision: NonZeroU64::MIN,
        }
    }

    fn assign(expires: i64) -> TestResult<AssistantDefenseChange> {
        Ok(AssistantDefenseChange::Assign {
            id: None,
            expected: 0,
            scope: scope(),
            policy: policy(),
            processor: None,
            expires_at: at(expires)?,
        })
    }

    fn assignment() -> TestResult<AssistantDefenseAssignment> {
        Ok(AssistantDefenseAssignment {
            id: "ef".repeat(32),
            revision: NonZeroU64::MIN,
            scope: scope(),
            policy: Some(policy()),
            processor: None,
            expires_at: at(DAY)?,
            grant: None,
        })
    }

    fn view(row: AssistantDefenseAssignment) -> AssistantDefenseView {
        AssistantDefenseView {
            assignments: vec![row],
            choices: AssistantDefenseChoices {
                rules: vec!["ssh.bruteforce".into()],
                classes: vec![],
                sources: vec![],
                processors: vec![processor()],
            },
            human_only: AssistantHumanAction::ALL.to_vec(),
        }
    }

    #[test]
    fn assignment_is_bound_to_scope_revisions_and_review() -> TestResult {
        let request = select(AssistantDefenseAction::Apply {
            change: assign(DAY)?,
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        let applied = |row, replay| AssistantDefenseResult::Applied {
            assignment: Some(Box::new(row)),
            replay,
        };
        let answer = result(&request, applied(assignment()?, false))?;
        answer.validate_for(&request)?;
        let copy: AssistantDefenseRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantDefenseReply = serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in [
                "",
                "/action",
                "/action/change",
                "/action/change/scope",
                "/action/change/policy",
            ] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantDefenseRequest>(injected).is_err());
            }
        }
        let injected = json!({"kind":"inspect","tenant":"other"});
        assert!(serde_json::from_value::<AssistantDefenseAction>(injected).is_err());

        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        unbound.action = AssistantDefenseAction::Inspect {};
        unbound.validate()?;
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantDefenseReply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.writable = false;
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantDefenseAction::Apply {
                change: assign(DAY)?,
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }

        // New terms never carry a duty over.
        let mut granted = assignment()?;
        granted.grant = Some(AssistantDefenseGrant {
            revision: NonZeroU64::MIN,
            duties: vec![AssistantDefenseDuty::Notify],
            expires_at: at(DAY)?,
        });
        assert!(
            result(&request, applied(granted, false))?
                .validate_for(&request)
                .is_err()
        );
        let mut late = answer;
        late.checked_at = at(500)?;
        late.expires_at = at(590)?;
        assert!(late.validate_for(&request).is_err());
        late.result = applied(assignment()?, true);
        late.validate_for(&request)?;
        Ok(())
    }

    #[test]
    fn view_shows_only_effective_grants_and_every_human_action() -> TestResult {
        let request = select(AssistantDefenseAction::Inspect {})?;
        let accepted = |view| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantDefenseResult::View {
                    view: Box::new(view),
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        assert!(accepted(view(assignment()?))?);
        let mut shortened = view(assignment()?);
        shortened.human_only.pop();
        assert!(!accepted(shortened)?);

        let mut older = assignment()?;
        older.policy = None;
        assert!(accepted(view(older.clone()))?);
        older.processor = Some(processor());
        assert!(!accepted(view(older))?);

        let lasting = |end, grant_end| -> TestResult<AssistantDefenseView> {
            let mut row = assignment()?;
            row.expires_at = end;
            row.grant = Some(AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties: vec![AssistantDefenseDuty::Orient],
                expires_at: grant_end,
            });
            Ok(view(row))
        };
        assert!(accepted(lasting(at(DAY + 1)?, at(DAY + 1)?)?)?);
        assert!(accepted(lasting(Timestamp::MAX, Timestamp::MAX)?)?);
        assert!(accepted(lasting(Timestamp::MAX, at(DAY)?)?)?);
        assert!(!accepted(lasting(at(DAY)?, Timestamp::MAX)?)?);

        let grant = |duties, expires| -> TestResult<AssistantDefenseView> {
            let mut row = assignment()?;
            row.expires_at = at(600)?;
            row.grant = Some(AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties,
                expires_at: at(expires)?,
            });
            Ok(view(row))
        };
        assert!(accepted(grant(vec![], 600)?)?);
        assert!(accepted(grant(vec![AssistantDefenseDuty::Orient], 600)?)?);
        assert!(!accepted(grant(vec![AssistantDefenseDuty::Orient], 601)?)?);
        assert!(!accepted(grant(vec![AssistantDefenseDuty::Orient], 0)?)?);
        assert!(!accepted(grant(vec![AssistantDefenseDuty::Orient; 2], 600)?)?);

        let mut twice = view(assignment()?);
        twice.assignments.push(assignment()?);
        assert!(!accepted(twice)?);
        Ok(())
    }

    #[test]
    fn reviews_bound_the_requested_time_and_name_an_overlap() -> TestResult {
        for (expires, seconds, accepted) in [
            (DAY, 90, true),
            (DAY + 1, 90, true),
            (0, 90, false),
            (DAY, 91, false),
        ] {
            let request = select(AssistantDefenseAction::Preview {
                change: assign(expires)?,
            })?;
            let review = AssistantDefenseResult::Review {
                review: "cd".repeat(32),
                review_until: at(seconds)?,
            };
            assert_eq!(
                result(&request, review)?.validate_for(&request).is_ok(),
                accepted
            );
        }

        let overlap = |instance: &str| -> TestResult<AssistantDefenseResult> {
            Ok(AssistantDefenseResult::Overlap {
                instance: AssistantInstanceId::parse(instance)?,
                display_name: "Second assistant".into(),
            })
        };
        let request = select(AssistantDefenseAction::Preview {
            change: assign(DAY)?,
        })?;
        result(&request, overlap("two")?)?.validate_for(&request)?;
        assert!(
            result(&request, overlap("one")?)?
                .validate_for(&request)
                .is_err()
        );
        let revoke = select(AssistantDefenseAction::Preview {
            change: AssistantDefenseChange::Revoke {
                id: "ef".repeat(32),
                expected: 1,
            },
        })?;
        assert!(
            result(&revoke, overlap("two")?)?
                .validate_for(&revoke)
                .is_err()
        );

        let unassign = select(AssistantDefenseAction::Apply {
            change: AssistantDefenseChange::Unassign {
                id: "ef".repeat(32),
                expected: 1,
            },
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        for (row, accepted) in [(None, true), (Some(Box::new(assignment()?)), false)] {
            let answer = result(
                &unassign,
                AssistantDefenseResult::Applied {
                    assignment: row,
                    replay: false,
                },
            )?;
            assert_eq!(answer.validate_for(&unassign).is_ok(), accepted);
        }
        Ok(())
    }

    #[test]
    fn a_right_until_revoked_is_stated_and_its_review_stays_short() -> TestResult {
        let mut change = assign(DAY)?;
        if let AssistantDefenseChange::Assign { expires_at, .. } = &mut change {
            *expires_at = Timestamp::MAX;
        }
        let preview = select(AssistantDefenseAction::Preview {
            change: change.clone(),
        })?;
        for (seconds, accepted) in [(90, true), (91, false)] {
            let review = AssistantDefenseResult::Review {
                review: "cd".repeat(32),
                review_until: at(seconds)?,
            };
            assert_eq!(
                result(&preview, review)?.validate_for(&preview).is_ok(),
                accepted
            );
        }

        let request = select(AssistantDefenseAction::Apply {
            change: change.clone(),
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        let applied = |end| -> TestResult<AssistantDefenseReply> {
            let mut row = assignment()?;
            row.expires_at = end;
            result(
                &request,
                AssistantDefenseResult::Applied {
                    assignment: Some(Box::new(row)),
                    replay: false,
                },
            )
        };
        let answer = applied(Timestamp::MAX)?;
        let sent: AssistantDefenseRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        let received: AssistantDefenseReply =
            serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(sent == request && received == answer);
        received.validate_for(&sent)?;
        // Whole seconds of the reserved end are another end.
        let cut = at(Timestamp::MAX.as_second())?;
        assert!(applied(cut)?.validate_for(&request).is_err());

        // A missing end never becomes a permanent right.
        let mut missing = json!(change);
        missing
            .as_object_mut()
            .ok_or("object")?
            .remove("expires_at");
        assert!(serde_json::from_value::<AssistantDefenseChange>(missing).is_err());
        Ok(())
    }

    #[test]
    fn terms_are_bounded() -> TestResult {
        let accepted = |pointer: &str, value| -> TestResult<bool> {
            let mut change = json!(assign(DAY)?);
            *change.pointer_mut(pointer).ok_or("field")? = value;
            Ok(select(AssistantDefenseAction::Preview {
                change: serde_json::from_value(change)?,
            })?
            .validate()
            .is_ok())
        };
        let many = (0..17).map(|index| format!("r{index}")).collect::<Vec<_>>();
        assert!(accepted("/scope", json!({"classes":["network"]}))?);
        assert!(!accepted("/scope", json!({"sources":["journal"]}))?);
        assert!(!accepted("/scope/rules", json!(many))?);
        assert!(!accepted("/scope/rules", json!(["a", "a"]))?);
        assert!(!accepted("/scope/rules", json!(["a b"]))?);
        assert!(!accepted("/policy/cadence_secs", json!(59))?);
        assert!(!accepted("/policy/max_runs", json!(289))?);
        assert!(!accepted("/policy/concurrency", json!(5))?);
        assert!(!accepted("/policy/contact/min_interval_secs", json!(86_401))?);
        assert!(!accepted("/policy/contact/quiet/until_minute", json!(1320))?);
        assert!(!accepted("/expected", json!(1))?);

        // A model needs a token budget of its own.
        let mut change = assign(DAY)?;
        for (tokens, valid) in [(0, false), (1000, true)] {
            if let AssistantDefenseChange::Assign {
                policy,
                processor: chosen,
                ..
            } = &mut change
            {
                policy.max_tokens = tokens;
                *chosen = Some(processor());
            }
            let request = select(AssistantDefenseAction::Preview {
                change: change.clone(),
            })?;
            assert_eq!(request.validate().is_ok(), valid);
        }
        Ok(())
    }
}
