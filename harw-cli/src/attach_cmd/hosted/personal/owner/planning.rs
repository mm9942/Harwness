//! Exact goal or plan revisions only. No start, stop, approval or immediate
//! status edit: a server preview and a separate human confirmation are required.

use super::*;
use harwness_sdk::{
    AssistantPlanningReply as Reply, AssistantPlanningRequest, AssistantPlanningResult as Outcome,
};
use zeroize::Zeroizing;

fn target_scope(action: &Plan) -> Scope<'_> {
    match action {
        Plan::Inspect { .. } | Plan::InspectAll { .. } | Plan::InspectDraft {} => Scope::Planning,
        Plan::Preview { change } => match change {
            Change::EditGoal { id, expected, .. }
            | Change::EditGoalDetails { id, expected, .. }
            | Change::BlockGoal { id, expected } => Scope::Goal(id, *expected),
            Change::CreateGoal { .. } => Scope::Planning,
            Change::ActivateGoal { id, revision, .. } => Scope::Goal(id, *revision),
            Change::EditTask { id, expected, .. } | Change::BlockTask { id, expected } => {
                Scope::Task(id, *expected)
            }
        },
        Plan::Apply { review, .. } => Scope::PlanningApply(review),
    }
}

impl Chat {
    pub(in super::super) async fn planning(
        &mut self,
        action: Plan,
        token: Option<&str>,
    ) -> Result<Report, String> {
        let access = self.review_authority(token, target_scope(&action))?;
        let selected = self.selected()?;
        let request = AssistantPlanningRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let failure = self.review_failure(request.action.writes());
        let limit = access.deadline;
        let call = self.client.planning_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < limit,
        );
        let (reply, start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let expires = match reply.result {
            Outcome::Review { review_until, .. }
            | Outcome::ReviewActivation { review_until, .. } => review_until.min(reply.expires_at),
            _ => reply.expires_at,
        };
        let review = self
            .reviewed_until(reply.sharing_revision, start, reply.checked_at, expires)
            .map_err(|_| failure)?;
        self.plan_report(&request.action, &reply, &access.context, review)
    }

    fn plan_report(
        &self,
        action: &Plan,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let mut report = self.report(self.label("personal.planning","Goals and plans"),json!({
            "result":reply.result,"grant_revision":reply.grant_revision,"sharing_revision":reply.sharing_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,"writable":reply.writable,
        }))?;
        let key = self.label("personal.plan_goal", "Goal");
        let task_key = self.label("personal.plan_task", "Task");
        let block = self.label("personal.plan_block", "Mark blocked");
        let edit_text = self.label("personal.notes_edit", "Edit text");
        let hint = self.label(
            "personal.plan_hint",
            "Changing the status does not launch or stop a worker.",
        );
        match &reply.result {
            Outcome::View {
                goal,
                plan,
                tasks,
                next_offset,
            } => {
                let mut refs = vec![];
                if let Some(goal) = goal {
                    let id = &goal.id;
                    let expected = goal.revision;
                    let token = review.token(context, Scope::Goal(id, expected))?;
                    report.view.rows.push(format!(
                        "{key} · {id} · v{expected} · {}\n{}",
                        goal.status, goal.statement
                    ));
                    if goal.can_edit || goal.can_block {
                        refs.push(
                            json!({"kind":"goal","id":id,"revision":expected,"review":token}),
                        );
                        report.cli_notes.push(format!(
                            "{key} {id} · --revision {expected} --review {token}"
                        ));
                    }
                    if goal.can_edit {
                        offer(
                            &mut report,
                            format!("{key} · {edit_text}"),
                            edit(OwnerEditor::Goal {
                                id: id.clone(),
                                expected,
                                text: Zeroizing::new(goal.statement.clone()),
                                review: token.clone(),
                            }),
                            None,
                        );
                    }
                    if goal.can_block {
                        offer(
                            &mut report,
                            format!("{key} · {block}"),
                            Command::Planning {
                                action: Plan::Preview {
                                    change: Change::BlockGoal {
                                        id: id.clone(),
                                        expected,
                                    },
                                },
                                review: Some(token),
                            },
                            None,
                        );
                    }
                }
                if let Some(plan) = plan {
                    report.view.rows.push(format!(
                        "Plan · {} · v{} · {}/{}\n{}",
                        plan.id, plan.revision, plan.completed, plan.total, plan.statement
                    ));
                    for task in tasks {
                        let id = &task.id;
                        let expected = plan.revision;
                        let token = review.token(context, Scope::Task(id, expected))?;
                        report.view.rows.push(format!(
                            "{task_key} · {id} · {}\n{}",
                            task.status, task.objective
                        ));
                        if task.can_edit || task.can_block {
                            refs.push(
                                json!({"kind":"task","id":id,"revision":expected,"review":token}),
                            );
                            report.cli_notes.push(format!(
                                "{task_key} {id} · --revision {expected} --review {token}"
                            ));
                        }
                        if task.can_edit {
                            offer(
                                &mut report,
                                format!("{id} · {edit_text}"),
                                edit(OwnerEditor::Task {
                                    id: id.clone(),
                                    expected,
                                    text: Zeroizing::new(task.objective.clone()),
                                    review: token.clone(),
                                }),
                                None,
                            );
                        }
                        if task.can_block {
                            offer(
                                &mut report,
                                format!("{id} · {block}"),
                                Command::Planning {
                                    action: Plan::Preview {
                                        change: Change::BlockTask {
                                            id: id.clone(),
                                            expected,
                                        },
                                    },
                                    review: Some(token),
                                },
                                None,
                            );
                        }
                    }
                }
                report.json["data"]["targets"] = json!(refs);
                if let Some(offset) = next_offset {
                    let token = review.token(context, Scope::Planning)?;
                    report.json["data"]["next_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {token}"));
                    offer(
                        &mut report,
                        self.label("personal.notes_next", "Next page"),
                        Command::Planning {
                            action: Plan::Inspect { offset: *offset },
                            review: Some(token),
                        },
                        None,
                    );
                }
                report.view.status = hint.into();
            }
            Outcome::Review {
                review: confirmation,
                review_until,
            } => {
                let Plan::Preview { change } = action else {
                    return Err(CHANGED.into());
                };
                let token = review.token(context, Scope::PlanningApply(confirmation))?;
                let summary = match change {
                    Change::EditGoal {
                        id,
                        expected,
                        statement,
                    } => format!("{key} · {id} · v{expected}\n{statement}"),
                    Change::EditGoalDetails {
                        id,
                        expected,
                        statement,
                        priority,
                        due_at,
                        criteria,
                        depends_on,
                    } => {
                        let mut lines = vec![format!("{key} · {id} · v{expected}")];
                        lines.extend(statement.clone());
                        lines.push(
                            json!({
                                "priority": priority, "due_at": due_at,
                                "criteria": criteria, "depends_on": depends_on,
                            })
                            .to_string(),
                        );
                        lines.join("\n")
                    }
                    Change::CreateGoal {
                        statement,
                        priority,
                        due_at,
                        criteria,
                        depends_on,
                        ..
                    } => format!(
                        "{key}\n{statement}\n{}",
                        json!({
                            "priority": priority, "due_at": due_at,
                            "criteria": criteria, "depends_on": depends_on,
                        })
                    ),
                    Change::ActivateGoal { .. } => return Err(CHANGED.into()),
                    Change::EditTask {
                        id,
                        expected,
                        objective,
                    } => format!("{task_key} · {id} · v{expected}\n{objective}"),
                    Change::BlockGoal { id, expected } => {
                        format!("{key} · {id} · v{expected} · {block}")
                    }
                    Change::BlockTask { id, expected } => {
                        format!("{task_key} · {id} · v{expected} · {block}")
                    }
                };
                report.view.rows.extend([
                    summary.clone(),
                    hint.to_owned(),
                    review_until.to_string(),
                ]);
                report.json["data"]["apply_review"] = json!(token);
                report.json["data"]["change"] = json!(change);
                report.cli_notes.push(format!("Mit denselben Daten bestätigen · --review {token} --confirm {confirmation} --until {review_until}"));
                let apply = self.label("personal.review_apply", "Apply");
                offer(
                    &mut report,
                    apply,
                    Command::Planning {
                        action: Plan::Apply {
                            change: change.clone(),
                            review: confirmation.clone(),
                            review_until: *review_until,
                        },
                        review: Some(token),
                    },
                    Some(format!("{summary}\n\n{hint}\n\n{apply}?")),
                );
            }
            Outcome::Applied { revision } => report.view.rows.push(format!(
                "{} · v{revision}",
                self.label("personal.review_done", "Change saved")
            )),
            Outcome::Draft { .. } | Outcome::ReviewActivation { .. } => {
                return Err(CHANGED.into());
            }
            Outcome::Protected => report.view.rows.push(
                self.label(
                    "personal.review_denied",
                    "Protected · Local owner review required",
                )
                .into(),
            ),
            Outcome::Conflict => report.view.rows.push(
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
        }
        Ok(report)
    }
}
