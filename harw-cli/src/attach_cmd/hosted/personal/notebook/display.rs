use super::{Action, Chat, NotebookCommand, Reply, Report, Review, Scope};
use harw_tui::hosted::personal::{Command, NoteEditor, OptionRow};
use harwness_sdk::{
    AssistantNoteAuthor, AssistantNoteRow, AssistantScheduleKind as Kind, AssistantScheduleRow,
    AssistantScheduleStatus as Status, AssistantWorkbenchResult as Outcome,
};
use serde_json::json;
use zeroize::Zeroizing;

pub(super) fn option(label: &str, command: Command) -> OptionRow {
    OptionRow {
        label: label.to_owned(),
        command,
        confirmation: None,
    }
}

impl Chat {
    fn note_heading(&self, note: &AssistantNoteRow) -> String {
        let author = match note.author {
            AssistantNoteAuthor::Owner => self.label("personal.notes_owner", "Owner"),
            AssistantNoteAuthor::Assistant => self.label("personal.notes_assistant", "Assistant"),
        };
        let mut parts = vec![
            note.id.clone(),
            format!("v{}", note.revision),
            author.to_owned(),
            note.updated_at.to_string(),
        ];
        if note.archived {
            parts.push(
                self.label("personal.notes_archived_tag", "Archived")
                    .to_owned(),
            );
        }
        if note.pinned {
            parts.push(self.label("personal.notes_pinned", "Pinned").to_owned());
        }
        if note.protected {
            parts.push(self.label("personal.notes_read", "Read only").to_owned());
        }
        parts.join(" · ")
    }

    pub(in super::super) fn schedule_row(&self, row: &AssistantScheduleRow) -> String {
        let kind = match row.kind {
            Kind::Reminder => self.label("personal.schedule_reminder", "Reminder"),
            Kind::Research => self.label("personal.schedule_research", "Research"),
            Kind::SetupHealth => self.label("personal.setup", "Setup"),
            Kind::PersonaAnniversary => {
                self.label("personal.schedule_anniversary", "Persona anniversary")
            }
        };
        let state = match row.status {
            Status::Scheduled => self.label("personal.schedule_scheduled", "Scheduled"),
            Status::Paused => self.label("personal.paused", "Paused"),
            Status::Cancelled => self.label("personal.cancelled", "Cancelled"),
            Status::Finished => self.label("personal.completed", "Completed"),
            Status::Expired => self.label("personal.schedule_expired", "Expired"),
            Status::SourceChanged => self.label("personal.schedule_changed", "Source changed"),
            Status::Revoked => self.label("personal.schedule_revoked", "Revoked"),
        };
        let due = row
            .next_due
            .map_or_else(|| "—".to_owned(), |t| t.to_string());
        let next = self.translated(
            "personal.job_limits",
            "Due {due} · Expires {expiry}",
            &[("due", &due), ("expiry", &row.expires_at.to_string())],
        );
        let runs = self.label("personal.schedule_runs", "Runs");
        let last = row
            .last_run_at
            .map_or_else(|| "—".to_owned(), |t| t.to_string());
        let change = match row.last_change {
            Some(true) => self.label("personal.yes", "Yes"),
            Some(false) => self.label("personal.no", "No"),
            None => self.label("personal.schedule_unavailable", "No comparable observation"),
        };
        format!(
            "{} · v{}  ·  {kind} · {state}\n{next} · {}\n{runs} {} · {last}\n{} · {change}",
            row.id,
            row.revision,
            row.time_zone,
            row.runs,
            self.label("personal.schedule_delta", "Last observed change")
        )
    }

    pub(super) fn notebook_report(
        &self,
        action: &Action,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let heading = if matches!(reply.result, Outcome::Scheduled { .. }) {
            self.label("personal.schedules", "Schedules")
        } else {
            self.label("personal.notebook", "Notebook")
        };
        let mut report = self.report(
            heading,
            json!({
                "sharing_revision":reply.sharing_revision,
                "grant_revision":reply.grant_revision,"writable":reply.writable,
                "checked_at":reply.checked_at,"expires_at":reply.expires_at,
                "result":reply.result,
            }),
        )?;
        let data = &mut report.json["data"];
        let view = &mut report.view;
        let follow = review.token(context, Scope::Read)?;
        let grant = if reply.writable {
            self.label("personal.notes_access", "Editing allowed")
        } else {
            self.label("personal.notes_read", "Read only")
        };
        view.status = format!("{grant} · v{} · Ctrl+N · Ctrl+T", reply.sharing_revision);
        match &reply.result {
            Outcome::Notes { rows, next_offset } => {
                let Action::List {
                    query, archived, ..
                } = action
                else {
                    return Err(super::CHANGED.into());
                };
                if rows.is_empty() {
                    view.rows.push(
                        self.label("personal.notes_empty", "No matching items")
                            .to_owned(),
                    );
                }
                for row in rows {
                    let heading = self.note_heading(row);
                    let excerpt = row.title.as_deref().unwrap_or(&row.excerpt);
                    view.rows.push(format!("{heading}\n{excerpt}"));
                    view.options.push(option(
                        &format!(
                            "{} · {}",
                            self.label("personal.notes_open", "Open note"),
                            row.id
                        ),
                        Command::Notebook(NotebookCommand::Get {
                            id: row.id.clone(),
                            review: Some(follow.clone()),
                        }),
                    ));
                }
                if let Some(offset) = next_offset {
                    data["page_review"] = json!(follow);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {follow}"));
                    view.options.push(option(
                        self.label("personal.notes_next", "Next page"),
                        Command::Notebook(NotebookCommand::List {
                            query: Zeroizing::new(query.clone()),
                            archived: *archived,
                            offset: *offset,
                            review: Some(follow.clone()),
                        }),
                    ));
                }
                view.options.push(option(
                    self.label("personal.notes_find", "Search notes"),
                    Command::EditNote(NoteEditor::Search {
                        archived: *archived,
                        review: follow.clone(),
                    }),
                ));
                let label = if *archived {
                    self.label("personal.notes_active", "Active notes only")
                } else {
                    self.label("personal.notes_archived", "Include archived notes")
                };
                view.options.push(option(
                    label,
                    Command::Notebook(NotebookCommand::List {
                        query: Zeroizing::new(query.clone()),
                        archived: !*archived,
                        offset: 0,
                        review: Some(follow),
                    }),
                ));
                if reply.writable {
                    let token = review.token(context, Scope::Create)?;
                    data["create_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("save --id ID --revision 0 --review {token}"));
                    view.options.push(option(
                        self.label("personal.notes_new", "New note"),
                        Command::EditNote(NoteEditor::Create { review: token }),
                    ));
                }
            }
            Outcome::Note { note, text } => {
                view.rows.push(self.note_heading(note));
                if let Some(title) = &note.title {
                    view.rows.push(title.clone());
                }
                view.rows.push(text.clone());
                let id = &note.id;
                let expected = note.revision;
                if !note.protected
                    && !note.archived
                    && note.author == AssistantNoteAuthor::Owner
                    && text.len() <= harw_protocol::uia::ASSISTANT_REMINDER_BYTES
                {
                    view.options.push(option(
                        self.label("personal.schedule_new", "Remind me about this note"),
                        Command::Scheduling {
                            action: harwness_sdk::AssistantSchedulingAction::Inspect { offset: 0 },
                            review: None,
                            source: Some(harw_tui::hosted::personal::ReminderSource {
                                note: id.clone(),
                                revision: expected,
                                review: review.token(context, Scope::Note(id, expected))?,
                            }),
                        },
                    ));
                }
                if note.protected {
                    view.rows.push(
                        self.label(
                            "personal.notes_protected",
                            "Protected note · Use the local owner controls.",
                        )
                        .to_owned(),
                    );
                } else if reply.writable {
                    let token = review.token(context, Scope::Note(id, expected))?;
                    data["review"] = json!(token);
                    report.cli_notes.push(format!(
                        "save / delete --id {id} --revision {expected} --review {token}"
                    ));
                    view.options.push(option(
                        self.label("personal.notes_edit", "Edit text"),
                        Command::EditNote(NoteEditor::Replace {
                            id: id.clone(),
                            expected,
                            text: Zeroizing::new(text.clone()),
                            review: token.clone(),
                        }),
                    ));
                    let question=self.translated("personal.notes_delete_prompt","Permanently delete note {id} and all its revisions? Current revision {revision}.", &[("id",id),("revision",&expected.to_string())]);
                    view.options.push(OptionRow {
                        label: self
                            .label("personal.notes_remove", "Delete note")
                            .to_owned(),
                        command: Command::Notebook(NotebookCommand::Delete {
                            id: id.clone(),
                            expected,
                            review: token,
                        }),
                        confirmation: Some(format!("{question}\n\n{text}")),
                    });
                }
            }
            Outcome::Saved {
                id,
                revision,
                current_revision,
                replay,
                deleted,
            } => {
                let action = if *replay {
                    self.label("personal.notes_replayed", "Earlier change already recorded")
                } else if *deleted {
                    self.label("personal.notes_deleted", "Note deleted")
                } else {
                    self.label("personal.notes_saved", "Note saved")
                };
                view.rows.push(format!("{action} · {id} · v{revision}"));
                view.rows.push(format!(
                    "{} · v{current_revision}",
                    self.label("personal.current", "Current")
                ));
                if *deleted && *replay {
                    view.rows.push(
                        self.label("personal.notes_deleted", "Note deleted")
                            .to_owned(),
                    );
                }
                if !*deleted {
                    view.options.push(option(
                        self.label("personal.notes_open", "Open note"),
                        Command::Notebook(NotebookCommand::Get {
                            id: id.clone(),
                            review: Some(follow),
                        }),
                    ));
                }
            }
            Outcome::Conflict {
                id,
                current_revision,
            } => {
                view.rows.push(
                    self.label(
                        "personal.notes_conflict",
                        "Revision conflict. Reopen the note before changing it.",
                    )
                    .to_owned(),
                );
                if let Some(revision) = current_revision {
                    view.rows.push(format!("{id} · v{revision}"));
                    view.options.push(option(
                        self.label("personal.notes_open", "Open note"),
                        Command::Notebook(NotebookCommand::Get {
                            id: id.clone(),
                            review: Some(follow),
                        }),
                    ));
                }
            }
            Outcome::Protected { id } => {
                view.rows.push(format!(
                    "{id} · {}",
                    self.label(
                        "personal.notes_protected",
                        "Protected note · Use the local owner controls."
                    )
                ));
            }
            Outcome::Scheduled { rows, next_offset } => {
                view.options.push(option(
                    self.label("personal.schedule_manage", "Manage schedules"),
                    Command::scheduling(),
                ));
                if rows.is_empty() {
                    view.rows.push(
                        self.label("personal.notes_empty", "No matching items")
                            .to_owned(),
                    );
                }
                for row in rows {
                    view.rows.push(self.schedule_row(row));
                    // The runs have their own release, so this is a new read.
                    if row.runs > 0 {
                        view.options.push(option(
                            &format!("{} · {}", self.runs_title(), row.id),
                            Command::Notebook(NotebookCommand::Runs {
                                schedule: row.id.clone(),
                                after: None,
                                review: None,
                            }),
                        ));
                    }
                }
                if let Some(offset) = next_offset {
                    data["page_review"] = json!(follow);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {follow}"));
                    view.options.push(option(
                        self.label("personal.notes_next", "Next page"),
                        Command::Notebook(NotebookCommand::Scheduled {
                            offset: *offset,
                            review: Some(follow),
                        }),
                    ));
                }
            }
        }
        Ok(report)
    }
}
