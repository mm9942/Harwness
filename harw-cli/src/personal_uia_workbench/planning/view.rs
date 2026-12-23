//! Projection only. No path, plan id, task dependency, assignment, approval,
//! evidence content, verification step or executable instruction set is part
//! of the wire view. A client that asked with `inspect_all` also sees the
//! criteria of the goal and the IDs of the goals that it depends on.
use super::{Grant, selection::Records};
use harw_memory::facts::redact;
use harw_plan::{
    Criterion, Goal, GoalAction, GoalId, GoalPatch, GoalStatus, Plan, PlanApproval, PlanMeta,
    PlanNode, PlanNodeStatus, VerificationStep,
    goal::{GoalPriority, apply_goal_action},
};
use harw_plan_bridge::offset_from_timestamp;
use harw_protocol::uia::{
    ASSISTANT_GOAL_CRITERIA as MAX_CRITERIA, ASSISTANT_GOAL_DEPENDENCIES as MAX_GOALS,
    ASSISTANT_PLANNING_PAGE as PAGE, ASSISTANT_PLANNING_TEXT_BYTES as MAX, AssistantGoalDetails,
    AssistantGoalPriority, AssistantGoalRow, AssistantPlanRow, AssistantPlanningChange as Change,
    AssistantPlanningResult as Reply, AssistantTaskRow,
};
use harw_types::TenantId;
use jiff::Timestamp;

pub(super) fn display(value: &str) -> (String, bool) {
    if redact(value) != value {
        return ("[geschützt]".to_owned(), false);
    }
    if Change::valid_text(value) {
        return (value.to_owned(), true);
    }
    if value.len() > MAX {
        let mut cut = MAX - '…'.len_utf8();
        while !value.is_char_boundary(cut) {
            cut -= 1
        }
        let prefix = format!("{}…", &value[..cut]);
        if Change::valid_text(&prefix) {
            return (prefix, false);
        }
    }
    ("[ausgeblendet]".to_owned(), false)
}

fn clear(value: &str) -> bool {
    redact(value) == value
}

/// The stored criterion with this text keeps its verification steps. A new
/// one is verified by hand, as `/goal criteria` does it.
fn criterion(goal: &Goal, text: &str) -> Criterion {
    goal.acceptance_criteria
        .iter()
        .find(|row| row.description == text)
        .cloned()
        .unwrap_or_else(|| Criterion {
            description: text.to_owned(),
            verification: vec![VerificationStep::Manual {
                note: text.to_owned(),
            }],
        })
}

impl Grant {
    pub(super) fn alias(&self, kind: &str, id: &str) -> String {
        let mut hasher = blake3::Hasher::new_keyed(&self.key);
        hasher.update(b"harw.personal-uia.planning.alias/v1\0");
        hasher.update(kind.as_bytes());
        hasher.update(&[0]);
        hasher.update(id.as_bytes());
        hasher.finalize().to_hex()[..16].to_owned()
    }

    pub(super) fn goal_row(&self, row: &Goal) -> AssistantGoalRow {
        let (statement, complete) = display(&row.statement);
        let editable = complete && self.writable && row.revision < u64::MAX;
        AssistantGoalRow {
            id: self.alias("goal", row.id.as_str()),
            revision: row.revision,
            statement,
            status: match row.status {
                GoalStatus::Draft => "draft",
                GoalStatus::Active => "active",
                GoalStatus::Blocked => "blocked",
                GoalStatus::Achieved => "achieved",
                GoalStatus::Abandoned => "abandoned",
                GoalStatus::Superseded => "superseded",
            }
            .to_owned(),
            can_edit: editable && row.status == GoalStatus::Draft,
            can_block: editable && row.status == GoalStatus::Active,
            details: None,
        }
    }

    /// For a client that can read the details.
    pub(super) fn full_row(&self, goal: &Goal) -> AssistantGoalRow {
        AssistantGoalRow {
            details: Some(Box::new(self.goal_details(goal))),
            ..self.goal_row(goal)
        }
    }

    /// Everything that a goal says beside its text. A hidden or shortened
    /// row makes its whole list read-only, because a list is replaced whole.
    fn goal_details(&self, row: &Goal) -> AssistantGoalDetails {
        let can_edit = self.writable && row.status == GoalStatus::Draft && row.revision < u64::MAX;
        let texts: Vec<_> = row
            .acceptance_criteria
            .iter()
            .take(MAX_CRITERIA)
            .map(|criterion| display(&criterion.description))
            .collect();
        let goals: Vec<_> = row
            .depends_on()
            .take(MAX_GOALS)
            .map(|id| display(id.as_str()))
            .collect();
        let can_edit_criteria = can_edit
            && row.acceptance_criteria.len() <= MAX_CRITERIA
            && texts
                .iter()
                .enumerate()
                .all(|(index, text)| text.1 && !texts[..index].contains(text));
        let can_edit_dependencies = can_edit
            && row.depends_on().count() <= MAX_GOALS
            && goals
                .iter()
                .all(|(id, complete)| *complete && Change::valid_goal(id));
        AssistantGoalDetails {
            priority: row.priority().map(|priority| match priority {
                GoalPriority::Low => AssistantGoalPriority::Low,
                GoalPriority::Normal => AssistantGoalPriority::Normal,
                GoalPriority::High => AssistantGoalPriority::High,
            }),
            // A date that the wire cannot name is still a date.
            due_at: row.due_at().map(|at| {
                Timestamp::from_nanosecond(at.unix_timestamp_nanos()).unwrap_or(Timestamp::MAX)
            }),
            criteria: texts.into_iter().map(|(text, _)| text).collect(),
            criteria_total: u16::try_from(row.acceptance_criteria.len()).unwrap_or(u16::MAX),
            depends_on: goals.into_iter().map(|(id, _)| id).collect(),
            can_edit,
            can_edit_criteria,
            can_edit_dependencies,
        }
    }

    /// The one patch of an `edit_goal_details` change. None means protected,
    /// also for a change that would change nothing.
    pub(super) fn goal_patch(&self, goal: &Goal, change: &Change) -> Option<GoalPatch> {
        let Change::EditGoalDetails {
            statement,
            priority,
            due_at,
            criteria,
            depends_on,
            ..
        } = change
        else {
            return None;
        };
        let details = self.goal_details(goal);
        if !details.can_edit {
            return None;
        }
        let mut patch = GoalPatch::default();
        if let Some(text) = statement.as_ref().filter(|text| **text != goal.statement) {
            if !self.goal_row(goal).can_edit || !clear(text) {
                return None;
            }
            patch.statement = Some(text.clone());
        }
        let stored = goal.acceptance_criteria.iter().map(|row| &row.description);
        if let Some(texts) = criteria.as_ref().filter(|texts| !texts.iter().eq(stored)) {
            if !details.can_edit_criteria || !texts.iter().all(|text| clear(text)) {
                return None;
            }
            patch.draft_criteria = Some(texts.iter().map(|text| criterion(goal, text)).collect());
        }
        let stored = goal.depends_on().map(GoalId::as_str);
        let goals = depends_on
            .as_ref()
            .filter(|ids| !ids.iter().map(String::as_str).eq(stored));
        if let Some(ids) = goals
            && (!details.can_edit_dependencies
                || ids.iter().any(|id| !clear(id) || id == goal.id.as_str()))
        {
            return None;
        }
        if goals.is_some() || details.priority != *priority || details.due_at != *due_at {
            // An unchanged date stays the stored one, also where the wire
            // could not name it.
            let due_at = if details.due_at == *due_at {
                goal.due_at()
            } else {
                due_at.map(offset_from_timestamp)
            };
            // RFC 3339, the stored form, knows no other years.
            if due_at.is_some_and(|at| !(0..=9999).contains(&at.year())) {
                return None;
            }
            let priority = priority.map(|priority| match priority {
                AssistantGoalPriority::Low => GoalPriority::Low,
                AssistantGoalPriority::Normal => GoalPriority::Normal,
                AssistantGoalPriority::High => GoalPriority::High,
            });
            let goals = goals.map_or_else(
                || goal.depends_on().cloned().collect(),
                |ids| ids.iter().map(|id| GoalId::new(id.as_str())).collect(),
            );
            patch.constraints = Some(goal.constraints_with(priority, due_at, goals));
        }
        (patch.statement.is_some() || patch.draft_criteria.is_some() || patch.constraints.is_some())
            .then_some(patch)
    }

    /// The draft of a `create_goal` change. None means protected.
    pub(super) fn new_goal(&self, id: GoalId, tenant: &TenantId, change: &Change) -> Option<Goal> {
        let Change::CreateGoal {
            statement,
            priority,
            due_at,
            criteria,
            depends_on,
            ..
        } = change
        else {
            return None;
        };
        if !clear(statement) {
            return None;
        }
        let mut goal = Goal::draft(id, statement.clone(), Some(tenant.clone()));
        if priority.is_none() && due_at.is_none() && criteria.is_empty() && depends_on.is_empty() {
            return Some(goal);
        }
        // The other parts follow the rules of an edit of this draft.
        let parts = Change::EditGoalDetails {
            id: String::new(),
            expected: 0,
            statement: None,
            priority: *priority,
            due_at: *due_at,
            criteria: Some(criteria.clone()),
            depends_on: Some(depends_on.clone()),
        };
        let patch = self.goal_patch(&goal, &parts)?;
        let now = goal.created_at;
        apply_goal_action(&mut goal, &GoalAction::Refine { patch }, now);
        Some(goal)
    }

    pub(super) fn task_row(&self, plan: &Plan, meta: PlanMeta, row: &PlanNode) -> AssistantTaskRow {
        let (objective, complete) = display(&row.objective);
        let editable = complete
            && self.writable
            && row.assignment.is_none()
            && plan.revision.value() < u64::MAX;
        AssistantTaskRow {
            id: self.alias("task", row.id.as_str()),
            objective,
            status: match row.status {
                PlanNodeStatus::Draft => "draft",
                PlanNodeStatus::Ready => "ready",
                PlanNodeStatus::InProgress => "in_progress",
                PlanNodeStatus::Blocked => "blocked",
                PlanNodeStatus::Completed => "completed",
                PlanNodeStatus::Superseded => "superseded",
                PlanNodeStatus::Invalidated => "invalidated",
            }
            .to_owned(),
            can_edit: editable
                && row.status == PlanNodeStatus::Draft
                && meta.approval == PlanApproval::Proposed,
            can_block: editable
                && matches!(row.status, PlanNodeStatus::Draft | PlanNodeStatus::Ready),
        }
    }

    /// `all` is whether the client asked for the details of the goal. Another
    /// client cannot read them.
    pub(super) fn view(&self, records: Records<'_>, offset: u16, all: bool) -> Reply {
        let goal = records.goal.map(|row| {
            if all {
                self.full_row(row)
            } else {
                self.goal_row(row)
            }
        });
        let plan = records.plan.map(|(row, _)| AssistantPlanRow {
            id: self.alias("plan", row.id.as_str()),
            revision: row.revision.value(),
            statement: display(&row.goal_statement).0,
            total: row.nodes.len() as u16,
            completed: row
                .nodes
                .iter()
                .filter(|n| n.status == PlanNodeStatus::Completed)
                .count() as u16,
        });
        let total = plan.as_ref().map_or(0, |p| p.total);
        if offset > total {
            return Reply::Conflict;
        }
        let tasks = records
            .plan
            .map(|(plan, meta)| {
                plan.nodes
                    .iter()
                    .skip(usize::from(offset))
                    .take(PAGE)
                    .map(|row| self.task_row(plan, meta, row))
                    .collect()
            })
            .unwrap_or_default();
        let next_offset = offset.checked_add(PAGE as u16).filter(|next| *next < total);
        Reply::View {
            goal,
            plan,
            tasks,
            next_offset,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use harw_ops::workbench::agenda::Binding;
    use harw_plan::goal::{Constraint, ConstraintKind};
    use harw_types::{ContentDigest, DeviceId};
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const SECRET: &str = "api_key = sk-abcdefghijklmnopqrstuvwxyz";

    fn grant(writable: bool) -> TestResult<Grant> {
        Ok(Grant {
            binding: Binding {
                device: DeviceId::from_str("owner"),
                enrollment: 1,
                grant_revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"grant"),
            },
            revision: NonZeroU64::MIN,
            writable,
            new_plans: false,
            new_goals: false,
            config_revision: NonZeroU64::MIN,
            epoch: NonZeroU64::MIN,
            selection: serde_json::from_value(json!({
                "workspace": "/fixture",
                "context": ContentDigest::of(b"context"),
                "goal": null,
                "plan": null,
            }))?,
            key: [7; 32],
        })
    }

    fn command(text: &str) -> Criterion {
        Criterion {
            description: text.to_owned(),
            verification: vec![VerificationStep::Command {
                cmd: "hidden-command".to_owned(),
                expect_exit: 0,
            }],
        }
    }

    fn free(statement: &str) -> Constraint {
        Constraint {
            kind: ConstraintKind::Time,
            statement: statement.to_owned(),
            term: None,
        }
    }

    /// A draft with one free text, a priority, a due date and one dependency.
    fn goal() -> Goal {
        let now = offset_from_timestamp(Timestamp::UNIX_EPOCH);
        let mut goal = Goal {
            id: GoalId::new("g-own"),
            revision: 3,
            statement: "Finish the draft".to_owned(),
            non_goals: vec![],
            invariants: vec![],
            acceptance_criteria: vec![command("Two chapters"), command("One review")],
            constraints: vec![free("2020-01-01T00:00:00Z")],
            open_questions: vec![],
            status: GoalStatus::Draft,
            plan_id: None,
            plan_revision: None,
            evidence: vec![],
            created_at: now,
            updated_at: now,
            tenant: None,
        };
        goal.constraints = goal.constraints_with(
            Some(GoalPriority::Low),
            Some(now),
            vec![GoalId::new("g-other")],
        );
        goal
    }

    fn shown(grant: &Grant, goal: &Goal, all: bool) -> TestResult<AssistantGoalRow> {
        let records = Records {
            goal: Some(goal),
            plan: None,
        };
        match grant.view(records, 0, all) {
            Reply::View {
                goal: Some(row), ..
            } => Ok(row),
            _ => Err("no goal".into()),
        }
    }

    /// A change of nothing. Each test sets the parts that it needs.
    fn change(edit: impl FnOnce(&mut serde_json::Value)) -> TestResult<Change> {
        let mut value = json!({
            "kind": "edit_goal_details",
            "id": "ab".repeat(8),
            "expected": 3,
            "priority": "low",
            "due_at": "1970-01-01T00:00:00Z",
        });
        edit(&mut value);
        Ok(serde_json::from_value(value)?)
    }

    #[test]
    fn details_appear_only_when_asked_for_and_name_no_command() -> TestResult {
        let (grant, goal) = (grant(true)?, goal());
        assert!(shown(&grant, &goal, false)?.details.is_none());
        let row = shown(&grant, &goal, true)?;
        let wire = serde_json::to_string(&row)?;
        for absent in ["hidden-command", "verification", "2020-01-01", "g-own"] {
            assert!(!wire.contains(absent), "{absent}");
        }
        let details = row.details.ok_or("details")?;
        assert_eq!(details.criteria, ["Two chapters", "One review"]);
        assert_eq!(details.criteria_total, 2);
        assert_eq!(details.depends_on, ["g-other"]);
        assert_eq!(details.priority, Some(AssistantGoalPriority::Low));
        assert_eq!(details.due_at, Some(Timestamp::UNIX_EPOCH));
        assert!(details.can_edit && details.can_edit_criteria && details.can_edit_dependencies);
        Ok(())
    }

    #[test]
    fn only_a_writable_release_of_a_draft_can_change_anything() -> TestResult {
        let everything = change(|value| {
            value["statement"] = json!("Finish the book");
            value["priority"] = json!("high");
        })?;
        let mut active = goal();
        active.status = GoalStatus::Active;
        for (grant, goal) in [(grant(false)?, goal()), (grant(true)?, active)] {
            let details = shown(&grant, &goal, true)?.details.ok_or("details")?;
            assert!(
                !details.can_edit && !details.can_edit_criteria && !details.can_edit_dependencies
            );
            assert!(grant.goal_patch(&goal, &everything).is_none());
        }
        // Another kind of change never becomes this patch.
        let text = Change::EditGoal {
            id: "ab".repeat(8),
            expected: 3,
            statement: "Finish the book".to_owned(),
        };
        assert!(grant(true)?.goal_patch(&goal(), &text).is_none());
        Ok(())
    }

    #[test]
    fn one_change_becomes_one_patch_of_all_parts() -> TestResult {
        let (grant, mut goal) = (grant(true)?, goal());
        let all = change(|value| {
            value["statement"] = json!("Finish the book");
            value["priority"] = json!("high");
            value["due_at"] = json!("2030-01-01T00:00:00Z");
            value["criteria"] = json!(["One review", "Ten chapters"]);
            value["depends_on"] = json!(["g-new", "g-other"]);
        })?;
        let patch = grant.goal_patch(&goal, &all).ok_or("patch")?;
        assert_eq!(patch.statement.as_deref(), Some("Finish the book"));
        assert!(patch.non_goals.is_none() && patch.open_questions.is_none());
        let criteria = patch.draft_criteria.ok_or("criteria")?;
        assert_eq!(criteria.len(), 2);
        // The unchanged criterion keeps its command.
        assert!(matches!(
            criteria[0].verification.as_slice(),
            [VerificationStep::Command { cmd, .. }] if cmd == "hidden-command"
        ));
        assert!(matches!(
            criteria[1].verification.as_slice(),
            [VerificationStep::Manual { note }] if note == "Ten chapters"
        ));
        goal.constraints = patch.constraints.ok_or("constraints")?;
        assert_eq!(goal.constraints[0].statement, "2020-01-01T00:00:00Z");
        assert!(goal.constraints[0].term.is_none());
        assert_eq!(goal.priority(), Some(GoalPriority::High));
        let due_at = offset_from_timestamp("2030-01-01T00:00:00Z".parse()?);
        assert_eq!(goal.due_at(), Some(due_at));
        assert!(
            goal.depends_on()
                .map(GoalId::as_str)
                .eq(["g-new", "g-other"])
        );

        // An absent value is removed. An absent list stays.
        let none = change(|value| {
            value["priority"] = json!(null);
            value["due_at"] = json!(null);
        })?;
        let patch = grant.goal_patch(&goal, &none).ok_or("patch")?;
        assert!(patch.statement.is_none() && patch.draft_criteria.is_none());
        goal.constraints = patch.constraints.ok_or("constraints")?;
        assert_eq!((goal.priority(), goal.due_at()), (None, None));
        assert_eq!(goal.depends_on().count(), 2);
        assert_eq!(goal.constraints.len(), 3);
        Ok(())
    }

    #[test]
    fn a_list_that_is_not_shown_whole_is_never_written_back() -> TestResult {
        let grant = grant(true)?;
        let long = "x".repeat(MAX + 1);
        let many: Vec<_> = (0..=MAX_CRITERIA)
            .map(|index| format!("c{index}"))
            .collect();
        for texts in [
            vec![SECRET.to_owned()],
            vec!["two\nlines".to_owned()],
            vec![long],
            vec!["same".to_owned(), "same".to_owned()],
            many,
        ] {
            let mut goal = goal();
            goal.acceptance_criteria = texts.iter().map(|text| command(text)).collect();
            let details = shown(&grant, &goal, true)?.details.ok_or("details")?;
            assert!(details.can_edit && !details.can_edit_criteria);
            assert_eq!(usize::from(details.criteria_total), texts.len());
            assert!(details.criteria.len() <= MAX_CRITERIA);
            assert!(!details.criteria.iter().any(|text| text.contains("sk-")));
            let back = change(|value| {
                value["criteria"] = json!(details.criteria);
                value["criteria"][0] = json!("Another");
            })?;
            assert!(grant.goal_patch(&goal, &back).is_none());
            // The other parts stay editable.
            let date = change(|value| value["due_at"] = json!(null))?;
            let patch = grant.goal_patch(&goal, &date).ok_or("patch")?;
            assert!(patch.draft_criteria.is_none() && patch.constraints.is_some());
        }

        let mut goal = goal();
        goal.constraints = goal.constraints_with(None, None, vec![GoalId::new("two words")]);
        let details = shown(&grant, &goal, true)?.details.ok_or("details")?;
        assert!(details.can_edit_criteria && !details.can_edit_dependencies);
        let back = change(|value| value["depends_on"] = json!([]))?;
        assert!(grant.goal_patch(&goal, &back).is_none());
        Ok(())
    }

    #[test]
    fn no_op_own_goal_and_secret_text_are_refused() -> TestResult {
        let (grant, goal) = (grant(true)?, goal());
        for (field, value) in [
            ("statement", json!("Finish the draft")),
            ("criteria", json!(["Two chapters", "One review"])),
            ("depends_on", json!(["g-other"])),
            ("depends_on", json!(["g-other", "g-own"])),
            ("statement", json!(SECRET)),
            ("criteria", json!(["Two chapters", SECRET])),
            ("due_at", json!("-000005-01-01T00:00:00Z")),
        ] {
            let wrong = change(|change| change[field] = value.clone())?;
            assert!(grant.goal_patch(&goal, &wrong).is_none(), "{field} {value}");
        }
        assert!(grant.goal_patch(&goal, &change(|_| ())?).is_none());
        Ok(())
    }

    #[test]
    fn a_new_goal_is_a_plain_draft_of_the_reviewed_parts() -> TestResult {
        let (grant, tenant) = (grant(true)?, TenantId::try_from_str("fixture")?);
        let create = |edit: fn(&mut serde_json::Value)| -> TestResult<Option<Goal>> {
            let mut value =
                json!({"kind": "create_goal", "expected": 0, "statement": "Plant a garden"});
            edit(&mut value);
            let change: Change = serde_json::from_value(value)?;
            Ok(grant.new_goal(GoalId::new("g-new"), &tenant, &change))
        };
        let plain = create(|_| ())?.ok_or("goal")?;
        assert_eq!((plain.status, plain.revision), (GoalStatus::Draft, 0));
        assert_eq!(plain.tenant.as_ref(), Some(&tenant));
        assert!(plain.constraints.is_empty() && plain.acceptance_criteria.is_empty());

        let whole = create(|value| {
            value["priority"] = json!("high");
            value["due_at"] = json!("2030-01-01T00:00:00Z");
            value["criteria"] = json!(["Two beds", "One tree"]);
            value["depends_on"] = json!(["g-other"]);
        })?
        .ok_or("goal")?;
        assert_eq!(whole.statement, "Plant a garden");
        assert_eq!(whole.priority(), Some(GoalPriority::High));
        let due_at = offset_from_timestamp("2030-01-01T00:00:00Z".parse()?);
        assert_eq!(whole.due_at(), Some(due_at));
        assert!(whole.depends_on().map(GoalId::as_str).eq(["g-other"]));
        assert!(matches!(
            whole.acceptance_criteria[1].verification.as_slice(),
            [VerificationStep::Manual { note }] if note == "One tree"
        ));

        let refused: [fn(&mut serde_json::Value); 4] = [
            |value| value["statement"] = json!(SECRET),
            |value| value["criteria"] = json!([SECRET]),
            |value| value["depends_on"] = json!(["g-new"]),
            |value| value["due_at"] = json!("-000005-01-01T00:00:00Z"),
        ];
        for edit in refused {
            assert!(create(edit)?.is_none());
        }
        // An edit is no creation.
        let edit = change(|_| ())?;
        assert!(
            grant
                .new_goal(GoalId::new("g-new"), &tenant, &edit)
                .is_none()
        );
        Ok(())
    }
}
