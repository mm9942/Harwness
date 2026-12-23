//! Exact goal or plan revisions only. No start, stop, approval or immediate
//! status edit: a server preview and a separate human confirmation are required.
//! A draft goal becomes the current goal only after a page with both goals.

use super::*;
use harw_config::UiLanguage;
use harw_tui::i18n::{tr_args_for, tr_for};
use harwness_sdk::{
    AssistantGoalDraftState as Draft, AssistantGoalPriority as Priority, AssistantGoalRow as Goal,
    AssistantPlanningReply as Reply, AssistantPlanningRequest, AssistantPlanningResult as Outcome,
    RemoteCallErrorKind, SdkError,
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
        let mut request = AssistantPlanningRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let writes = request.action.writes();
        let failure = self.review_failure(writes);
        let limit = access.deadline;
        let (reply, start) = loop {
            let call = self.client.planning_if_current(
                &self.selection,
                access.grant,
                access.sharing,
                request.action.clone(),
                || self.store.check().is_ok() && Instant::now() < limit,
            );
            let asks = matches!(
                request.action,
                Plan::InspectAll { .. } | Plan::InspectDraft {}
            );
            // An older host refuses only these two reads this way. No preview
            // and no change is ever sent again.
            let call = async {
                match call.await {
                    Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)) if asks => Ok(None),
                    answer => answer.map(Some),
                }
            };
            let (reply, start) = self.review_reply(&access, writes, call).await?;
            if let Some(reply) = reply {
                break (reply, start);
            }
            let Plan::InspectAll { offset } = request.action else {
                return self.no_goal_drafts();
            };
            request.action = Plan::Inspect { offset };
        };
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

    fn no_goal_drafts(&self) -> Result<Report, String> {
        let mut report = self.report(draft_title(self.language), json!({"state":"not_offered"}))?;
        report.view.rows.push(not_offered(self.language).into());
        offer(
            &mut report,
            self.label("personal.planning", "Goals and plans"),
            Command::planning(),
            None,
        );
        Ok(report)
    }

    /// Both views again. Neither repeats a change.
    fn offer_plan_reads(&self, report: &mut Report) {
        let plans = self.label("personal.planning", "Goals and plans");
        offer(report, plans, Command::planning(), None);
        let draft = draft_title(self.language);
        offer(report, draft, Command::goal_draft(), None);
    }

    /// The edit of all parts of this goal, if the host allows one.
    fn offer_goal_form(&self, report: &mut Report, goal: &Goal, token: &str) {
        if let Some(input) = OwnerEditor::goal(goal, token.to_owned()) {
            let label = self.label("uia_goals.edit", "Edit goal and details");
            offer(report, label, edit(input), None);
        } else if goal.details.as_ref().is_some_and(|row| row.can_edit) {
            report.view.rows.push(
                self.label(
                    "uia_goals.form_unfit",
                    "This form cannot hold all values of the goal. Edit them with another client.",
                )
                .into(),
            );
        }
    }

    /// The one place that offers to apply a previewed change.
    fn offer_confirmation(
        &self,
        report: &mut Report,
        change: &Change,
        (confirmation, review_until): (&str, Timestamp),
        token: String,
        summary: &str,
        hint: &str,
    ) {
        report.view.rows.extend([
            summary.to_owned(),
            hint.to_owned(),
            review_until.to_string(),
        ]);
        report.json["data"]["apply_review"] = json!(token);
        report.json["data"]["change"] = json!(change);
        report.cli_notes.push(format!("Mit denselben Daten bestätigen · --review {token} --confirm {confirmation} --until {review_until}"));
        let apply = self.label("personal.review_apply", "Apply");
        offer(
            report,
            apply,
            Command::Planning {
                action: Plan::Apply {
                    change: change.clone(),
                    review: confirmation.to_owned(),
                    review_until,
                },
                review: Some(token),
            },
            Some(format!("{summary}\n\n{hint}\n\n{apply}?")),
        );
    }

    fn plan_report(
        &self,
        action: &Plan,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let language = self.language;
        let title = if matches!(action, Plan::InspectDraft {}) {
            draft_title(language)
        } else {
            self.label("personal.planning", "Goals and plans")
        };
        let mut report = self.report(title,json!({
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
                    report.view.rows.push(goal_text(language, key, goal));
                    let details = goal.details.as_ref().is_some_and(|row| row.can_edit);
                    if goal.can_edit || goal.can_block || details {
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
                    self.offer_goal_form(&mut report, goal, &token);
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
                            // An older host still gets the question it knows.
                            action: if matches!(action, Plan::InspectAll { .. }) {
                                Plan::InspectAll { offset: *offset }
                            } else {
                                Plan::Inspect { offset: *offset }
                            },
                            review: Some(token),
                        },
                        None,
                    );
                }
                offer(
                    &mut report,
                    draft_title(language),
                    Command::goal_draft(),
                    None,
                );
                report.view.status = format!("{hint} {}", no_effect(language));
            }
            Outcome::Draft {
                state,
                draft,
                current,
                create_expected,
                can_activate,
            } => {
                let (draft, current) = (draft.as_deref(), current.as_deref());
                let sentences = draft_rows(
                    language,
                    *state,
                    draft,
                    current.is_some(),
                    create_expected.is_some(),
                    *can_activate,
                );
                report
                    .view
                    .rows
                    .extend(sentences.into_iter().map(str::to_owned));
                if let Some(expected) = create_expected {
                    let token = review.token(context, Scope::Planning)?;
                    report.json["data"]["create_review"] = json!(token);
                    let create = self.label("uia_goals.create", "Create a draft goal");
                    report
                        .cli_notes
                        .push(format!("{create} · --expected {expected} --review {token}"));
                    offer(
                        &mut report,
                        create,
                        edit(OwnerEditor::NewGoal {
                            expected: *expected,
                            review: token,
                        }),
                        None,
                    );
                }
                if let Some(goal) = draft {
                    let (id, revision) = (&goal.id, goal.revision);
                    let heading = draft_heading(language);
                    let token = review.token(context, Scope::Goal(id, revision))?;
                    report.view.rows.push(goal_text(language, heading, goal));
                    report.json["data"]["targets"] =
                        json!([{"kind":"draft","id":id,"revision":revision,"review":token}]);
                    report.cli_notes.push(format!(
                        "{heading} {id} · --revision {revision} --review {token}"
                    ));
                    self.offer_goal_form(&mut report, goal, &token);
                    if *can_activate {
                        let label =
                            self.label("uia_goals.activate", "Make this draft the current goal");
                        let replaced = current.map_or_else(String::new, |goal| {
                            format!(
                                " --replaces {} --replaced-revision {}",
                                goal.id, goal.revision
                            )
                        });
                        report.cli_notes.push(format!(
                            "{label} · --id {id} --revision {revision}{replaced} --review {token}"
                        ));
                        offer(
                            &mut report,
                            label,
                            Command::Planning {
                                action: Plan::Preview {
                                    change: Change::ActivateGoal {
                                        id: id.clone(),
                                        revision,
                                        replaces: current.map(|goal| goal.id.clone()),
                                        expected: current.map_or(0, |goal| goal.revision),
                                    },
                                },
                                review: Some(token),
                            },
                            None,
                        );
                    }
                }
                if let Some(goal) = current {
                    let heading = current_heading(language);
                    report.view.rows.push(goal_text(language, heading, goal));
                }
                offer(
                    &mut report,
                    self.label("personal.planning", "Goals and plans"),
                    Command::planning(),
                    None,
                );
                report.view.status = no_effect(language).into();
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
                    } => format!(
                        "{key} · {id} · v{expected}\n{}",
                        parts_text(
                            language,
                            statement.as_deref(),
                            *priority,
                            *due_at,
                            criteria.as_deref(),
                            depends_on.as_deref(),
                        )
                    ),
                    Change::CreateGoal {
                        statement,
                        priority,
                        due_at,
                        criteria,
                        depends_on,
                        ..
                    } => format!(
                        "{}\n{}",
                        self.label("uia_goals.create", "Create a draft goal"),
                        parts_text(
                            language,
                            Some(statement),
                            *priority,
                            *due_at,
                            Some(criteria),
                            Some(depends_on),
                        )
                    ),
                    // Its preview shows both goals.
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
                let hint = match change {
                    Change::EditTask { .. } | Change::BlockTask { .. } => hint.to_owned(),
                    _ => format!("{hint}\n{}", no_effect(language)),
                };
                self.offer_confirmation(
                    &mut report,
                    change,
                    (confirmation, *review_until),
                    token,
                    &summary,
                    &hint,
                );
            }
            Outcome::ReviewActivation {
                review: confirmation,
                review_until,
                goal,
                replaces,
            } => {
                let Plan::Preview { change } = action else {
                    return Err(CHANGED.into());
                };
                let token = review.token(context, Scope::PlanningApply(confirmation))?;
                self.offer_confirmation(
                    &mut report,
                    change,
                    (confirmation, *review_until),
                    token,
                    &activation_text(language, goal, replaces.as_deref()),
                    &format!("{hint}\n{}", no_effect(language)),
                );
            }
            Outcome::Applied { revision } => {
                let activated = matches!(
                    action,
                    Plan::Apply {
                        change: Change::ActivateGoal { .. },
                        ..
                    }
                );
                if activated {
                    report.view.rows.extend([
                        tr_args_for(
                            language,
                            "uia_goals.activation_done",
                            "The draft is now the current goal · v{revision}",
                            &[("revision", &revision.to_string())],
                        ),
                        release_ended(language).to_owned(),
                    ]);
                } else {
                    report.view.rows.push(format!(
                        "{} · v{revision}",
                        self.label("personal.review_done", "Change saved")
                    ));
                }
                self.offer_plan_reads(&mut report);
            }
            Outcome::Protected => {
                report.view.rows.push(
                    self.label(
                        "personal.review_denied",
                        "Protected · Local owner review required",
                    )
                    .into(),
                );
                self.offer_plan_reads(&mut report);
            }
            Outcome::Conflict => {
                report.view.rows.push(
                    self.label(
                        "personal.review_changed",
                        "Revision changed. Reopen the current view.",
                    )
                    .into(),
                );
                // A read has no revision of its own that could be out of date.
                if !matches!(action, Plan::Preview { .. } | Plan::Apply { .. }) {
                    report.view.rows.push(
                        self.label(
                            "uia_goals.release_stale",
                            "If this message stays, the project changed after the release. The local owner must confirm the planning release again on the server.",
                        )
                        .into(),
                    );
                }
                self.offer_plan_reads(&mut report);
            }
        }
        Ok(report)
    }
}

fn draft_title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_goals.title", "Own goal draft")
}

fn draft_heading(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_goals.draft", "Draft goal")
}

fn current_heading(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_goals.current", "Current goal")
}

fn not_set(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_goals.not_set", "not set")
}

fn unchanged(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_goals.unchanged", "unchanged")
}

/// Never the words for a server without a draft.
fn not_offered(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_goals.not_offered",
        "Goal drafts are not available on this server. It needs a newer harw version.",
    )
}

fn no_effect(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_goals.no_effect",
        "A goal, a due date or a dependency starts, blocks and finishes nothing.",
    )
}

fn release_ended(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_goals.release_ended",
        "The planning release may have ended with this. The local owner must then confirm it again on the server.",
    )
}

fn terms_text(language: UiLanguage, priority: Option<Priority>, due: Option<Timestamp>) -> String {
    let priority = match priority {
        None => not_set(language),
        Some(Priority::Low) => tr_for(language, "uia_goals.priority_low", "Low"),
        Some(Priority::Normal) => tr_for(language, "uia_goals.priority_normal", "Normal"),
        Some(Priority::High) => tr_for(language, "uia_goals.priority_high", "High"),
    };
    let due = due.map_or_else(|| not_set(language).to_owned(), |due| due.to_string());
    format!(
        "{}: {priority}\n{}: {due}",
        tr_for(language, "uia_goals.priority", "Priority"),
        tr_for(language, "uia_goals.due", "Due date"),
    )
}

/// One row per line. `None` leaves the stored list as it is.
fn list_text(language: UiLanguage, label: &str, rows: Option<&[String]>) -> String {
    match rows {
        None => format!("{label}: {}", unchanged(language)),
        Some([]) => format!("{label}: {}", not_set(language)),
        Some(rows) => rows
            .iter()
            .fold(format!("{label}:"), |text, row| format!("{text}\n- {row}")),
    }
}

fn criteria_text(language: UiLanguage, rows: Option<&[String]>) -> String {
    let label = tr_for(language, "uia_goals.criteria", "Success criteria");
    list_text(language, label, rows)
}

fn dependencies_text(language: UiLanguage, rows: Option<&[String]>) -> String {
    let label = tr_for(language, "uia_goals.dependencies", "Depends on goals");
    list_text(language, label, rows)
}

/// Everything the host reported about a goal. Unreported details are never
/// shown as not set.
fn goal_text(language: UiLanguage, heading: &str, goal: &Goal) -> String {
    let mut lines = vec![
        format!(
            "{heading} · {} · v{} · {}",
            goal.id, goal.revision, goal.status
        ),
        goal.statement.clone(),
    ];
    let Some(details) = &goal.details else {
        lines.push(
            tr_for(
                language,
                "uia_goals.details_missing",
                "This server does not report priority, due date, success criteria and dependencies.",
            )
            .into(),
        );
        return lines.join("\n");
    };
    lines.push(terms_text(language, details.priority, details.due_at));
    lines.push(criteria_text(language, Some(&details.criteria)));
    if usize::from(details.criteria_total) > details.criteria.len() {
        lines.push(tr_args_for(
            language,
            "uia_goals.criteria_more",
            "The first {shown} of {total} are shown.",
            &[
                ("shown", &details.criteria.len().to_string()),
                ("total", &details.criteria_total.to_string()),
            ],
        ));
    }
    lines.push(dependencies_text(language, Some(&details.depends_on)));
    lines.join("\n")
}

/// Every value of an edit or of a new goal.
fn parts_text(
    language: UiLanguage,
    statement: Option<&str>,
    priority: Option<Priority>,
    due: Option<Timestamp>,
    criteria: Option<&[String]>,
    depends_on: Option<&[String]>,
) -> String {
    [
        format!(
            "{}: {}",
            tr_for(language, "uia_goals.text", "Text"),
            statement.unwrap_or(unchanged(language))
        ),
        terms_text(language, priority, due),
        criteria_text(language, criteria),
        dependencies_text(language, depends_on),
    ]
    .join("\n")
}

/// Both goals in full, for the page and for its confirmation.
fn activation_text(language: UiLanguage, goal: &Goal, replaces: Option<&Goal>) -> String {
    let new = tr_for(
        language,
        "uia_goals.activation_new",
        "This draft becomes the current goal:",
    );
    let old = replaces.map_or_else(
        || {
            tr_for(
                language,
                "uia_goals.activation_none",
                "The project has no current goal. No goal is replaced.",
            )
            .to_owned()
        },
        |goal| {
            format!(
                "{}\n{}",
                tr_for(
                    language,
                    "uia_goals.activation_replaces",
                    "It replaces this goal:"
                ),
                goal_text(language, current_heading(language), goal)
            )
        },
    );
    let goal = goal_text(language, draft_heading(language), goal);
    format!("{new}\n{goal}\n\n{old}")
}

/// Where the draft stands and why a step is missing.
fn draft_rows(
    language: UiLanguage,
    state: Draft,
    draft: Option<&Goal>,
    current: bool,
    creates: bool,
    can_activate: bool,
) -> Vec<&'static str> {
    let mut rows = vec![match state {
        Draft::NotReleased => tr_for(
            language,
            "uia_goals.not_released",
            "This release does not include goals. The local owner must confirm the planning release again with --new-plans.",
        ),
        Draft::Empty => tr_for(language, "uia_goals.empty", "There is no draft goal yet."),
        Draft::Open => tr_for(
            language,
            "uia_goals.open",
            "This draft is open. It is not the current goal.",
        ),
        Draft::Activated => tr_for(
            language,
            "uia_goals.activated",
            "The last draft became the current goal.",
        ),
        Draft::Unclear => tr_for(
            language,
            "uia_goals.unclear",
            "A change of the draft was interrupted. Only the local owner can settle this on the server. Do not repeat the change.",
        ),
    }];
    if state == Draft::Activated && !creates {
        rows.push(release_ended(language));
    }
    if matches!(state, Draft::Empty | Draft::Open) && !current && !can_activate {
        rows.push(tr_for(
            language,
            "uia_goals.no_current",
            "No current goal is released to this device.",
        ));
    }
    if state == Draft::Open && !can_activate {
        rows.push(if draft.is_some_and(|goal| !goal.can_edit) {
            tr_for(
                language,
                "uia_goals.text_hidden",
                "The draft cannot become the current goal because its text cannot be shown in full. The local owner must check it on the server.",
            )
        } else {
            tr_for(
                language,
                "uia_goals.goal_not_released",
                "The draft cannot become the current goal now. The project may have a current goal that is not released to this device. The local owner must then release it with --goal.",
            )
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::AssistantGoalDetails;

    const ENGLISH: UiLanguage = UiLanguage::English;

    fn goal(text: &str, details: Option<AssistantGoalDetails>) -> Goal {
        Goal {
            id: "ab".repeat(8),
            revision: 3,
            statement: text.into(),
            status: "draft".into(),
            can_edit: true,
            can_block: false,
            details: details.map(Box::new),
        }
    }

    fn details(
        priority: Option<Priority>,
        criteria: &[&str],
        goals: &[&str],
    ) -> AssistantGoalDetails {
        let rows = |rows: &[&str]| rows.iter().map(|row| (*row).to_owned()).collect::<Vec<_>>();
        AssistantGoalDetails {
            priority,
            due_at: priority.map(|_| Timestamp::UNIX_EPOCH),
            criteria: rows(criteria),
            criteria_total: criteria.len() as u16,
            depends_on: rows(goals),
            can_edit: true,
            can_edit_criteria: true,
            can_edit_dependencies: true,
        }
    }

    #[test]
    fn every_draft_state_has_its_own_sentence() {
        let open = goal("Plant a garden", Some(details(None, &[], &[])));
        let mut sentences = vec![not_offered(ENGLISH)];
        for state in [
            Draft::NotReleased,
            Draft::Empty,
            Draft::Open,
            Draft::Activated,
            Draft::Unclear,
        ] {
            let draft = (state == Draft::Open).then_some(&open);
            let creates = matches!(state, Draft::Empty | Draft::Activated);
            let rows = draft_rows(ENGLISH, state, draft, true, creates, draft.is_some());
            assert_eq!(rows.len(), 1);
            assert!(!sentences.contains(&rows[0]), "{}", rows[0]);
            sentences.extend(rows);
        }
        assert_eq!(sentences.len(), 6);
        // A missing step is explained, and hidden text is another reason than
        // a goal that is not released.
        let blocked = draft_rows(ENGLISH, Draft::Open, Some(&open), false, false, false);
        let hidden = Goal {
            can_edit: false,
            ..open.clone()
        };
        let hidden = draft_rows(ENGLISH, Draft::Open, Some(&hidden), true, false, false);
        assert_ne!(blocked.last(), hidden.last());
        assert_eq!((blocked.len(), hidden.len()), (3, 2));
        // Without a goal in the way nothing is missing.
        let free = draft_rows(ENGLISH, Draft::Open, Some(&open), false, false, true);
        assert_eq!(free.len(), 1);
        let ended = draft_rows(ENGLISH, Draft::Activated, None, false, false, false);
        assert_eq!(ended.last(), Some(&release_ended(ENGLISH)));
    }

    #[test]
    fn unreported_details_never_look_like_values_that_are_not_set() {
        let bare = goal_text(ENGLISH, "Goal", &goal("Plant", None));
        let unset = goal_text(
            ENGLISH,
            "Goal",
            &goal("Plant", Some(details(None, &[], &[]))),
        );
        assert!(!bare.contains(not_set(ENGLISH)));
        assert_eq!(unset.matches(not_set(ENGLISH)).count(), 4);
        let mut long = details(None, &["one"], &[]);
        long.criteria_total = 20;
        let long = goal_text(ENGLISH, "Goal", &goal("Plant", Some(long)));
        assert!(long.contains("The first 1 of 20 are shown."));
    }

    #[test]
    fn a_kept_value_differs_from_a_removed_one() {
        let kept = parts_text(ENGLISH, None, None, None, None, None);
        assert_eq!(kept.matches(unchanged(ENGLISH)).count(), 3);
        // Priority and due date are always complete.
        assert_eq!(kept.matches(not_set(ENGLISH)).count(), 2);
        let emptied = parts_text(ENGLISH, Some("Plant"), None, None, Some(&[]), Some(&[]));
        assert_eq!(emptied.matches(not_set(ENGLISH)).count(), 4);
        assert!(!emptied.contains(unchanged(ENGLISH)));
    }

    #[test]
    fn an_activation_shows_both_goals_in_full() {
        let new = goal(
            "Plant a garden",
            Some(details(
                Some(Priority::High),
                &["Two beds", "One tree"],
                &["g-soil"],
            )),
        );
        let old = goal(
            "Clear the yard",
            Some(details(
                Some(Priority::Low),
                &["No stones"],
                &["g-tools", "g-van"],
            )),
        );
        let text = activation_text(ENGLISH, &new, Some(&old));
        for part in [
            "Plant a garden",
            "High",
            "Two beds",
            "One tree",
            "g-soil",
            "Clear the yard",
            "Low",
            "No stones",
            "g-tools",
            "g-van",
        ] {
            assert!(text.contains(part), "{part}");
        }
        assert_eq!(text.matches("1970-01-01T00:00:00Z").count(), 2);
        let first = activation_text(ENGLISH, &new, None);
        assert!(first.contains("No goal is replaced.") && !first.contains("Clear the yard"));
    }
}
