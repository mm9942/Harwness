//! Showing schedules is a distinct, read-only workbench call. Every edit
//! here requires separate scheduling authority and a fresh server review.
use super::*;
use harwness_sdk::{
    AssistantScheduleKind as Kind, AssistantScheduleStatus as Status,
    AssistantSchedulingReply as Reply, AssistantSchedulingRequest,
    AssistantSchedulingResult as Outcome,
};

fn scope(action: &Schedule) -> Scope<'_> {
    match action {
        Schedule::Inspect { .. } => Scope::Scheduling,
        Schedule::Preview { change } => match change {
            DateChange::Remind { .. } => Scope::ScheduleCreate,
            DateChange::Pause { id, expected }
            | DateChange::Cancel { id, expected }
            | DateChange::Snooze { id, expected, .. } => Scope::ScheduleTarget(id, *expected),
        },
        Schedule::Apply { review, .. } => Scope::ScheduleApply(review),
    }
}

fn upcoming(row: &harwness_sdk::AssistantScheduleRow, busy: &[String], now: Timestamp) -> bool {
    row.expires_at > now
        && !busy.contains(&row.id)
        && matches!(row.status, Status::Scheduled | Status::Paused)
}

impl Chat {
    pub(in super::super) async fn scheduling(
        &mut self,
        action: Schedule,
        token: Option<&str>,
        source: Option<ReminderSource>,
    ) -> Result<Report, String> {
        let mut access = self.review_authority(token, scope(&action))?;
        if let Some(note) = &source {
            if !matches!(action, Schedule::Inspect { offset: 0 }) || token.is_some() {
                return Err(CHANGED.into());
            }
            let owner =
                self.review_authority(Some(&note.review), Scope::Note(&note.note, note.revision))?;
            access.deadline = access.deadline.min(owner.deadline);
        }
        let selected = self.selected()?;
        let request = AssistantSchedulingRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let failure = self.review_failure(request.action.writes());
        let call = self.client.scheduling_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < access.deadline,
        );
        let (reply, start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let expires = match reply.result {
            Outcome::Review { review_until, .. } => review_until.min(reply.expires_at),
            _ => reply.expires_at,
        };
        let review = self
            .reviewed_until(reply.sharing_revision, start, reply.checked_at, expires)
            .map_err(|_| failure)?;
        self.scheduling_report(&request.action, &reply, &access.context, review, source)
    }

    fn scheduling_report(
        &self,
        action: &Schedule,
        reply: &Reply,
        context: &str,
        review: Review,
        source: Option<ReminderSource>,
    ) -> Result<Report, String> {
        let mut report=self.report(self.label("personal.schedule_manage","Manage schedules"),json!({
            "result":reply.result,"grant_revision":reply.grant_revision,"sharing_revision":reply.sharing_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,"writable":reply.writable,
        }))?;
        let pause = self.label("personal.schedule_pause", "Pause");
        let cancel = self.label("personal.schedule_cancel", "Cancel schedule");
        let snooze = self.label("personal.schedule_snooze", "Postpone");
        let remind = self.label("personal.schedule_new", "Remind me about this note");
        match &reply.result {
            Outcome::View {
                rows,
                busy,
                next_offset,
            } => {
                let mut refs = vec![];
                if reply.writable {
                    let token = review.token(context, Scope::ScheduleCreate)?;
                    report.json["data"]["create_review"] = json!(token);
                    report.cli_notes.push(format!(
                        "remind --note ID --note-revision N --review {token}"
                    ));
                    if let Some(note) = source {
                        let label = format!("{remind} · {} · v{}", note.note, note.revision);
                        report.view.rows.push(label.clone());
                        offer(
                            &mut report,
                            label,
                            edit(OwnerEditor::Timing(TimingEditor::Reminder {
                                note: note.note,
                                revision: note.revision,
                                review: token,
                            })),
                            None,
                        );
                    } else {
                        offer(
                            &mut report,
                            self.label("personal.notebook", "Notebook"),
                            Command::Notebook(
                                harw_tui::hosted::personal::NotebookCommand::first_page(),
                            ),
                            None,
                        );
                    }
                }
                if rows.is_empty() {
                    report.view.rows.push(
                        self.label("personal.notes_empty", "No matching items")
                            .into(),
                    );
                }
                for row in rows {
                    let id = &row.id;
                    let expected = row.revision;
                    report.view.rows.push(self.schedule_row(row));
                    if busy.contains(id) {
                        report.view.rows.push(
                            self.label(
                                "personal.schedule_busy",
                                "In progress · Changes unavailable",
                            )
                            .into(),
                        );
                        continue;
                    }
                    if !reply.writable || !upcoming(row, busy, reply.checked_at) {
                        continue;
                    }
                    let token = review.token(context, Scope::ScheduleTarget(id, expected))?;
                    let can_pause = row.status == Status::Scheduled;
                    let can_snooze = can_pause
                        && row.kind == Kind::Reminder
                        && row.next_due.is_some_and(|due| due < row.expires_at);
                    refs.push(json!({"id":id,"revision":expected,"review":token,"can_pause":can_pause,"can_snooze":can_snooze,"can_cancel":true}));
                    report
                        .cli_notes
                        .push(format!("--id {id} --revision {expected} --review {token}"));
                    let preview = |change| Command::Scheduling {
                        action: Schedule::Preview { change },
                        review: Some(token.clone()),
                        source: None,
                    };
                    if can_pause {
                        offer(
                            &mut report,
                            format!("{pause} · {id}"),
                            preview(DateChange::Pause {
                                id: id.clone(),
                                expected,
                            }),
                            None,
                        );
                    }
                    offer(
                        &mut report,
                        format!("{cancel} · {id}"),
                        preview(DateChange::Cancel {
                            id: id.clone(),
                            expected,
                        }),
                        None,
                    );
                    if can_snooze {
                        offer(
                            &mut report,
                            format!("{snooze} · {id}"),
                            edit(OwnerEditor::Timing(TimingEditor::Snooze {
                                id: id.clone(),
                                expected,
                                review: token,
                            })),
                            None,
                        );
                    }
                }
                report.json["data"]["targets"] = json!(refs);
                if let Some(offset) = next_offset {
                    let token = review.token(context, Scope::Scheduling)?;
                    report.json["data"]["next_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {token}"));
                    offer(
                        &mut report,
                        self.label("personal.notes_next", "Next page"),
                        Command::Scheduling {
                            action: Schedule::Inspect { offset: *offset },
                            review: Some(token),
                            source: None,
                        },
                        None,
                    );
                }
            }
            Outcome::Review {
                review: confirmation,
                review_until,
                message,
            } => {
                let Schedule::Preview { change } = action else {
                    return Err(CHANGED.into());
                };
                let token = review.token(context, Scope::ScheduleApply(confirmation))?;
                let summary = match change {
                    DateChange::Pause { id, expected } => format!("{pause} · {id} · v{expected}"),
                    DateChange::Cancel { id, expected } => format!("{cancel} · {id} · v{expected}"),
                    DateChange::Snooze {
                        id,
                        expected,
                        due_at,
                    } => format!("{snooze} · {id} · v{expected}\n{due_at}"),
                    DateChange::Remind {
                        id,
                        note,
                        note_revision,
                        due_at,
                        time_zone,
                        expires_at,
                    } => {
                        let body = message.as_deref().ok_or(CHANGED)?.replace('\t', "⇥");
                        let timing = self.translated(
                            "personal.job_limits",
                            "Due {due} · Expires {expiry}",
                            &[
                                ("due", &due_at.to_string()),
                                ("expiry", &expires_at.to_string()),
                            ],
                        );
                        format!(
                            "{remind} · {id}\n{note} · v{note_revision}\n{timing} · {time_zone}\n\n{body}"
                        )
                    }
                };
                report
                    .view
                    .rows
                    .extend([summary.clone(), review_until.to_string()]);
                report.json["data"]["apply_review"] = json!(token);
                report.json["data"]["change"] = json!(change);
                report.cli_notes.push(format!("Mit denselben Daten bestätigen · --review {token} --confirm {confirmation} --until {review_until}"));
                let apply = self.label("personal.review_apply", "Apply");
                offer(
                    &mut report,
                    apply,
                    Command::Scheduling {
                        action: Schedule::Apply {
                            change: change.clone(),
                            review: confirmation.clone(),
                            review_until: *review_until,
                        },
                        review: Some(token),
                        source: None,
                    },
                    Some(format!("{summary}\n\n{review_until} · {apply}?")),
                );
            }
            Outcome::Applied { row } => report.view.rows.extend([
                self.label("personal.review_done", "Change saved").into(),
                self.schedule_row(row),
            ]),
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
