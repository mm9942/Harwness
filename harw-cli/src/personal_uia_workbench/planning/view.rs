//! Projection only. No path, plan id, dependency, assignment, approval,
//! evidence content or executable instruction set is part of the wire view.
use super::{Grant, selection::Records};
use harw_memory::facts::redact;
use harw_plan::{Goal, GoalStatus, Plan, PlanApproval, PlanMeta, PlanNode, PlanNodeStatus};
use harw_protocol::uia::{
    ASSISTANT_PLANNING_PAGE as PAGE, ASSISTANT_PLANNING_TEXT_BYTES as MAX, AssistantGoalRow,
    AssistantPlanRow, AssistantPlanningChange as Change, AssistantPlanningResult as Reply,
    AssistantTaskRow,
};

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
        }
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

    pub(super) fn view(&self, records: Records<'_>, offset: u16) -> Reply {
        let goal = records.goal.map(|row| self.goal_row(row));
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
