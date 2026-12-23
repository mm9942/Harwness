//! Complete notes with title, tags, checklist and linked schedules. The host
//! reviews every change before a separate apply repeats it. A lost answer is
//! never repeated here, and only a first read may leave this route.

use std::{num::NonZeroU64, time::Instant};

use harw_protocol::channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES;
use harw_tui::hosted::personal::{
    Command, FullNote, NoteEditor, NotebookCommand, OptionRow, ReminderSource, format_note,
};
use harwness_sdk::{
    ASSISTANT_REMINDER_BYTES, AssistantAutomationKind as Kind, AssistantAutomationStatus as Status,
    AssistantLinkedSchedule, AssistantNoteAuthor, AssistantNoteContent, AssistantNoteLink,
    AssistantNoteLinkKind as LinkKind, AssistantNoteLinkState as LinkState, AssistantNoteRelation,
    AssistantNoteRelationKind, AssistantNotebook2Action as Action,
    AssistantNotebook2Change as Change, AssistantNotebook2Edit as Edit,
    AssistantNotebook2Reply as Reply, AssistantNotebook2Request,
    AssistantNotebook2Result as Outcome, AssistantNotebook2Row, AssistantScheduleChoice as Choice,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde_json::json;
use zeroize::Zeroizing;

use super::{
    CHANGED, Capability, Chat, Report, UNAVAILABLE,
    arguments::{Input, InputEdit},
    digest,
    display::option,
    review::{self, Review, Scope},
};

/// Marks a review value of this route. The first version cannot parse it.
const ROUTE: &str = "n2.";
/// Request identity, review and frame around one change.
const ENVELOPE_BYTES: usize = 4096;

pub(super) fn token(value: &str) -> bool {
    value.starts_with(ROUTE)
}

fn seal(review: Review, context: &str, scope: Scope<'_>) -> Result<String, String> {
    Ok(format!("{ROUTE}{}", review.token(context, scope)?))
}

/// The apply value stays bound to the change and to the host's own review.
fn change_digest(change: &Change, approval: &str) -> Result<String, String> {
    digest(&("harw.cli.notebook.full/v1", change, approval))
}

/// End of the host review, the review and the local apply value.
fn confirmation(value: &str) -> Result<(Timestamp, String, String), String> {
    let mut fields = value.splitn(3, '.');
    let mut next = || fields.next().ok_or(CHANGED);
    let until =
        Timestamp::from_nanosecond(next()?.parse().map_err(|_| CHANGED)?).map_err(|_| CHANGED)?;
    Ok((until, next()?.to_owned(), next()?.to_owned()))
}

/// The host refused the session for this function, so it holds no complete
/// notebook for this device. A lost connection, a revoked grant or a refused
/// call is never read as a missing function.
fn absent(error: &SdkError) -> bool {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error)) => {
            error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                )
        }
        SdkError::Rollover(RolloverFailure::Unsupported) => true,
        _ => false,
    }
}

/// An older host answers a read it does not know like a malformed request.
fn unknown_read(error: &SdkError) -> bool {
    matches!(error, SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
}

/// One answered request with the start of its validity.
struct Visit {
    action: Action,
    reply: Reply,
    review: Review,
}

impl Chat {
    pub(super) fn full_context(&self) -> Result<String, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        review::context(self, self.permissions.as_ref().ok_or(UNAVAILABLE)?)
    }

    /// The sharing revision of a valid review. The view ends with it.
    fn full_verify(
        &mut self,
        context: &str,
        value: &str,
        scope: Scope<'_>,
    ) -> Result<NonZeroU64, String> {
        let (sharing, until) = Review::verify(
            value.strip_prefix(ROUTE).ok_or(CHANGED)?,
            context,
            scope,
            self.permissions.as_ref().ok_or(UNAVAILABLE)?.checked_at,
            self.permission_start.ok_or(CHANGED)?,
        )?;
        self.valid_until = Some(self.valid_until.map_or(until, |other| other.min(until)));
        Ok(sharing)
    }

    /// None if a first read found no complete notebook for the notes.
    pub(super) async fn full_first(
        &mut self,
        query: String,
        archived: bool,
        id: Option<String>,
    ) -> Result<Option<Report>, String> {
        let context = self.full_context()?;
        let list = Action::List {
            query,
            archived,
            offset: 0,
        };
        let Some(mut visit) = self.full_visit(None, list).await? else {
            return Ok(None);
        };
        if let Some(id) = id {
            // A single note is only readable under a known sharing revision.
            let sharing = visit.reply.sharing_revision;
            visit = self
                .full_visit(Some(sharing), Action::Get { id })
                .await?
                .ok_or(UNAVAILABLE)?;
        }
        self.full_report(&visit, &context).map(Some)
    }

    pub(super) async fn full_note(&mut self, command: FullNote) -> Result<Report, String> {
        let context = self.full_context()?;
        let (action, sharing) = match command {
            FullNote::List {
                query,
                archived,
                offset,
                review,
            } => (
                Action::List {
                    query: query.as_str().to_owned(),
                    archived,
                    offset,
                },
                self.full_verify(&context, &review, Scope::FullRead)?,
            ),
            FullNote::Get { id, review } => {
                let bound = self.full_verify(&context, &review, Scope::FullRead)?;
                (Action::Get { id }, bound)
            }
            FullNote::Related { id, review } => {
                let bound = self.full_verify(&context, &review, Scope::FullRead)?;
                (Action::Relations { id }, bound)
            }
            FullNote::Preview { change, review } => {
                let scope = if change.expected == 0 {
                    Scope::FullCreate
                } else {
                    Scope::FullNote(&change.id, change.expected)
                };
                let bound = self.full_verify(&context, &review, scope)?;
                (Action::Preview { change }, bound)
            }
            FullNote::Apply {
                change,
                approval,
                until,
                review,
            } => {
                let digest = change_digest(&change, &approval)?;
                let scope = Scope::FullApply(&digest, until);
                let bound = self.full_verify(&context, &review, scope)?;
                (
                    Action::Apply {
                        change,
                        review: approval,
                        review_until: until,
                    },
                    bound,
                )
            }
        };
        let visit = self
            .full_visit(Some(sharing), action)
            .await?
            .ok_or(UNAVAILABLE)?;
        self.full_report(&visit, &context)
    }

    /// Without a confirmation the host reviews the change. With it exactly
    /// the reviewed change is applied.
    pub(super) async fn full_change(&mut self, input: Input) -> Result<Report, String> {
        let context = self.full_context()?;
        let scope = if input.expected == 0 {
            Scope::FullCreate
        } else {
            Scope::FullNote(&input.id, input.expected)
        };
        let sharing = self.full_verify(&context, &input.review, scope)?;
        let edit = match input.edit {
            InputEdit::Exact(edit) => edit,
            InputEdit::Text(text) if input.expected == 0 => Edit::Save {
                content: AssistantNoteContent {
                    title: None,
                    text: text.as_str().to_owned(),
                    tags: Vec::new(),
                    checklist: Vec::new(),
                },
            },
            InputEdit::Text(text) => {
                let get = Action::Get {
                    id: input.id.clone(),
                };
                let visit = self
                    .full_visit(Some(sharing), get)
                    .await?
                    .ok_or(UNAVAILABLE)?;
                let Outcome::Note {
                    note, mut content, ..
                } = visit.reply.result
                else {
                    return Err(CHANGED.into());
                };
                if note.revision != input.expected {
                    return Err(self.conflict().into());
                }
                content.text = text.as_str().to_owned();
                Edit::Save { content }
            }
        };
        let change = Change {
            id: input.id,
            expected: input.expected,
            edit,
            schedules: input.schedules,
        };
        let command = match input.confirm {
            None => FullNote::Preview {
                change,
                review: input.review,
            },
            Some(value) => {
                let (until, approval, review) = confirmation(&value)?;
                FullNote::Apply {
                    change,
                    approval,
                    until,
                    review,
                }
            }
        };
        self.full_note(command).await
    }

    fn conflict(&self) -> &'static str {
        self.label(
            "personal.notes_conflict",
            "Revision conflict. Reopen the note before changing it.",
        )
    }

    /// `full_verify` already bound `valid_until` to every review in use.
    async fn full_visit(
        &mut self,
        sharing: Option<NonZeroU64>,
        action: Action,
    ) -> Result<Option<Visit>, String> {
        let presentation = self.require(Capability::ReadConversation)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let request = AssistantNotebook2Request {
            instance: presentation.instance.clone(),
            definition: presentation.definition.clone(),
            config_revision: presentation.config_revision,
            grant_revision: grant,
            sharing_revision: sharing,
            action,
        };
        let fits = match &request.action {
            Action::Preview { change } | Action::Apply { change, .. } => {
                Zeroizing::new(serde_json::to_vec(change).map_err(|_| CHANGED)?).len()
                    <= MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - ENVELOPE_BYTES
            }
            Action::List { .. } | Action::Get { .. } | Action::Relations { .. } => true,
        };
        if !fits || request.validate().is_err() {
            return Err(self
                .label(
                    "personal.notes_full_invalid",
                    "Check the ID and layout. Each checklist line starts with [ ] or [x]. The text after the empty line is required, 16,384 bytes max.",
                )
                .into());
        }
        let deadline = self.valid_until.ok_or(CHANGED)?;
        self.verify().await?;
        self.require_grant(grant)?;
        let start = Instant::now();
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let failure = if request.action.writes() {
            self.label(
                "personal.notes_lost",
                "Change unconfirmed. Reopen the notebook and check the same ID before retrying.",
            )
        } else {
            UNAVAILABLE
        };
        let call = self.client.notebook2_if_current(
            &self.selection,
            grant,
            sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
        {
            Ok(reply) => reply,
            // Nothing was sent and nothing was reviewed yet.
            Err(error)
                if sharing.is_none()
                    && matches!(request.action, Action::List { .. })
                    && absent(&error) =>
            {
                return Ok(None);
            }
            // This says nothing about the references themselves.
            Err(error)
                if matches!(request.action, Action::Relations { .. }) && unknown_read(&error) =>
            {
                return Err(self
                    .label(
                        "personal.notes_link_unsupported",
                        "This server does not offer references between notes.",
                    )
                    .into());
            }
            Err(_) => return Err(failure.into()),
        };
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(grant).map_err(|_| failure)?;
        if Instant::now() >= deadline {
            return Err(failure.into());
        }
        reply.validate_for(&request).map_err(|_| failure)?;
        let expires = match &reply.result {
            Outcome::Review { review_until, .. } => reply.expires_at.min(*review_until),
            _ => reply.expires_at,
        };
        let review =
            Review::at(reply.sharing_revision, reply.checked_at, expires).map_err(|_| failure)?;
        let expiry = review.deadline(start).map_err(|_| failure)?;
        self.valid_until = Some(self.valid_until.map_or(expiry, |other| other.min(expiry)));
        Ok(Some(Visit {
            action: request.action,
            reply,
            review,
        }))
    }

    fn full_heading(&self, note: &AssistantNotebook2Row) -> String {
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
        if note.checklist_total > 0 {
            parts.push(format!("{}/{}", note.checklist_done, note.checklist_total));
        }
        if note.schedules > 0 {
            parts.push(format!(
                "{} {}",
                self.label("personal.schedules", "Schedules"),
                note.schedules
            ));
        }
        match note.link_state {
            Some(LinkState::NeedsReview) => parts.push(
                self.label("personal.notes_link_review", "Linked source changed")
                    .to_owned(),
            ),
            Some(LinkState::Withdrawn) => parts.push(
                self.label("personal.notes_link_gone", "Linked source removed")
                    .to_owned(),
            ),
            Some(LinkState::Current) | None => {}
        }
        if !note.editable {
            parts.push(self.label("personal.notes_read", "Read only").to_owned());
        }
        parts.join(" · ")
    }

    /// Kind and state only. The opaque target of the host is never shown.
    fn link_row(&self, link: &AssistantNoteLink) -> String {
        let kind = match link.kind {
            LinkKind::Memory => self.label("personal.notes_link_memory", "Memory fact"),
            LinkKind::Job => self.label("personal.notes_link_job", "Job"),
            LinkKind::Goal => self.label("personal.notes_link_goal", "Goal"),
            LinkKind::Task => self.label("personal.notes_link_task", "Task"),
            LinkKind::Evidence => self.label("personal.notes_link_evidence", "Research evidence"),
        };
        let state = match (link.state, link.revision, link.current_revision) {
            (LinkState::Withdrawn, ..) => self
                .label("personal.notes_link_withdrawn", "Source removed")
                .to_owned(),
            (LinkState::NeedsReview, Some(linked), Some(current)) => self.translated(
                "personal.notes_link_changed",
                "Source changed, linked revision {linked}, now {current}",
                &[
                    ("linked", linked.to_string().as_str()),
                    ("current", current.to_string().as_str()),
                ],
            ),
            (LinkState::NeedsReview, ..) => self
                .label("personal.notes_link_review", "Linked source changed")
                .to_owned(),
            (LinkState::Current, _, None) => self
                .label(
                    "personal.notes_link_hidden",
                    "Not visible or not checked at the moment",
                )
                .to_owned(),
            (LinkState::Current, ..) => self
                .label("personal.notes_link_current", "Current")
                .to_owned(),
        };
        format!("{kind} · {state}")
    }

    fn relation_row(&self, row: &AssistantNoteRelation) -> String {
        let direction = if row.incoming {
            self.label("personal.notes_link_incoming", "Points here")
        } else {
            self.label("personal.notes_link_outgoing", "Points to")
        };
        let kind = match row.kind {
            AssistantNoteRelationKind::Note => self.label("personal.notes_link_note", "Note"),
            AssistantNoteRelationKind::Topic => {
                self.label("personal.notes_link_topic", "Research topic")
            }
        };
        let mut text = format!("{direction} · {kind} · {}", row.id);
        if row.state == LinkState::NeedsReview {
            text.push_str(" · ");
            text.push_str(self.label("personal.notes_link_review", "Linked source changed"));
        }
        text
    }

    fn linked_row(&self, row: &AssistantLinkedSchedule) -> String {
        let kind = match row.kind {
            Kind::Reminder => self.label("personal.schedule_reminder", "Reminder"),
            Kind::Research => self.label("personal.schedule_research", "Research"),
            Kind::SetupHealth => self.label("personal.setup", "Setup"),
            Kind::PersonaAnniversary => {
                self.label("personal.schedule_anniversary", "Persona anniversary")
            }
            Kind::Briefing => self.label("personal.schedule_briefing", "Briefing"),
            Kind::Reflect => self.label("personal.schedule_reflect", "Reflection"),
            Kind::GoalRevisit => self.label("personal.schedule_revisit", "Goal review"),
            Kind::Survey => self.label("personal.automation_survey", "Topic research"),
        };
        let state = match row.status {
            Status::Scheduled => self.label("personal.schedule_scheduled", "Scheduled"),
            Status::Paused => self.label("personal.paused", "Paused"),
            Status::Cancelled => self.label("personal.cancelled", "Cancelled"),
            Status::Finished => self.label("personal.completed", "Completed"),
            Status::Expired => self.label("personal.schedule_expired", "Expired"),
            Status::SourceChanged => self.label("personal.schedule_changed", "Source changed"),
            Status::SourceForgotten => {
                self.label("personal.schedule_forgotten", "Source forgotten")
            }
            Status::Revoked => self.label("personal.schedule_revoked", "Revoked"),
        };
        let due = row
            .next_due
            .map_or_else(|| "—".to_owned(), |at| at.to_string());
        let mut text = format!("{} · v{} · {kind} · {state} · {due}", row.id, row.revision);
        if row.busy {
            text.push_str(" · ");
            text.push_str(self.label(
                "personal.schedule_busy",
                "In progress · Changes unavailable",
            ));
        }
        text
    }

    fn keep_hint(&self) -> String {
        self.label(
            "personal.notes_keep_hint",
            "Kept schedules use the reviewed text until they end, even if the note is deleted.",
        )
        .to_owned()
    }

    /// What exactly would change, for the preview and its confirmation.
    fn change_text(&self, change: &Change, schedules: &[AssistantLinkedSchedule]) -> String {
        let revision = change.expected.to_string();
        let args = [("id", change.id.as_str()), ("revision", revision.as_str())];
        let mut rows = vec![match &change.edit {
            Edit::Save { content } => {
                let question = self.translated(
                    "personal.notes_save_prompt",
                    "Save note {id} from revision {revision} with this exact text?",
                    &args,
                );
                let body = format_note(content);
                format!("{question}\n\n{}", body.replace('\t', "⇥"))
            }
            Edit::Delete {} => self.translated(
                "personal.notes_delete_prompt",
                "Permanently delete note {id} and all its revisions? Current revision {revision}.",
                &args,
            ),
            Edit::Check { index, done } => {
                let mark = if *done {
                    self.label("personal.notes_tick", "Tick")
                } else {
                    self.label("personal.notes_untick", "Untick")
                };
                format!("{} · v{revision} · {mark} {}", change.id, index + 1)
            }
            Edit::Pin { pinned } => {
                format!("{} · v{revision} · {}", change.id, self.pin_label(*pinned))
            }
            Edit::Archive { archived } => {
                format!(
                    "{} · v{revision} · {}",
                    change.id,
                    self.archive_label(*archived)
                )
            }
            Edit::Link { .. } | Edit::Unlink { .. } | Edit::Remember { .. } | Edit::Task { .. } => {
                format!("{} · v{revision}", change.id)
            }
        }];
        if !schedules.is_empty() {
            rows.push(
                match change.schedules {
                    Some(Choice::Detach) => self.keep_label(),
                    _ => self.stop_label(),
                }
                .to_owned(),
            );
            rows.extend(schedules.iter().map(|row| self.linked_row(row)));
            if change.schedules == Some(Choice::Detach) {
                rows.push(self.keep_hint());
            }
        }
        rows.join("\n")
    }

    fn pin_label(&self, pinned: bool) -> &'static str {
        if pinned {
            self.label("personal.notes_pin", "Pin note")
        } else {
            self.label("personal.notes_unpin", "Unpin note")
        }
    }

    fn archive_label(&self, archived: bool) -> &'static str {
        if archived {
            self.label("personal.notes_archive", "Archive note")
        } else {
            self.label("personal.notes_restore", "Restore from archive")
        }
    }

    fn stop_label(&self) -> &'static str {
        self.label(
            "personal.notes_stop",
            "Stop these schedules with the change",
        )
    }

    fn keep_label(&self) -> &'static str {
        self.label(
            "personal.notes_keep",
            "Keep these schedules with the reviewed text",
        )
    }

    fn open_note(&self, id: &str, review: String) -> OptionRow {
        option(
            self.label("personal.notes_open", "Open note"),
            Command::Notebook(NotebookCommand::Full(FullNote::Get {
                id: id.to_owned(),
                review,
            })),
        )
    }

    fn full_report(&self, visit: &Visit, context: &str) -> Result<Report, String> {
        let Visit {
            action,
            reply,
            review,
        } = visit;
        let review = *review;
        let heading = if matches!(reply.result, Outcome::Review { .. }) {
            self.label("personal.notes_preview", "Review note change")
        } else {
            self.label("personal.notebook", "Notebook")
        };
        let mut report = self.report(
            heading,
            json!({
                "full":true,
                "sharing_revision":reply.sharing_revision,
                "grant_revision":reply.grant_revision,"writable":reply.writable,
                "checked_at":reply.checked_at,"expires_at":reply.expires_at,
                "result":reply.result,
            }),
        )?;
        let follow = seal(review, context, Scope::FullRead)?;
        let grant = if reply.writable {
            self.label("personal.notes_access", "Editing allowed")
        } else {
            self.label("personal.notes_read", "Read only")
        };
        report.view.status = format!("{grant} · v{} · Ctrl+N · Ctrl+T", reply.sharing_revision);
        match (action, &reply.result) {
            (
                Action::List {
                    query, archived, ..
                },
                Outcome::Notes { rows, next_offset },
            ) => {
                let list = |archived, offset| {
                    Command::Notebook(NotebookCommand::Full(FullNote::List {
                        query: Zeroizing::new(query.clone()),
                        archived,
                        offset,
                        review: follow.clone(),
                    }))
                };
                if rows.is_empty() {
                    report.view.rows.push(
                        self.label("personal.notes_empty", "No matching items")
                            .to_owned(),
                    );
                }
                for row in rows {
                    let mut text = self.full_heading(row);
                    text.push('\n');
                    text.push_str(row.title.as_deref().unwrap_or(&row.excerpt));
                    if !row.tags.is_empty() {
                        text.push_str(&format!("\n{}", self.tags(&row.tags)));
                    }
                    report.view.rows.push(text);
                    let mut open = self.open_note(&row.id, follow.clone());
                    open.label = format!("{} · {}", open.label, row.id);
                    report.view.options.push(open);
                }
                if let Some(offset) = next_offset {
                    report.json["data"]["page_review"] = json!(follow);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {follow}"));
                    report.view.options.push(option(
                        self.label("personal.notes_next", "Next page"),
                        list(*archived, *offset),
                    ));
                }
                report.view.options.push(option(
                    self.label("personal.notes_find", "Search notes"),
                    Command::EditNote(NoteEditor::FullSearch {
                        archived: *archived,
                        review: follow.clone(),
                    }),
                ));
                let label = if *archived {
                    self.label("personal.notes_active", "Active notes only")
                } else {
                    self.label("personal.notes_archived", "Include archived notes")
                };
                report.view.options.push(option(label, list(!*archived, 0)));
                if reply.writable {
                    let create = seal(review, context, Scope::FullCreate)?;
                    report.json["data"]["create_review"] = json!(create);
                    report
                        .cli_notes
                        .push(format!("save --id ID --revision 0 --review {create}"));
                    report.view.options.push(option(
                        self.label("personal.notes_new", "New note"),
                        Command::EditNote(NoteEditor::FullCreate { review: create }),
                    ));
                }
            }
            (
                _,
                Outcome::Note {
                    note,
                    content,
                    schedules,
                    links,
                },
            ) => {
                // Even the opaque value of a target stays out of the output.
                if let Some(rows) = report
                    .json
                    .pointer_mut("/data/result/links")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    for row in rows.iter_mut().filter_map(|row| row.as_object_mut()) {
                        row.remove("target");
                    }
                }
                let seals = (review, context, reply.writable);
                self.full_view(&mut report, note, content, (schedules, links), seals)?;
            }
            (
                Action::Relations { .. },
                Outcome::Relations {
                    id,
                    rows,
                    removed,
                    more,
                },
            ) => {
                self.relations(&mut report, (id, rows), (*removed, *more), &follow);
            }
            (
                Action::Preview { change },
                Outcome::Review {
                    review: approval,
                    review_until,
                    schedules,
                },
            ) => {
                let text = self.change_text(change, schedules);
                let digest = change_digest(change, approval)?;
                let apply = seal(review, context, Scope::FullApply(&digest, *review_until))?;
                let confirm = format!("{}.{approval}.{apply}", review_until.as_nanosecond());
                report.json["data"]["confirmation"] = json!(confirm);
                report.cli_notes.push(format!(
                    "Nach Prüfung mit --confirm {confirm} und denselben Daten bestätigen."
                ));
                let ask = !schedules.is_empty()
                    || matches!(change.edit, Edit::Save { .. } | Edit::Delete {});
                report.view.rows.push(text.clone());
                report.view.options.push(OptionRow {
                    label: self.label("personal.review_apply", "Apply").to_owned(),
                    command: Command::Notebook(NotebookCommand::Full(FullNote::Apply {
                        change: change.clone(),
                        approval: approval.clone(),
                        until: *review_until,
                        review: apply,
                    })),
                    confirmation: ask.then_some(text),
                });
                if change.expected > 0 {
                    report.view.options.push(self.open_note(&change.id, follow));
                }
            }
            (
                Action::Preview { change } | Action::Apply { change, .. },
                Outcome::ChoiceRequired { id, schedules },
            ) => {
                report.view.rows.push(
                    self.label(
                        "personal.notes_choice",
                        "This note has active schedules. Nothing was changed. Choose what happens to them.",
                    )
                    .to_owned(),
                );
                report
                    .view
                    .rows
                    .extend(schedules.iter().map(|row| self.linked_row(row)));
                report.view.rows.push(self.keep_hint());
                report
                    .cli_notes
                    .push("--linked cancel / --linked detach".into());
                let edit = seal(review, context, Scope::FullNote(id, change.expected))?;
                for (label, choice) in [
                    (self.stop_label(), Choice::Cancel),
                    (self.keep_label(), Choice::Detach),
                ] {
                    let change = Change {
                        schedules: Some(choice),
                        ..change.clone()
                    };
                    report
                        .view
                        .options
                        .push(option(label, preview(change, edit.clone())));
                }
                report.view.options.push(self.open_note(id, follow));
            }
            (
                _,
                Outcome::Applied {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                    ..
                },
            ) => {
                let label = if *replay {
                    self.label("personal.notes_replayed", "Earlier change already recorded")
                } else if *deleted {
                    self.label("personal.notes_deleted", "Note deleted")
                } else {
                    self.label("personal.notes_saved", "Note saved")
                };
                let rows = &mut report.view.rows;
                rows.push(format!("{label} · {id} · v{revision}"));
                rows.push(format!(
                    "{} · v{current_revision}",
                    self.label("personal.current", "Current")
                ));
                if *deleted && *replay {
                    rows.push(
                        self.label("personal.notes_deleted", "Note deleted")
                            .to_owned(),
                    );
                }
                if !*deleted {
                    report.view.options.push(self.open_note(id, follow));
                }
            }
            (
                _,
                Outcome::Conflict {
                    id,
                    current_revision,
                },
            ) => {
                report.view.rows.push(self.conflict().to_owned());
                if let Some(revision) = current_revision {
                    report.view.rows.push(format!("{id} · v{revision}"));
                    report.view.options.push(self.open_note(id, follow));
                }
            }
            (_, Outcome::Protected { id }) => {
                report.view.rows.push(format!("{id} · {}", self.guarded()));
                report.view.options.push(self.open_note(id, follow));
            }
            _ => return Err(CHANGED.into()),
        }
        Ok(report)
    }

    fn relations(
        &self,
        report: &mut Report,
        (id, found): (&str, &[AssistantNoteRelation]),
        (removed, more): (u16, bool),
        follow: &str,
    ) {
        report.view.rows.push(format!(
            "{} · {id}",
            self.label("personal.notes_link_title", "Links")
        ));
        if found.is_empty() && removed == 0 {
            report.view.rows.push(
                self.label("personal.notes_link_none", "No references")
                    .to_owned(),
            );
        }
        report
            .view
            .rows
            .extend(found.iter().map(|row| self.relation_row(row)));
        if removed > 0 {
            report.view.rows.push(format!(
                "{}: {removed}",
                self.label("personal.notes_link_removed", "Links to deleted notes")
            ));
        }
        if more {
            report.view.rows.push(
                self.label("personal.notes_link_more", "There are more references.")
                    .to_owned(),
            );
        }
        let mut open = self.open_note(id, follow.to_owned());
        open.label = format!("{} · {id}", open.label);
        report.view.options.push(open);
        // Two notes that link to each other appear twice, but open once.
        let mut offered = vec![id];
        for row in found {
            if row.kind != AssistantNoteRelationKind::Note || offered.contains(&row.id.as_str()) {
                continue;
            }
            offered.push(&row.id);
            let mut open = self.open_note(&row.id, follow.to_owned());
            open.label = format!("{} · {}", open.label, row.id);
            report.view.options.push(open);
        }
    }

    fn guarded(&self) -> &'static str {
        self.label(
            "personal.notes_protected",
            "Protected note · Use the local owner controls.",
        )
    }

    fn tags(&self, tags: &[String]) -> String {
        format!(
            "{}: {}",
            self.label("personal.notes_tags", "Tags"),
            tags.join(", ")
        )
    }

    fn full_view(
        &self,
        report: &mut Report,
        note: &AssistantNotebook2Row,
        content: &AssistantNoteContent,
        (schedules, links): (&[AssistantLinkedSchedule], &[AssistantNoteLink]),
        (review, context, writable): (Review, &str, bool),
    ) -> Result<(), String> {
        let rows = &mut report.view.rows;
        rows.push(self.full_heading(note));
        rows.extend(content.title.clone());
        if !content.tags.is_empty() {
            rows.push(self.tags(&content.tags));
        }
        rows.extend(
            content
                .checklist
                .iter()
                .map(|item| format!("[{}] {}", if item.done { 'x' } else { ' ' }, item.text)),
        );
        rows.push(content.text.clone());
        if !schedules.is_empty() {
            rows.push(
                self.label("personal.notes_linked", "Linked schedules")
                    .to_owned(),
            );
            rows.extend(schedules.iter().map(|row| self.linked_row(row)));
        }
        if !links.is_empty() {
            rows.push(self.label("personal.notes_link_title", "Links").to_owned());
            rows.extend(links.iter().map(|link| self.link_row(link)));
        }
        rows.push(
            self.label(
                "personal.notes_link_hint",
                "Links are made on the owner device. There a note can also become a memory fact or a plan task.",
            )
            .to_owned(),
        );
        let (id, expected) = (&note.id, note.revision);
        let follow = seal(review, context, Scope::FullRead)?;
        report.json["data"]["related_review"] = json!(follow);
        report
            .cli_notes
            .push(format!("related --id {id} --review {follow}"));
        report.view.options.push(option(
            self.label("personal.notes_link_related", "Show references"),
            Command::Notebook(NotebookCommand::Full(FullNote::Related {
                id: id.clone(),
                review: follow,
            })),
        ));
        // The reminder review still covers plain notes only.
        if note.author == AssistantNoteAuthor::Owner
            && !note.archived
            && content.title.is_none()
            && content.tags.is_empty()
            && content.checklist.is_empty()
            && schedules.is_empty()
            && (note.editable || !writable)
            && content.text.len() <= ASSISTANT_REMINDER_BYTES
        {
            report.view.options.push(option(
                self.label("personal.schedule_new", "Remind me about this note"),
                Command::Scheduling {
                    action: harwness_sdk::AssistantSchedulingAction::Inspect { offset: 0 },
                    review: None,
                    source: Some(ReminderSource {
                        note: id.clone(),
                        revision: expected,
                        review: review.token(context, Scope::Note(id, expected))?,
                    }),
                },
            ));
        }
        if !note.editable {
            if writable {
                report.view.rows.push(self.guarded().to_owned());
            }
            return Ok(());
        }
        let edit = seal(review, context, Scope::FullNote(id, expected))?;
        report.json["data"]["review"] = json!(edit);
        report.cli_notes.push(format!(
            "save / check / pin / archive / delete --id {id} --revision {expected} --review {edit}"
        ));
        let change = |edit| Change {
            id: id.clone(),
            expected,
            edit,
            schedules: None,
        };
        let options = &mut report.view.options;
        for (index, item) in (0_u16..).zip(&content.checklist) {
            let label = if item.done {
                self.label("personal.notes_untick", "Untick")
            } else {
                self.label("personal.notes_tick", "Tick")
            };
            let done = !item.done;
            options.push(option(
                &format!("{label} · {}", item.text),
                preview(change(Edit::Check { index, done }), edit.clone()),
            ));
        }
        match NoteEditor::replace_full(id.clone(), expected, content.clone(), edit.clone()) {
            Some(editor) => options.push(option(
                self.label("personal.notes_edit", "Edit text"),
                Command::EditNote(editor),
            )),
            None => report.view.rows.push(
                self.label(
                    "personal.notes_cli_edit",
                    "This note cannot be edited here without changing it. Use the command line with --structured.",
                )
                .to_owned(),
            ),
        }
        let options = &mut report.view.options;
        let pinned = !note.pinned;
        options.push(option(
            self.pin_label(pinned),
            preview(change(Edit::Pin { pinned }), edit.clone()),
        ));
        let archived = !note.archived;
        options.push(option(
            self.archive_label(archived),
            preview(change(Edit::Archive { archived }), edit.clone()),
        ));
        options.push(option(
            self.label("personal.notes_remove", "Delete note"),
            preview(change(Edit::Delete {}), edit),
        ));
        Ok(())
    }
}

fn preview(change: Change, review: String) -> Command {
    Command::Notebook(NotebookCommand::Full(FullNote::Preview { change, review }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn change(schedules: Option<Choice>) -> Change {
        Change {
            id: "trip".into(),
            expected: 1,
            edit: Edit::Pin { pinned: true },
            schedules,
        }
    }

    #[test]
    fn a_review_value_never_crosses_between_the_notebook_versions() -> TestResult {
        let checked = Timestamp::from_second(10)?;
        let review = Review::at(NonZeroU64::MIN, checked, Timestamp::from_second(30)?)?;
        let scope = Scope::FullNote("trip", 1);
        let full = seal(review, "alice", scope)?;
        let first = review.token("alice", scope)?;
        assert!(token(&full) && !token(&first));
        assert!(Review::verify(&full, "alice", scope, checked, Instant::now()).is_err());
        let inner = full.strip_prefix(ROUTE).ok_or("route")?;
        assert!(Review::verify(inner, "alice", scope, checked, Instant::now()).is_ok());
        Ok(())
    }

    #[test]
    fn a_confirmation_names_one_exact_change_and_host_review() -> TestResult {
        let approval = "ab".repeat(32);
        let until = Timestamp::from_second(30)?.checked_add(SignedDuration::from_nanos(7))?;
        let value = format!("{}.{approval}.n2.1.2.3.proof", until.as_nanosecond());
        assert_eq!(
            confirmation(&value)?,
            (until, approval.clone(), "n2.1.2.3.proof".to_owned())
        );
        assert!(confirmation("1.review").is_err());
        let digest = change_digest(&change(None), &approval)?;
        assert_ne!(
            digest,
            change_digest(&change(Some(Choice::Cancel)), &approval)?
        );
        assert_ne!(digest, change_digest(&change(None), &"cd".repeat(32))?);
        Ok(())
    }

    #[test]
    fn a_refused_call_or_other_failure_never_means_a_missing_function() {
        assert!(absent(&SdkError::Rollover(RolloverFailure::Unsupported)));
        for error in [
            SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied),
            SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked),
            SdkError::Rollover(RolloverFailure::Stale),
        ] {
            assert!(!absent(&error) && !unknown_read(&error));
        }
    }
}
