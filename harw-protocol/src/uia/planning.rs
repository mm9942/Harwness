//! An owner's exact, separately released Goal and Plan revision.
//! No request can name a project, pass a path, launch work or approve it.
use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError, workbench::id_valid};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

pub const ASSISTANT_PLANNING_PAGE: usize = 8;
pub const ASSISTANT_PLANNING_TEXT_BYTES: usize = 512;
pub const ASSISTANT_PLANNING_REVIEW_SECS: i64 = 90;
pub const ASSISTANT_GOAL_CRITERIA: usize = 16;
pub const ASSISTANT_GOAL_DEPENDENCIES: usize = 8;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPlanningAction {
    Inspect {
        offset: u16,
    },
    /// Like `inspect`, and also with the details of the goal, which an older
    /// client cannot read. An older host refuses it.
    InspectAll {
        offset: u16,
    },
    Preview {
        change: AssistantPlanningChange,
    },
    Apply {
        change: AssistantPlanningChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantPlanningAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

/// Orders nothing by itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantGoalPriority {
    Low,
    Normal,
    High,
}

/// Task changes carry the revision of the containing Plan.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPlanningChange {
    EditGoal {
        id: String,
        expected: u64,
        statement: String,
    },
    /// One change of several parts of a goal. An older host refuses it. A due
    /// date or a dependency starts, blocks and finishes nothing.
    EditGoalDetails {
        id: String,
        expected: u64,
        /// Absent leaves the text as it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        statement: Option<String>,
        /// The complete new value. Absent removes the priority.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<AssistantGoalPriority>,
        /// The complete new value. Absent removes the due date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<Timestamp>,
        /// Replaces the whole list. Absent leaves it as it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<Vec<String>>,
        /// IDs of other goals. Replaces the whole list. Absent leaves it as
        /// it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depends_on: Option<Vec<String>>,
    },
    BlockGoal {
        id: String,
        expected: u64,
    },
    EditTask {
        id: String,
        expected: u64,
        objective: String,
    },
    BlockTask {
        id: String,
        expected: u64,
    },
}

impl AssistantPlanningChange {
    /// Valid single-line input for both editable fields and projected text.
    #[must_use]
    pub fn valid_text(value: &str) -> bool {
        text(value)
    }

    /// Whether this can name another goal as a dependency.
    #[must_use]
    pub fn valid_goal(value: &str) -> bool {
        id_valid(value)
    }

    #[must_use]
    pub fn expected(&self) -> u64 {
        match self {
            Self::EditGoal { expected, .. }
            | Self::EditGoalDetails { expected, .. }
            | Self::BlockGoal { expected, .. }
            | Self::EditTask { expected, .. }
            | Self::BlockTask { expected, .. } => *expected,
        }
    }

    fn valid(&self) -> bool {
        (1..u64::MAX).contains(&self.expected())
            && match self {
                Self::EditGoal { id, statement, .. } => hex(id, 16) && text(statement),
                Self::EditGoalDetails {
                    id,
                    statement,
                    criteria,
                    depends_on,
                    ..
                } => {
                    hex(id, 16)
                        && statement.as_deref().is_none_or(text)
                        && criteria
                            .as_deref()
                            .is_none_or(|rows| distinct(rows, ASSISTANT_GOAL_CRITERIA, text))
                        && depends_on.as_deref().is_none_or(|rows| {
                            distinct(rows, ASSISTANT_GOAL_DEPENDENCIES, id_valid)
                        })
                }
                Self::EditTask { id, objective, .. } => hex(id, 16) && text(objective),
                Self::BlockGoal { id, .. } | Self::BlockTask { id, .. } => hex(id, 16),
            }
    }
}

/// At most `most` different rows, each of them valid.
fn distinct(rows: &[String], most: usize, valid: fn(&str) -> bool) -> bool {
    rows.len() <= most
        && rows
            .iter()
            .enumerate()
            .all(|(index, row)| valid(row) && !rows[..index].contains(row))
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= ASSISTANT_PLANNING_TEXT_BYTES
        && !value.chars().any(|ch| ch.is_control() || matches!(
            ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
        ))
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPlanningRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantPlanningAction,
}

impl AssistantPlanningRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantPlanningAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Inspect { offset } | InspectAll { offset } => {
                *offset == 0 || self.sharing_revision.is_some()
            }
            Preview { change } => self.sharing_revision.is_some() && change.valid(),
            Apply { change, review, .. } => {
                self.sharing_revision.is_some() && change.valid() && hex(review, 64)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// What a goal says beside its text. Verification steps stay on the host.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGoalDetails {
    /// None means that the owner set none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<AssistantGoalPriority>,
    /// None means that the owner set none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<Timestamp>,
    /// The first ones, at most `ASSISTANT_GOAL_CRITERIA`.
    pub criteria: Vec<String>,
    pub criteria_total: u16,
    /// IDs of other goals. Their state is not known here.
    pub depends_on: Vec<String>,
    /// Whether priority and due date can change.
    pub can_edit: bool,
    pub can_edit_criteria: bool,
    pub can_edit_dependencies: bool,
}

impl AssistantGoalDetails {
    fn valid(&self, editable: bool) -> bool {
        self.criteria.len() == usize::from(self.criteria_total).min(ASSISTANT_GOAL_CRITERIA)
            && self.depends_on.len() <= ASSISTANT_GOAL_DEPENDENCIES
            && self
                .criteria
                .iter()
                .chain(&self.depends_on)
                .all(|row| text(row))
            && (editable
                || !(self.can_edit || self.can_edit_criteria || self.can_edit_dependencies))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGoalRow {
    pub id: String,
    pub revision: u64,
    pub statement: String,
    pub status: String,
    pub can_edit: bool,
    pub can_block: bool,
    /// Only in the answer to `inspect_all`. None means not reported, never
    /// that nothing is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<AssistantGoalDetails>>,
}

impl AssistantGoalRow {
    /// `all` is whether the request asked for the details.
    fn valid(&self, writable: bool, all: bool) -> bool {
        hex(&self.id, 16)
            && self.revision > 0
            && text(&self.statement)
            && matches!(
                self.status.as_str(),
                "draft" | "active" | "blocked" | "achieved" | "abandoned" | "superseded"
            )
            && (!self.can_edit || (writable && self.status == "draft"))
            && (!self.can_block || (writable && self.status == "active"))
            && self.details.is_some() == all
            && self
                .details
                .as_ref()
                .is_none_or(|row| row.valid(writable && self.status == "draft"))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPlanRow {
    pub id: String,
    pub revision: u64,
    pub statement: String,
    pub total: u16,
    pub completed: u16,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantTaskRow {
    pub id: String,
    pub objective: String,
    pub status: String,
    pub can_edit: bool,
    pub can_block: bool,
}

impl AssistantTaskRow {
    fn valid(&self, writable: bool) -> bool {
        hex(&self.id, 16)
            && text(&self.objective)
            && matches!(
                self.status.as_str(),
                "draft"
                    | "ready"
                    | "in_progress"
                    | "blocked"
                    | "completed"
                    | "superseded"
                    | "invalidated"
            )
            && (!self.can_edit || (writable && self.status == "draft"))
            && (!self.can_block || (writable && matches!(self.status.as_str(), "draft" | "ready")))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPlanningResult {
    View {
        goal: Option<AssistantGoalRow>,
        plan: Option<AssistantPlanRow>,
        tasks: Vec<AssistantTaskRow>,
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        revision: u64,
    },
    Conflict,
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPlanningReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantPlanningResult,
}

impl AssistantPlanningReply {
    pub fn validate_for(&self, request: &AssistantPlanningRequest) -> Result<(), UiaProtocolError> {
        use AssistantPlanningAction as A;
        use AssistantPlanningResult as R;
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
        let valid = match (&request.action, &self.result) {
            (
                A::Inspect { offset } | A::InspectAll { offset },
                R::View {
                    goal,
                    plan,
                    tasks,
                    next_offset,
                },
            ) => {
                let all = matches!(request.action, A::InspectAll { .. });
                let total = plan.as_ref().map_or(0, |row| row.total);
                let remaining = usize::from(total.saturating_sub(*offset));
                let count = remaining.min(ASSISTANT_PLANNING_PAGE);
                let next = if remaining > count {
                    offset.checked_add(count as u16)
                } else {
                    None
                };
                (goal.is_some() || plan.is_some())
                    && goal
                        .as_ref()
                        .is_none_or(|row| row.valid(self.writable, all))
                    && plan.as_ref().is_none_or(|row| {
                        hex(&row.id, 16)
                            && row.revision > 0
                            && text(&row.statement)
                            && row.completed <= row.total
                    })
                    && *offset <= total
                    && tasks.len() == count
                    && next == *next_offset
                    && tasks.iter().enumerate().all(|(index, task)| {
                        task.valid(self.writable)
                            && !tasks[..index].iter().any(|other| other.id == task.id)
                    })
            }
            (
                A::Preview { .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                self.writable
                    && hex(review, 64)
                    && self.checked_at < *review_until
                    && *review_until <= self.expires_at
                    && review_until.duration_since(self.checked_at)
                        <= jiff::SignedDuration::from_secs(ASSISTANT_PLANNING_REVIEW_SECS)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { revision },
            ) => {
                self.writable
                    && self.checked_at < *review_until
                    && *review_until <= self.expires_at
                    && review_until.duration_since(self.checked_at)
                        <= jiff::SignedDuration::from_secs(ASSISTANT_PLANNING_REVIEW_SECS)
                    && *revision == change.expected() + 1
            }
            (_, R::Conflict) => true,
            (A::Preview { .. } | A::Apply { .. }, R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn exact_review_never_enables_activation_or_arbitrary_paths() -> TestResult {
        let change = AssistantPlanningChange::EditTask {
            id: "e4".repeat(8),
            expected: 7,
            objective: "draft".into(),
        };
        let raw = json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7,
            "action":AssistantPlanningAction::Preview{change}
        });
        let mut request: AssistantPlanningRequest = serde_json::from_value(raw.clone())?;
        request.validate()?;
        let deadline = Timestamp::UNIX_EPOCH.checked_add(jiff::SignedDuration::from_secs(90))?;
        let mut answer = AssistantPlanningReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("grant")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::MAX,
            writable: true,
            result: AssistantPlanningResult::Review {
                review: "ab".repeat(32),
                review_until: deadline,
            },
        };
        answer.validate_for(&request)?;
        answer.writable = false;
        assert!(answer.validate_for(&request).is_err());
        answer.writable = true;
        answer.result = AssistantPlanningResult::Review {
            review: "ab".repeat(32),
            review_until: deadline.checked_add(jiff::SignedDuration::from_secs(1))?,
        };
        assert!(answer.validate_for(&request).is_err());
        request.sharing_revision = None;
        assert!(request.validate().is_err());
        for field in [
            "actor",
            "path",
            "provider",
            "tenant",
            "approval",
            "execution",
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"][field] = json!("arbitrary");
            assert!(serde_json::from_value::<AssistantPlanningRequest>(injected).is_err());
        }
        for kind in [
            "approve", "launch", "complete", "release", "assign", "archive",
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"]["kind"] = json!(kind);
            assert!(serde_json::from_value::<AssistantPlanningRequest>(injected).is_err());
        }
        for text in [
            "  ".into(),
            "x\ny".into(),
            "x\u{202e}".into(),
            "ä".repeat(257),
        ] {
            let mut injected = raw.clone();
            injected["action"]["change"]["objective"] = json!(text);
            assert!(
                serde_json::from_value::<AssistantPlanningRequest>(injected)?
                    .validate()
                    .is_err()
            );
        }
        Ok(())
    }

    fn request(action: serde_json::Value) -> serde_json::Result<AssistantPlanningRequest> {
        serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7,
            "action":action
        }))
    }

    fn reply(
        request: &AssistantPlanningRequest,
        result: AssistantPlanningResult,
    ) -> Result<AssistantPlanningReply, Box<dyn std::error::Error>> {
        Ok(AssistantPlanningReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("grant")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::MAX,
            writable: true,
            result,
        })
    }

    fn details() -> AssistantGoalDetails {
        AssistantGoalDetails {
            priority: None,
            due_at: Some(Timestamp::UNIX_EPOCH),
            criteria: vec!["one".into()],
            criteria_total: 1,
            depends_on: vec!["g-other".into()],
            can_edit: true,
            can_edit_criteria: true,
            can_edit_dependencies: true,
        }
    }

    fn view(details: Option<AssistantGoalDetails>, status: &str) -> AssistantPlanningResult {
        AssistantPlanningResult::View {
            goal: Some(AssistantGoalRow {
                id: "ab".repeat(8),
                revision: 3,
                statement: "Finish the draft".into(),
                status: status.into(),
                can_edit: false,
                can_block: false,
                details: details.map(Box::new),
            }),
            plan: None,
            tasks: vec![],
            next_offset: None,
        }
    }

    #[test]
    fn details_of_a_goal_reach_only_a_client_that_asked_for_them() -> TestResult {
        let plain = request(json!({"kind":"inspect","offset":0}))?;
        let all = request(json!({"kind":"inspect_all","offset":0}))?;
        assert!(!all.action.writes());
        let without = reply(&plain, view(None, "draft"))?;
        let with = reply(&all, view(Some(details()), "draft"))?;
        without.validate_for(&plain)?;
        with.validate_for(&all)?;
        assert!(without.validate_for(&all).is_err());
        assert!(with.validate_for(&plain).is_err());
        let mut later = request(json!({"kind":"inspect_all","offset":8}))?;
        later.validate()?;
        later.sharing_revision = None;
        assert!(later.validate().is_err());

        // An older peer reads and writes the plain row as before.
        let stored = serde_json::to_string(&without)?;
        assert!(!stored.contains("details"));
        assert!(serde_json::from_str::<AssistantPlanningReply>(&stored)? == without);
        let stored = serde_json::to_string(&with)?;
        assert!(!stored.contains("priority"));
        assert!(serde_json::from_str::<AssistantPlanningReply>(&stored)? == with);

        // An ended or read-only goal offers nothing.
        let refused = |row: AssistantGoalDetails, status: &str, writable: bool| -> TestResult {
            let mut answer = reply(&all, view(Some(row), status))?;
            answer.writable = writable;
            assert!(answer.validate_for(&all).is_err());
            Ok(())
        };
        let flags: [fn(&mut AssistantGoalDetails); 3] = [
            |row| row.can_edit = true,
            |row| row.can_edit_criteria = true,
            |row| row.can_edit_dependencies = true,
        ];
        for flag in flags {
            let mut row = AssistantGoalDetails {
                can_edit: false,
                can_edit_criteria: false,
                can_edit_dependencies: false,
                ..details()
            };
            reply(&all, view(Some(row.clone()), "active"))?.validate_for(&all)?;
            flag(&mut row);
            refused(row.clone(), "active", true)?;
            refused(row, "draft", false)?;
        }
        let broken: [fn(&mut AssistantGoalDetails); 4] = [
            |row| row.criteria_total = 2,
            |row| row.criteria.clear(),
            |row| row.criteria[0] = "x\ny".into(),
            |row| row.depends_on = vec!["g".into(); 9],
        ];
        for change in broken {
            let mut row = details();
            change(&mut row);
            refused(row, "draft", true)?;
        }
        Ok(())
    }

    #[test]
    fn one_change_carries_only_valid_parts_of_a_goal() -> TestResult {
        let bare = json!({"kind":"edit_goal_details","id":"ab".repeat(8),"expected":7});
        let preview =
            |change: &serde_json::Value| request(json!({"kind":"preview","change":change}));
        // Without values this removes priority and due date and keeps the rest.
        let asked = preview(&bare)?;
        asked.validate()?;
        let AssistantPlanningAction::Preview { change } = &asked.action else {
            return Err("change".into());
        };
        assert_eq!(serde_json::to_value(change)?, bare);

        for field in ["actor", "path", "status", "approval", "verification"] {
            let mut injected = bare.clone();
            injected[field] = json!("arbitrary");
            assert!(preview(&injected).is_err(), "{field}");
        }
        for (field, value) in [("priority", "urgent"), ("due_at", "tomorrow")] {
            let mut injected = bare.clone();
            injected[field] = json!(value);
            assert!(preview(&injected).is_err(), "{field}");
        }
        let many = |count: usize| -> Vec<_> {
            let ids = (0..count).map(|index| format!("g{index}"));
            ids.collect()
        };
        for (field, value) in [
            ("statement", json!(" ")),
            ("criteria", json!(["x\ny"])),
            ("criteria", json!(["same", "same"])),
            ("criteria", json!(many(ASSISTANT_GOAL_CRITERIA + 1))),
            ("depends_on", json!(["g one"])),
            ("depends_on", json!(["../goal"])),
            ("depends_on", json!([""])),
            ("depends_on", json!(["g", "g"])),
            ("depends_on", json!(many(ASSISTANT_GOAL_DEPENDENCIES + 1))),
        ] {
            let mut wrong = bare.clone();
            wrong[field] = value;
            assert!(preview(&wrong)?.validate().is_err(), "{field}");
        }

        let mut whole = bare.clone();
        whole["statement"] = json!("Finish the book");
        whole["priority"] = json!("high");
        whole["due_at"] = json!("2030-01-01T00:00:00Z");
        whole["criteria"] = json!(many(ASSISTANT_GOAL_CRITERIA));
        whole["depends_on"] = json!(many(ASSISTANT_GOAL_DEPENDENCIES));
        preview(&whole)?.validate()?;
        let apply = request(json!({
            "kind":"apply","change":whole,"review":"ab".repeat(32),
            "review_until":"1970-01-01T00:01:00Z"
        }))?;
        assert!(apply.action.writes());
        for (revision, valid) in [(7, false), (8, true), (9, false)] {
            let answer = reply(&apply, AssistantPlanningResult::Applied { revision })?;
            assert_eq!(answer.validate_for(&apply).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn the_largest_goal_fits_one_message() -> TestResult {
        // Every byte needs an escape.
        let long = |index: usize| {
            let end = format!("{index:02}");
            let quotes = "\"".repeat(ASSISTANT_PLANNING_TEXT_BYTES - end.len());
            format!("{quotes}{end}")
        };
        let criteria: Vec<_> = (0..ASSISTANT_GOAL_CRITERIA).map(long).collect();
        let goals: Vec<_> = (0..ASSISTANT_GOAL_DEPENDENCIES)
            .map(|index| format!("{index}{}", "g".repeat(79)))
            .collect();
        let asked = request(json!({
            "kind":"apply","review":"ab".repeat(32),"review_until":Timestamp::MAX,
            "change":{
                "kind":"edit_goal_details","id":"ab".repeat(8),"expected":u64::MAX - 1,
                "statement":long(0),"priority":"normal","due_at":Timestamp::MAX,
                "criteria":criteria,"depends_on":goals
            }
        }))?;
        asked.validate()?;
        let limit = crate::channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 1024;
        assert!(serde_json::to_vec(&asked)?.len() < limit);

        let all = request(json!({"kind":"inspect_all","offset":0}))?;
        let mut answer = reply(
            &all,
            view(
                Some(AssistantGoalDetails {
                    priority: Some(AssistantGoalPriority::Normal),
                    due_at: Some(Timestamp::MAX),
                    criteria,
                    criteria_total: u16::MAX,
                    depends_on: (0..ASSISTANT_GOAL_DEPENDENCIES).map(long).collect(),
                    ..details()
                }),
                "draft",
            ),
        )?;
        if let AssistantPlanningResult::View {
            goal: Some(goal),
            plan,
            tasks,
            next_offset,
        } = &mut answer.result
        {
            goal.statement = long(0);
            *plan = Some(AssistantPlanRow {
                id: "cd".repeat(8),
                revision: u64::MAX,
                statement: long(0),
                total: u16::MAX,
                completed: 0,
            });
            *tasks = (0..ASSISTANT_PLANNING_PAGE)
                .map(|index| AssistantTaskRow {
                    id: format!("{index:016x}"),
                    objective: long(index),
                    status: "in_progress".into(),
                    can_edit: false,
                    can_block: false,
                })
                .collect();
            *next_offset = Some(ASSISTANT_PLANNING_PAGE as u16);
        }
        answer.validate_for(&all)?;
        assert!(serde_json::to_vec(&answer)?.len() < limit);
        Ok(())
    }
}
