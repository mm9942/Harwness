use super::super::{MobilePlanningItem as Item, MobilePlanningSummary};
use super::{Action, Binding, Command, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantPlanningAction as Plan, AssistantPlanningChange as Change, AssistantPlanningReply,
    AssistantPlanningResult as Outcome,
};

pub(super) enum Bound {
    Items {
        goal: Option<Item>,
        tasks: Vec<Item>,
        next: Option<u16>,
    },
    Reviewed {
        change: Change,
        review: String,
        review_until: jiff::Timestamp,
    },
}

pub(super) struct Preview {
    target: Item,
    goal: bool,
    replacement: Option<String>,
    change: Change,
}

fn preview(target: Item, goal: bool, replacement: Option<String>) -> Result<Action, Status> {
    let expected = target.revision;
    let id = target.alias.clone();
    let change = match (goal, replacement.clone()) {
        (true, Some(statement)) if target.editable => Change::EditGoal {
            id,
            expected,
            statement,
        },
        (true, None) if target.blockable => Change::BlockGoal { id, expected },
        (false, Some(objective)) if target.editable => Change::EditTask {
            id,
            expected,
            objective,
        },
        (false, None) if target.blockable => Change::BlockTask { id, expected },
        _ => return Err(Status::Denied),
    };
    Ok(Action::Planning(
        Plan::Preview {
            change: change.clone(),
        },
        Some(Preview {
            target,
            goal,
            replacement,
            change,
        }),
    ))
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        match (self, command) {
            (
                Self::Items {
                    next: Some(offset), ..
                },
                Command::Next,
            ) => Ok(Action::Planning(Plan::Inspect { offset }, None)),
            (
                Self::Items {
                    goal: Some(target), ..
                },
                Command::PreviewGoal { replacement },
            ) => preview(target, true, replacement),
            (Self::Items { tasks, .. }, Command::PreviewTask { index, replacement }) => {
                let target = tasks
                    .into_iter()
                    .nth(index as usize)
                    .ok_or(Status::RefreshRequired)?;
                preview(target, false, replacement)
            }
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                Command::ConfirmPlan,
            ) => Ok(Action::Planning(
                Plan::Apply {
                    change,
                    review,
                    review_until,
                },
                None,
            )),
            _ => Err(Status::RefreshRequired),
        }
    }
}

pub(super) fn project(
    reply: AssistantPlanningReply,
    preview: Option<Preview>,
) -> Result<Projection, Status> {
    let mut expires = reply.expires_at;
    let (result, next) = match reply.result {
        Outcome::View {
            goal,
            plan,
            tasks,
            next_offset,
        } => {
            let goal = goal.map(|row| Item {
                alias: row.id,
                revision: row.revision,
                text: row.statement,
                status: row.status,
                editable: reply.writable && row.can_edit,
                blockable: reply.writable && row.can_block,
            });
            let plan = plan.map(|row| MobilePlanningSummary {
                alias: row.id,
                revision: row.revision,
                statement: row.statement,
                total: row.total,
                completed: row.completed,
            });
            let tasks = tasks
                .into_iter()
                .map(|row| {
                    let plan = plan.as_ref().ok_or(Status::Unavailable)?;
                    Ok(Item {
                        alias: row.id,
                        revision: plan.revision,
                        text: row.objective,
                        status: row.status,
                        editable: reply.writable && row.can_edit,
                        blockable: reply.writable && row.can_block,
                    })
                })
                .collect::<Result<Vec<_>, Status>>()?;
            let next = Bound::Items {
                goal: goal.clone(),
                tasks: tasks.clone(),
                next: next_offset,
            };
            (
                View::Plan {
                    goal,
                    plan,
                    tasks,
                    more: next_offset.is_some(),
                },
                Some(Binding::Planning(next)),
            )
        }
        Outcome::Review {
            review,
            review_until,
        } => {
            let Preview {
                target,
                goal,
                replacement,
                change,
            } = preview.ok_or(Status::Unavailable)?;
            expires = expires.min(review_until);
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
            };
            (
                View::Preview {
                    target,
                    goal,
                    replacement,
                },
                Some(Binding::Planning(next)),
            )
        }
        Outcome::Applied { revision } => (
            View::Applied {
                revision,
                replay: false,
            },
            None,
        ),
        Outcome::Conflict => (
            View::Conflict {
                current_revision: None,
            },
            None,
        ),
        Outcome::Protected => (View::Protected, None),
        Outcome::Draft { .. } | Outcome::ReviewActivation { .. } => {
            return Err(Status::Unavailable);
        }
    };
    Ok(Projection {
        grant: reply.grant_revision,
        sharing: Some(reply.sharing_revision),
        lifetime: valid_interval(reply.checked_at, expires),
        result,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tasks() -> Bound {
        Bound::Items {
            goal: None,
            tasks: vec![Item {
                alias: "a".repeat(16),
                revision: 42,
                text: "Draft".into(),
                status: "draft".into(),
                editable: true,
                blockable: false,
            }],
            next: None,
        }
    }

    #[test]
    fn listing_does_not_authorize_apply_and_preview_pins_plan_revision() {
        assert!(tasks().action(Command::ConfirmPlan).is_err());
        assert!(
            tasks()
                .action(Command::PreviewTask {
                    index: 0,
                    replacement: None
                })
                .is_err()
        );
        assert!(
            matches!(tasks().action(Command::PreviewTask {index:0,replacement:Some("New task".into())}),
            Ok(Action::Planning(Plan::Preview {change:Change::EditTask {expected:42, id, objective}},Some(_))) if id=="a".repeat(16) && objective=="New task")
        );
    }
}
