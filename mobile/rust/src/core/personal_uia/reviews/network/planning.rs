use super::super::{
    MobileGoalDetails, MobileGoalDraftState as DraftState, MobileGoalInput as GoalInput,
    MobileGoalPriority as Priority, MobilePlanningItem as Item, MobilePlanningSummary,
};
use super::{Action, Binding, Command, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantGoalDraftState, AssistantGoalPriority, AssistantGoalRow,
    AssistantPlanningAction as Plan, AssistantPlanningChange as Change, AssistantPlanningReply,
    AssistantPlanningResult as Outcome,
};

pub(super) enum Bound {
    Items {
        goal: Option<Item>,
        tasks: Vec<Item>,
        next: Option<u16>,
        /// Whether the host answered with the details of the goal.
        all: bool,
    },
    Draft {
        draft: Option<Box<Item>>,
        current: Option<Box<Item>>,
        /// None if no draft can be created now. 0 before the first one.
        create_expected: Option<u64>,
        can_activate: bool,
    },
    Reviewed {
        change: Change,
        review: String,
        review_until: jiff::Timestamp,
    },
}

/// What the owner sees again beside the answer to a preview.
pub(super) enum Preview {
    Row {
        target: Item,
        goal: bool,
        replacement: Option<String>,
        change: Change,
    },
    Goal {
        former: Option<Box<Item>>,
        goal: GoalInput,
        current: bool,
        change: Change,
    },
    /// The host shows both goals itself.
    Activation { change: Change },
}

fn ask(change: Change, preview: Preview) -> Action {
    Action::Planning(Plan::Preview { change }, Some(Box::new(preview)))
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
    Ok(ask(
        change.clone(),
        Preview::Row {
            target,
            goal,
            replacement,
            change,
        },
    ))
}

fn due(text: Option<&str>) -> Result<Option<jiff::Timestamp>, Status> {
    text.map(|text| text.parse::<jiff::Timestamp>().map_err(|_| Status::Denied))
        .transpose()
}

/// None if this part stays as it is.
fn changed<T: Clone + PartialEq>(
    wanted: &T,
    shown: &T,
    allowed: bool,
) -> Result<Option<T>, Status> {
    match (wanted == shown, allowed) {
        (true, _) => Ok(None),
        (false, true) => Ok(Some(wanted.clone())),
        (false, false) => Err(Status::Denied),
    }
}

/// Always carries the complete priority and due date, because the host removes
/// what is absent there. It also refuses a change that changes nothing.
fn edit(row: &Item, goal: &GoalInput) -> Result<Change, Status> {
    let shown = row
        .details
        .as_ref()
        .filter(|details| details.can_edit)
        .ok_or(Status::Denied)?;
    let statement = changed(&goal.statement, &row.text, row.editable)?;
    let criteria = changed(&goal.criteria, &shown.criteria, shown.can_edit_criteria)?;
    let depends_on = changed(
        &goal.depends_on,
        &shown.depends_on,
        shown.can_edit_dependencies,
    )?;
    let due_at = due(goal.due_at.as_deref())?;
    if statement.is_none()
        && criteria.is_none()
        && depends_on.is_none()
        && goal.priority == shown.priority
        && due_at == due(shown.due_at.as_deref())?
    {
        return Err(Status::Denied);
    }
    Ok(Change::EditGoalDetails {
        id: row.alias.clone(),
        expected: row.revision,
        statement,
        priority: goal.priority.map(wire_priority),
        due_at,
        criteria,
        depends_on,
    })
}

fn preview_edit(target: Box<Item>, goal: GoalInput, current: bool) -> Result<Action, Status> {
    let change = edit(&target, &goal)?;
    Ok(ask(
        change.clone(),
        Preview::Goal {
            former: Some(target),
            goal,
            current,
            change,
        },
    ))
}

fn preview_create(expected: u64, goal: GoalInput) -> Result<Action, Status> {
    let change = Change::CreateGoal {
        expected,
        statement: goal.statement.clone(),
        priority: goal.priority.map(wire_priority),
        due_at: due(goal.due_at.as_deref())?,
        criteria: goal.criteria.clone(),
        depends_on: goal.depends_on.clone(),
    };
    Ok(ask(
        change.clone(),
        Preview::Goal {
            former: None,
            goal,
            current: false,
            change,
        },
    ))
}

fn preview_activation(draft: &Item, current: Option<&Item>) -> Action {
    let change = Change::ActivateGoal {
        id: draft.alias.clone(),
        revision: draft.revision,
        replaces: current.map(|row| row.alias.clone()),
        expected: current.map_or(0, |row| row.revision),
    };
    ask(change.clone(), Preview::Activation { change })
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        match (self, command) {
            (
                Self::Items {
                    next: Some(offset),
                    all,
                    ..
                },
                Command::Next,
            ) => Ok(Action::Planning(
                if all {
                    Plan::InspectAll { offset }
                } else {
                    Plan::Inspect { offset }
                },
                None,
            )),
            (
                Self::Items {
                    goal: Some(target), ..
                },
                Command::PreviewGoal { replacement },
            ) => preview(target, true, replacement),
            (
                Self::Items {
                    goal: Some(target), ..
                },
                Command::PreviewGoalEdit { goal },
            ) => preview_edit(Box::new(target), goal, true),
            (Self::Items { tasks, .. }, Command::PreviewTask { index, replacement }) => {
                let target = tasks
                    .into_iter()
                    .nth(index as usize)
                    .ok_or(Status::RefreshRequired)?;
                preview(target, false, replacement)
            }
            (
                Self::Draft {
                    draft: Some(target),
                    ..
                },
                Command::PreviewGoalEdit { goal },
            ) => preview_edit(target, goal, false),
            (
                Self::Draft {
                    create_expected: Some(expected),
                    ..
                },
                Command::PreviewGoalCreate { goal },
            ) => preview_create(expected, goal),
            (
                Self::Draft {
                    draft: Some(draft),
                    current,
                    can_activate: true,
                    ..
                },
                Command::PreviewGoalActivate,
            ) => Ok(preview_activation(&draft, current.as_deref())),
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

/// The read that an older host knows instead. Only for the first read of a
/// window, never for a later page, a preview or a change.
pub(super) fn older(action: &Plan) -> Option<Plan> {
    matches!(
        action,
        Plan::InspectAll { offset: 0 } | Plan::InspectDraft {}
    )
    .then_some(Plan::Inspect { offset: 0 })
}

fn wire_priority(priority: Priority) -> AssistantGoalPriority {
    match priority {
        Priority::Low => AssistantGoalPriority::Low,
        Priority::Normal => AssistantGoalPriority::Normal,
        Priority::High => AssistantGoalPriority::High,
    }
}

fn shown_priority(priority: AssistantGoalPriority) -> Priority {
    match priority {
        AssistantGoalPriority::Low => Priority::Low,
        AssistantGoalPriority::Normal => Priority::Normal,
        AssistantGoalPriority::High => Priority::High,
    }
}

fn draft_state(state: AssistantGoalDraftState) -> DraftState {
    match state {
        AssistantGoalDraftState::NotReleased => DraftState::NotReleased,
        AssistantGoalDraftState::Empty => DraftState::Empty,
        AssistantGoalDraftState::Open => DraftState::Open,
        AssistantGoalDraftState::Activated => DraftState::Activated,
        AssistantGoalDraftState::Unclear => DraftState::Unclear,
    }
}

fn goal_item(row: AssistantGoalRow, writable: bool) -> Item {
    Item {
        alias: row.id,
        revision: row.revision,
        text: row.statement,
        status: row.status,
        editable: writable && row.can_edit,
        blockable: writable && row.can_block,
        details: row.details.map(|details| MobileGoalDetails {
            priority: details.priority.map(shown_priority),
            // Exact, because an unchanged date goes back as it came.
            due_at: details.due_at.map(|at| at.to_string()),
            criteria: details.criteria,
            criteria_total: details.criteria_total,
            depends_on: details.depends_on,
            can_edit: writable && details.can_edit,
            can_edit_criteria: writable && details.can_edit_criteria,
            can_edit_dependencies: writable && details.can_edit_dependencies,
        }),
    }
}

/// `asked` is what the visit wanted to know, and `known` whether the host
/// understood it. Without that the reply answers the plain read instead.
pub(super) fn project(
    reply: AssistantPlanningReply,
    asked: &Plan,
    known: bool,
    preview: Option<Box<Preview>>,
) -> Result<Projection, Status> {
    let mut expires = reply.expires_at;
    let writable = reply.writable;
    if !known && matches!(asked, Plan::InspectDraft {}) {
        return Ok(Projection {
            grant: reply.grant_revision,
            sharing: Some(reply.sharing_revision),
            lifetime: valid_interval(reply.checked_at, expires),
            result: View::GoalDraft {
                state: DraftState::Unsupported,
                draft: None,
                current: None,
                can_create: false,
                can_activate: false,
            },
            next: None,
        });
    }
    let (result, next) = match reply.result {
        Outcome::View {
            goal,
            plan,
            tasks,
            next_offset,
        } => {
            let goal = goal.map(|row| goal_item(row, writable));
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
                        editable: writable && row.can_edit,
                        blockable: writable && row.can_block,
                        details: None,
                    })
                })
                .collect::<Result<Vec<_>, Status>>()?;
            let next = Bound::Items {
                goal: goal.clone(),
                tasks: tasks.clone(),
                next: next_offset,
                all: known && matches!(asked, Plan::InspectAll { .. }),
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
        Outcome::Draft {
            state,
            draft,
            current,
            create_expected,
            can_activate,
        } => {
            let draft = draft.map(|row| Box::new(goal_item(*row, writable)));
            let current = current.map(|row| Box::new(goal_item(*row, writable)));
            let next = Bound::Draft {
                draft: draft.clone(),
                current: current.clone(),
                create_expected,
                can_activate,
            };
            (
                View::GoalDraft {
                    state: draft_state(state),
                    draft,
                    current,
                    can_create: create_expected.is_some(),
                    can_activate,
                },
                Some(Binding::Planning(next)),
            )
        }
        Outcome::Review {
            review,
            review_until,
        } => {
            let (view, change) = match *preview.ok_or(Status::Unavailable)? {
                Preview::Row {
                    target,
                    goal,
                    replacement,
                    change,
                } => (
                    View::Preview {
                        target,
                        goal,
                        replacement,
                    },
                    change,
                ),
                Preview::Goal {
                    former,
                    goal,
                    current,
                    change,
                } => (
                    View::GoalPreview {
                        former,
                        goal,
                        current,
                    },
                    change,
                ),
                // Without both goals the owner would confirm it unseen.
                Preview::Activation { .. } => return Err(Status::Unavailable),
            };
            expires = expires.min(review_until);
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
            };
            (view, Some(Binding::Planning(next)))
        }
        Outcome::ReviewActivation {
            review,
            review_until,
            goal,
            replaces,
        } => {
            let Preview::Activation { change } = *preview.ok_or(Status::Unavailable)? else {
                return Err(Status::Unavailable);
            };
            expires = expires.min(review_until);
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
            };
            (
                View::GoalActivation {
                    goal: Box::new(goal_item(*goal, writable)),
                    replaces: replaces.map(|row| Box::new(goal_item(*row, writable))),
                },
                Some(Binding::Planning(next)),
            )
        }
        Outcome::Applied { revision } => {
            let activated = matches!(
                asked,
                Plan::Apply {
                    change: Change::ActivateGoal { .. },
                    ..
                }
            );
            (
                if activated {
                    View::GoalActivated { revision }
                } else {
                    View::Applied {
                        revision,
                        replay: false,
                    }
                },
                None,
            )
        }
        Outcome::Conflict => (
            View::Conflict {
                current_revision: None,
            },
            None,
        ),
        Outcome::Protected => (View::Protected, None),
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
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const DUE: &str = "2031-05-06T07:08:09.123456789Z";
    const DRAFT: &str = "dddddddddddddddd";
    const CURRENT: &str = "cccccccccccccccc";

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
                details: None,
            }],
            next: None,
            all: true,
        }
    }

    fn goal(alias: &str, revision: u64) -> Item {
        Item {
            alias: alias.into(),
            revision,
            text: "Read the book".into(),
            status: "draft".into(),
            editable: true,
            blockable: false,
            details: Some(MobileGoalDetails {
                priority: Some(Priority::High),
                due_at: Some(DUE.into()),
                criteria: vec!["one".into()],
                criteria_total: 1,
                depends_on: vec!["other".into()],
                can_edit: true,
                can_edit_criteria: true,
                can_edit_dependencies: true,
            }),
        }
    }

    fn input() -> GoalInput {
        GoalInput {
            statement: "Read the book".into(),
            priority: Some(Priority::High),
            due_at: Some(DUE.into()),
            criteria: vec!["one".into()],
            depends_on: vec!["other".into()],
        }
    }

    fn items(goal: Item) -> Bound {
        Bound::Items {
            goal: Some(goal),
            tasks: vec![],
            next: None,
            all: true,
        }
    }

    fn draft(current: Option<Item>, can_activate: bool) -> Bound {
        Bound::Draft {
            draft: Some(Box::new(goal(DRAFT, 3))),
            current: current.map(Box::new),
            create_expected: None,
            can_activate,
        }
    }

    fn row(alias: &str, revision: u64) -> Value {
        json!({
            "id": alias, "revision": revision, "statement": "Read the book",
            "status": "draft", "can_edit": true, "can_block": false,
            "details": {
                "priority": "high", "due_at": DUE, "criteria": ["one"],
                "criteria_total": 1, "depends_on": ["other"], "can_edit": true,
                "can_edit_criteria": true, "can_edit_dependencies": true,
            },
        })
    }

    fn reply(result: Value) -> serde_json::Result<AssistantPlanningReply> {
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "host", "issuer_key_fingerprint": vec![1; 32],
                        "tenant": "home", "user_id": "owner",
                    },
                    "instance_id": "research",
                },
                "coordinator": {
                    "node": "host", "key_fingerprint": vec![2; 32], "epoch": 1,
                },
            },
            "definition": {"id": "research", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1,
            "grant_revision": 1,
            "sharing_revision": 1,
            "checked_at": "1970-01-01T00:00:00Z",
            "expires_at": "1970-01-01T01:00:00Z",
            "writable": true,
            "result": result,
        }))
    }

    /// The change that a preview would ask for.
    fn change(action: Result<Action, Status>) -> Result<(Change, Box<Preview>), Status> {
        match action? {
            Action::Planning(Plan::Preview { change }, Some(preview)) => Ok((change, preview)),
            _ => Err(Status::Unavailable),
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

    #[test]
    fn a_later_page_repeats_the_read_that_the_host_answered() {
        let page = |all| Bound::Items {
            goal: None,
            tasks: vec![],
            next: Some(8),
            all,
        };
        assert!(matches!(
            page(true).action(Command::Next),
            Ok(Action::Planning(Plan::InspectAll { offset: 8 }, None))
        ));
        assert!(matches!(
            page(false).action(Command::Next),
            Ok(Action::Planning(Plan::Inspect { offset: 8 }, None))
        ));
    }

    #[test]
    fn an_edit_always_carries_the_whole_priority_and_the_exact_due_date() -> TestResult {
        let mut wanted = input();
        wanted.statement = "Read two books".into();
        let edited = |wanted: GoalInput| {
            let command = Command::PreviewGoalEdit { goal: wanted };
            change(items(goal(CURRENT, 7)).action(command)).map(|(change, _)| change)
        };
        assert!(matches!(
            edited(wanted.clone()),
            Ok(Change::EditGoalDetails {
                id, expected: 7, statement: Some(text),
                priority: Some(AssistantGoalPriority::High), due_at: Some(at),
                criteria: None, depends_on: None,
            }) if id == CURRENT && text == "Read two books" && at.to_string() == DUE
        ));
        let mut cleared = input();
        cleared.due_at = None;
        assert!(matches!(
            edited(cleared),
            Ok(Change::EditGoalDetails {
                statement: None,
                priority: Some(AssistantGoalPriority::High),
                due_at: None,
                ..
            })
        ));
        assert!(matches!(edited(input()), Err(Status::Denied)));
        wanted.due_at = Some("tomorrow".into());
        assert!(matches!(edited(wanted), Err(Status::Denied)));

        let (_, preview) = change(draft(None, false).action(Command::PreviewGoalEdit {
            goal: GoalInput {
                criteria: vec![],
                ..input()
            },
        }))
        .map_err(|status| format!("{status:?}"))?;
        assert!(matches!(
            *preview,
            Preview::Goal {
                former: Some(_),
                current: false,
                change: Change::EditGoalDetails { criteria: Some(rows), expected: 3, .. },
                ..
            } if rows.is_empty()
        ));
        Ok(())
    }

    fn details(row: &mut Item, change: fn(&mut MobileGoalDetails)) {
        if let Some(details) = &mut row.details {
            change(details);
        }
    }

    #[test]
    fn hidden_parts_and_unreported_details_cannot_be_edited() {
        let refused = |change: fn(&mut Item), wanted: fn(&mut GoalInput)| {
            let mut row = goal(CURRENT, 7);
            change(&mut row);
            let mut goal = input();
            wanted(&mut goal);
            matches!(
                items(row).action(Command::PreviewGoalEdit { goal }),
                Err(Status::Denied)
            )
        };
        assert!(refused(
            |row| row.editable = false,
            |goal| goal.statement = "new".into()
        ));
        assert!(refused(
            |row| details(row, |details| details.can_edit_criteria = false),
            |goal| goal.criteria.push("two".into())
        ));
        assert!(refused(
            |row| details(row, |details| details.can_edit_dependencies = false),
            |goal| goal.depends_on.clear()
        ));
        assert!(refused(
            |row| details(row, |details| details.can_edit = false),
            |goal| goal.priority = None
        ));
        assert!(refused(
            |row| row.details = None,
            |goal| goal.statement = "new".into()
        ));
        // A locked part that stays the same does not lock the others.
        assert!(!refused(
            |row| row.editable = false,
            |goal| goal.priority = None
        ));
    }

    #[test]
    fn a_draft_is_created_only_where_the_host_offers_it() {
        let page = |create_expected| Bound::Draft {
            draft: None,
            current: None,
            create_expected,
            can_activate: false,
        };
        let create = || Command::PreviewGoalCreate { goal: input() };
        assert!(matches!(
            change(page(Some(0)).action(create())),
            Ok((Change::CreateGoal {
                expected: 0, statement, priority: Some(AssistantGoalPriority::High),
                due_at: Some(_), criteria, depends_on,
            }, preview)) if statement == "Read the book" && criteria == ["one"]
                && depends_on == ["other"]
                && matches!(*preview, Preview::Goal { former: None, current: false, .. })
        ));
        for refused in [
            page(None).action(create()),
            items(goal(CURRENT, 7)).action(create()),
            items(goal(CURRENT, 7)).action(Command::PreviewGoalActivate),
            page(Some(0)).action(Command::PreviewGoalActivate),
            page(Some(0)).action(Command::ConfirmPlan),
        ] {
            assert!(matches!(refused, Err(Status::RefreshRequired)));
        }
    }

    #[test]
    fn an_activation_pins_the_draft_and_the_replaced_goal() {
        let activate = |bound: Bound| change(bound.action(Command::PreviewGoalActivate));
        assert!(matches!(
            activate(draft(Some(goal(CURRENT, 7)), true)),
            Ok((Change::ActivateGoal { id, revision: 3, replaces: Some(other), expected: 7 }, _))
                if id == DRAFT && other == CURRENT
        ));
        assert!(matches!(
            activate(draft(None, true)),
            Ok((
                Change::ActivateGoal {
                    revision: 3,
                    replaces: None,
                    expected: 0,
                    ..
                },
                _
            ))
        ));
        assert!(matches!(
            activate(draft(Some(goal(CURRENT, 7)), false)),
            Err(Status::RefreshRequired)
        ));
    }

    #[test]
    fn only_a_first_read_has_an_older_form() {
        for action in [Plan::InspectAll { offset: 0 }, Plan::InspectDraft {}] {
            assert!(matches!(older(&action), Some(Plan::Inspect { offset: 0 })));
        }
        let change = Change::BlockGoal {
            id: CURRENT.into(),
            expected: 7,
        };
        for action in [
            Plan::Inspect { offset: 0 },
            Plan::InspectAll { offset: 8 },
            Plan::Preview {
                change: change.clone(),
            },
            Plan::Apply {
                change,
                review: "ab".repeat(32),
                review_until: jiff::Timestamp::UNIX_EPOCH,
            },
        ] {
            assert!(older(&action).is_none());
        }
    }

    #[test]
    fn an_older_host_is_never_reported_as_having_no_draft() -> TestResult {
        let mut plain = row(CURRENT, 7);
        if let Some(fields) = plain.as_object_mut() {
            fields.remove("details");
        }
        let view = json!({
            "kind": "view", "goal": plain, "plan": null, "tasks": [], "next_offset": null,
        });
        for result in [view.clone(), json!({"kind": "conflict"})] {
            let page = project(reply(result)?, &Plan::InspectDraft {}, false, None)
                .map_err(|status| format!("{status:?}"))?;
            assert!(page.next.is_none());
            assert!(matches!(
                page.result,
                View::GoalDraft {
                    state: DraftState::Unsupported,
                    draft: None,
                    current: None,
                    can_create: false,
                    can_activate: false,
                }
            ));
        }
        // The same answer in the planning window reports no details.
        let page = project(reply(view)?, &Plan::InspectAll { offset: 0 }, false, None)
            .map_err(|status| format!("{status:?}"))?;
        assert!(matches!(
            page.next,
            Some(Binding::Planning(Bound::Items { all: false, .. }))
        ));
        assert!(matches!(
            page.result,
            View::Plan { goal: Some(goal), .. } if goal.details.is_none()
        ));

        for (state, shown, expected) in [
            ("not_released", DraftState::NotReleased, None),
            ("empty", DraftState::Empty, Some(0_u64)),
            ("open", DraftState::Open, None),
            ("activated", DraftState::Activated, Some(4)),
            ("unclear", DraftState::Unclear, None),
        ] {
            let mut result = json!({"kind": "draft", "state": state, "can_activate": false});
            if let Some(expected) = expected {
                result["create_expected"] = json!(expected);
            }
            if state == "open" {
                result["draft"] = row(DRAFT, 3);
            }
            let page = project(reply(result)?, &Plan::InspectDraft {}, true, None)
                .map_err(|status| format!("{status:?}"))?;
            assert!(matches!(
                page.result,
                View::GoalDraft { state, draft, can_create, .. }
                    if state == shown && can_create == expected.is_some()
                        && draft.is_some() == (shown == DraftState::Open)
            ));
            assert!(matches!(
                page.next,
                Some(Binding::Planning(Bound::Draft { create_expected, .. }))
                    if create_expected == expected
            ));
        }
        Ok(())
    }

    #[test]
    fn an_activation_is_confirmed_only_after_both_goals_were_shown() -> TestResult {
        let review = "ab".repeat(32);
        let until: jiff::Timestamp = "1970-01-01T00:01:00Z".parse()?;
        let asked = || {
            change(draft(Some(goal(CURRENT, 7)), true).action(Command::PreviewGoalActivate))
                .map_err(|status| format!("{status:?}"))
        };
        let (change, preview) = asked()?;
        let action = Plan::Preview {
            change: change.clone(),
        };
        let both = json!({
            "kind": "review_activation", "review": review, "review_until": until,
            "goal": row(DRAFT, 3), "replaces": row(CURRENT, 7),
        });
        assert!(project(reply(both.clone())?, &action, true, None).is_err());
        let page = project(reply(both)?, &action, true, Some(preview))
            .map_err(|status| format!("{status:?}"))?;
        assert_eq!(page.lifetime, 59_999);
        assert!(matches!(
            page.result,
            View::GoalActivation { goal, replaces: Some(former) }
                if goal.alias == DRAFT && goal.details.is_some()
                    && former.alias == CURRENT && former.details.is_some()
        ));
        let Some(Binding::Planning(bound)) = page.next else {
            return Err("the confirmation is missing".into());
        };
        let Ok(Action::Planning(apply, None)) = bound.action(Command::ConfirmPlan) else {
            return Err("the confirmation was refused".into());
        };
        assert!(
            apply
                == Plan::Apply {
                    change,
                    review: review.clone(),
                    review_until: until,
                }
        );

        // One goal alone is not enough for this change.
        let plain = json!({"kind": "review", "review": review, "review_until": until});
        assert!(project(reply(plain)?, &action, true, Some(asked()?.1)).is_err());

        let applied = || reply(json!({"kind": "applied", "revision": 8}));
        assert!(
            project(applied()?, &apply, true, None).is_ok_and(|page| page.next.is_none()
                && matches!(page.result, View::GoalActivated { revision: 8 }))
        );
        let created = Plan::Apply {
            change: Change::CreateGoal {
                expected: 7,
                statement: "Read the book".into(),
                priority: None,
                due_at: None,
                criteria: vec![],
                depends_on: vec![],
            },
            review,
            review_until: until,
        };
        assert!(
            project(applied()?, &created, true, None).is_ok_and(|page| matches!(
                page.result,
                View::Applied {
                    revision: 8,
                    replay: false
                }
            ))
        );
        Ok(())
    }
}
