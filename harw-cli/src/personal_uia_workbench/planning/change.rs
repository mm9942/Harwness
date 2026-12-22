//! Only four mutations can be represented. Both inspection and Apply use
//! the same row policy. A review names one exact change within one grant.
//! The durable store revision consumes it even across a lost response.

use std::{cell::Cell, path::Path};

use super::super::RejectedChange;
use harw_memory::facts::redact;
use harw_plan::{
    GoalAction, GoalPatch, GoalStatus, NodePatch, PlanAction, PlanError, PlanId, PlanNodeStatus,
    PlanResult, RevisionId,
};
use harw_protocol::uia::{
    ASSISTANT_PLANNING_REVIEW_SECS, AssistantPlanningAction as Action,
    AssistantPlanningChange as Change, AssistantPlanningRequest as Request,
    AssistantPlanningResult as Reply,
};
use harw_session_host::HostError;
use harw_types::TenantId;
use jiff::{SignedDuration, Timestamp};
use subtle::ConstantTimeEq;

use super::{
    Grant,
    selection::{Records, Stores},
    unavailable,
};

enum Mutation {
    Goal(GoalAction),
    Task(PlanId, RevisionId, PlanAction),
}

impl Grant {
    fn prepare(&self, records: Records<'_>, change: &Change) -> Result<Mutation, RejectedChange> {
        if !self.writable {
            return Err(RejectedChange::Protected);
        }
        match change {
            Change::EditGoal { id, expected, .. } | Change::BlockGoal { id, expected } => {
                let goal = records.goal.ok_or(RejectedChange::Conflict)?;
                let row = self.goal_row(goal);
                if row.id != *id || row.revision != *expected {
                    return Err(RejectedChange::Conflict);
                }
                match change {
                    Change::EditGoal { statement, .. }
                        if row.can_edit
                            && statement != &goal.statement
                            && redact(statement) == *statement =>
                    {
                        Ok(Mutation::Goal(GoalAction::Refine {
                            patch: GoalPatch {
                                statement: Some(statement.clone()),
                                ..GoalPatch::default()
                            },
                        }))
                    }
                    Change::BlockGoal { .. } if row.can_block => {
                        Ok(Mutation::Goal(GoalAction::SetStatus {
                            status: GoalStatus::Blocked,
                            reason: Some("Owner review".to_owned()),
                        }))
                    }
                    _ => Err(RejectedChange::Protected),
                }
            }
            Change::EditTask { id, expected, .. } | Change::BlockTask { id, expected } => {
                let (plan, meta) = records.plan.ok_or(RejectedChange::Conflict)?;
                if plan.revision.value() != *expected {
                    return Err(RejectedChange::Conflict);
                }
                let mut matching = plan
                    .nodes
                    .iter()
                    .filter(|row| self.alias("task", row.id.as_str()) == *id);
                let node = matching.next().ok_or(RejectedChange::Conflict)?;
                if matching.next().is_some() {
                    return Err(RejectedChange::Conflict);
                }
                let row = self.task_row(plan, meta, node);
                let action = match change {
                    Change::EditTask { objective, .. }
                        if row.can_edit
                            && objective != &node.objective
                            && redact(objective) == *objective =>
                    {
                        PlanAction::UpdateNode {
                            id: node.id.clone(),
                            patch: NodePatch {
                                objective: Some(objective.clone()),
                                ..NodePatch::default()
                            },
                        }
                    }
                    Change::BlockTask { .. } if row.can_block => PlanAction::SetStatus {
                        id: node.id.clone(),
                        status: PlanNodeStatus::Blocked,
                        reason: Some("Owner review".to_owned()),
                    },
                    _ => return Err(RejectedChange::Protected),
                };
                Ok(Mutation::Task(plan.id.clone(), plan.revision, action))
            }
        }
    }

    fn review(
        &self,
        request: &Request,
        change: &Change,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let approved = serde_json::to_vec(&(
            "harw.personal-uia.planning.review/v1",
            &self.binding,
            &self.selection,
            self.revision,
            &request.instance,
            &request.definition,
            request.config_revision,
            request.grant_revision,
            change,
            until,
        ))
        .map_err(|_| unavailable())?;
        Ok(blake3::keyed_hash(&self.key, &approved)
            .to_hex()
            .to_string())
    }

    pub(in crate::personal_uia_workbench) fn visit(
        &self,
        home: &Path,
        profile: &str,
        request: &Request,
        checked_at: Timestamp,
        expires_at: Timestamp,
        current: &dyn Fn() -> bool,
    ) -> Result<Reply, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if self.epoch != request.instance.coordinator.epoch
            || self.config_revision != request.config_revision
            || self.binding.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.revision)
            || checked_at >= expires_at
            || !current()
        {
            return Err(HostError::Revoked);
        }
        let tenant = &request.instance.key.scope.tenant;
        let stores = self
            .selection
            .stores(home, profile)
            .map_err(|_| HostError::Revoked)?;
        let change = match &request.action {
            Action::Inspect { offset } => {
                return Ok(self
                    .selection
                    .inspect(&stores, tenant, |records| self.view(records, *offset))
                    .unwrap_or(Reply::Conflict));
            }
            Action::Preview { change } | Action::Apply { change, .. } => change,
        };
        let mutation = match self
            .selection
            .inspect(&stores, tenant, |records| self.prepare(records, change))
        {
            Ok(Ok(mutation)) => mutation,
            Ok(Err(RejectedChange::Protected)) => return Ok(Reply::Protected),
            Ok(Err(RejectedChange::Conflict)) => return Ok(Reply::Conflict),
            Err(_) => return Ok(Reply::Conflict),
        };
        let deadline = checked_at
            .checked_add(SignedDuration::from_secs(ASSISTANT_PLANNING_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(expires_at);
        let Action::Apply {
            review,
            review_until,
            ..
        } = &request.action
        else {
            return Ok(Reply::Review {
                review: self.review(request, change, deadline)?,
                review_until: deadline,
            });
        };
        if *review_until <= checked_at
            || *review_until > deadline
            || !bool::from(
                review
                    .as_bytes()
                    .ct_eq(self.review(request, change, *review_until)?.as_bytes()),
            )
        {
            return Err(HostError::Revoked);
        }
        let attached = || {
            self.selection.context_current(home, profile)
                && self.selection.catalog_current(&stores)
                && current()
                && Timestamp::now() < *review_until
        };
        self.publish(&stores, tenant, mutation, change.expected(), &attached)
    }

    fn publish(
        &self,
        stores: &Stores,
        tenant: &TenantId,
        mutation: Mutation,
        expected: u64,
        current: &dyn Fn() -> bool,
    ) -> Result<Reply, HostError> {
        let denied = Cell::new(false);
        let before = || {
            if current() {
                return Ok(());
            }
            denied.set(true);
            Err(PlanError::StoreContended)
        };
        let check = |records: Records<'_>, next: u64| -> PlanResult<()> {
            if Some(next) != expected.checked_add(1)
                || !self.selection.matches(stores, records, tenant)
            {
                return Err(PlanError::StoreContended);
            }
            Ok(())
        };
        let actor = format!(
            "owner-device:{}",
            self.alias("owner", &self.binding.digest.to_string())
        );
        // Hold the other released store's exact snapshot too. File locks
        // reject contention instead of waiting for a competing writer.
        let result = match mutation {
            Mutation::Goal(action) => {
                let goals = stores.goals.as_ref().ok_or(HostError::Revoked)?;
                stores.with_plan(|plan| {
                    goals
                        .apply_current_checked(
                            action,
                            &actor,
                            &|goal, next| check(Records { goal, plan }, next),
                            &before,
                        )
                        .map(|event| event.revision)
                })?
            }
            Mutation::Task(plan_id, revision, action) => {
                let plans = stores.plans.as_ref().ok_or(HostError::Revoked)?;
                stores.with_goal(|goal| {
                    plans
                        .apply_current_checked(
                            &plan_id,
                            vec![action],
                            &actor,
                            revision,
                            &|plan, meta, next| {
                                check(
                                    Records {
                                        goal,
                                        plan: Some((plan, meta)),
                                    },
                                    next.value(),
                                )
                            },
                            &before,
                        )
                        .map(|batch| batch.revision.value())
                })?
            }
        };
        if denied.get() {
            return Err(HostError::Revoked);
        }
        match result {
            Ok(revision) => Ok(Reply::Applied { revision }),
            Err(
                PlanError::RevisionConflict { .. }
                | PlanError::StoreContended
                | PlanError::PlanUnknown { .. }
                | PlanError::GoalNotFound
                | PlanError::PlanNotFound,
            ) => Ok(Reply::Conflict),
            Err(PlanError::BatchActionRejected { .. }) => Ok(Reply::Protected),
            // An indeterminate commit must never cause an automatic retry.
            Err(_) => Err(unavailable()),
        }
    }
}
