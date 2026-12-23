//! Complete notes with title, tags, checklist and linked schedules. The host
//! reviews every change before a separate apply repeats it. A lost answer is
//! never repeated on its own, and only a first read may leave this route. Only
//! links and conversions offer the identical apply again, because the host
//! then finds its own entry instead of creating a second one.

use std::{num::NonZeroU64, time::Instant};

use harw_protocol::channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES;
use harw_tui::hosted::personal::{
    Command, FullNote, LinkSubject, NoteEditor, NotebookCommand, OptionRow, ReminderSource,
    format_note,
};
use harwness_sdk::{
    ASSISTANT_REMINDER_BYTES, AssistantAutomationKind as Kind, AssistantAutomationStatus as Status,
    AssistantLinkedSchedule, AssistantNoteAuthor, AssistantNoteContent, AssistantNoteLink,
    AssistantNoteLinkKind as LinkKind, AssistantNoteLinkRef as LinkRef,
    AssistantNoteLinkState as LinkState, AssistantNoteRelation, AssistantNoteRelationKind,
    AssistantNoteTarget as Target, AssistantNotebook2Action as Action,
    AssistantNotebook2Change as Change, AssistantNotebook2Edit as Edit,
    AssistantNotebook2Reply as Reply, AssistantNotebook2Request,
    AssistantNotebook2Result as Outcome, AssistantNotebook2Row, AssistantPlanningChange,
    AssistantScheduleChoice as Choice, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError,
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

pub(super) fn seal(review: Review, context: &str, scope: Scope<'_>) -> Result<String, String> {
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
pub(super) fn absent(error: &SdkError) -> bool {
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

/// Links and conversions. They name something outside the note, and an older
/// host does not know them.
fn links(edit: &Edit) -> bool {
    matches!(
        edit,
        Edit::Link { .. } | Edit::Unlink { .. } | Edit::Remember { .. } | Edit::Task { .. }
    )
}

/// The ID of the change then names a research topic and never a note.
fn names_topic(edit: &Edit) -> bool {
    matches!(
        edit,
        Edit::Link { topic: true, .. } | Edit::Unlink { topic: true, .. }
    )
}

/// What a review value has to be issued for before it permits this change.
fn change_scope(id: &str, expected: u64, topic: bool) -> Scope<'_> {
    if expected == 0 {
        Scope::FullCreate
    } else if topic {
        Scope::TopicLinks(id, expected)
    } else {
        Scope::FullNote(id, expected)
    }
}

/// How to name one shown link for its removal. The host cannot tell several
/// withdrawn links of one kind apart.
fn link_ref(links: &[AssistantNoteLink], index: usize) -> Option<LinkRef> {
    let link = links.get(index)?;
    if let Some(target) = &link.target {
        return Some(LinkRef::Row {
            link: link.kind,
            target: target.clone(),
        });
    }
    let alike = links
        .iter()
        .filter(|other| other.kind == link.kind && other.target.is_none())
        .count();
    (alike == 1).then_some(LinkRef::Withdrawn {
        link: Some(link.kind),
    })
}

/// Title, or without one the text, if a task can take it unchanged.
fn task_draft(content: &AssistantNoteContent) -> Zeroizing<String> {
    let text = content.title.as_deref().unwrap_or(content.text.trim());
    Zeroizing::new(if AssistantPlanningChange::valid_text(text) {
        text.to_owned()
    } else {
        String::new()
    })
}

/// One answered request with the start of its validity.
pub(super) struct Visit {
    action: Action,
    pub(super) reply: Reply,
    pub(super) review: Review,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lapse {
    Failed,
    /// The host does not know this edit. It only previewed it, so nothing
    /// was changed.
    Unsupported,
    /// The change may be stored in part. The identical apply finishes it.
    Unconfirmed,
}

/// A request without a usable answer.
pub(super) struct Missed {
    text: String,
    kind: Lapse,
}

impl From<String> for Missed {
    fn from(text: String) -> Self {
        Self {
            text,
            kind: Lapse::Failed,
        }
    }
}

impl From<&'static str> for Missed {
    fn from(text: &'static str) -> Self {
        text.to_owned().into()
    }
}

impl From<Missed> for String {
    fn from(missed: Missed) -> Self {
        missed.text
    }
}

fn lapse(action: &Action, error: &SdkError) -> Lapse {
    match action {
        Action::Preview { change } if links(&change.edit) && unknown_read(error) => {
            Lapse::Unsupported
        }
        Action::Apply { change, .. }
            if links(&change.edit)
                && matches!(
                    error,
                    SdkError::RemoteConnect(_)
                        | SdkError::Rollover(RolloverFailure::Connect(_))
                        | SdkError::RemoteCall(RemoteCallErrorKind::Transport)
                ) =>
        {
            Lapse::Unconfirmed
        }
        _ => Lapse::Failed,
    }
}

/// What the display already knew before the request.
#[derive(Default)]
struct Shown {
    /// Words of the chosen row.
    about: Option<String>,
    /// Revision and edit review of the note whose references were read.
    edit: Option<(u64, String)>,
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
    pub(super) fn full_verify(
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
        self.full_report(&visit, &context, Shown::default())
            .map(Some)
    }

    pub(super) async fn full_note(&mut self, command: FullNote) -> Result<Report, String> {
        let context = self.full_context()?;
        let mut shown = Shown::default();
        // Kept only for the one case in which exactly this may be sent again.
        let again = match &command {
            FullNote::Apply { change, .. } if links(&change.edit) => Some(command.clone()),
            _ => None,
        };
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
            FullNote::Related { id, review, edit } => {
                let bound = self.full_verify(&context, &review, Scope::FullRead)?;
                shown.edit = edit;
                (Action::Relations { id }, bound)
            }
            command @ (FullNote::Links { .. }
            | FullNote::Targets { .. }
            | FullNote::Spaces { .. }
            | FullNote::Topics { .. }) => return self.links(command, &context).await,
            FullNote::Preview {
                change,
                about,
                review,
            } => {
                let scope = change_scope(&change.id, change.expected, names_topic(&change.edit));
                let bound = self.full_verify(&context, &review, scope)?;
                shown.about = about;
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
        // Names a note only, a topic has no view here.
        let note = match &action {
            Action::Preview { change } if !names_topic(&change.edit) => Some(change.id.clone()),
            _ => None,
        };
        match self.full_visit(Some(sharing), action).await {
            Ok(visit) => self.full_report(&visit.ok_or(UNAVAILABLE)?, &context, shown),
            Err(missed) if missed.kind == Lapse::Unsupported => self.link_not_offered(note),
            Err(missed) if missed.kind == Lapse::Unconfirmed => match again {
                Some(command) => self.link_unconfirmed(command),
                None => Err(missed.text),
            },
            Err(missed) => Err(missed.text),
        }
    }

    fn link_not_offered(&self, note: Option<String>) -> Result<Report, String> {
        let mut report = self.report(
            self.label("personal.notes_preview", "Review note change"),
            json!({"full":true,"state":"not_offered"}),
        )?;
        report.view.rows.push(
            self.label(
                "personal.change_unsupported",
                "This server does not offer this function yet. Nothing was changed.",
            )
            .to_owned(),
        );
        report
            .view
            .options
            .extend(note.map(|id| self.reopen_note(id)));
        Ok(report)
    }

    /// The host may have stored the fact or the task without its link. Only
    /// the identical apply adds the missing part, and only the owner sends it.
    fn link_unconfirmed(&self, command: FullNote) -> Result<Report, String> {
        let FullNote::Apply { change, .. } = &command else {
            return Err(CHANGED.into());
        };
        let hint = self.unconfirmed_text();
        let mut report = self
            .report(
                self.label("personal.notes_preview", "Review note change"),
                json!({"full":true,"state":"unconfirmed"}),
            )
            .map_err(|_| hint)?;
        let text = self.change_text(change, &[], None);
        report.view.rows.extend([hint.to_owned(), text.clone()]);
        report.view.options.push(OptionRow {
            label: self.label("personal.review_apply", "Apply").to_owned(),
            confirmation: Some(format!("{text}\n\n{hint}")),
            command: Command::Notebook(NotebookCommand::Full(command)),
        });
        Ok(report)
    }

    fn unconfirmed_text(&self) -> &'static str {
        self.label(
            "personal.link_unconfirmed",
            "Not confirmed. Only repeat exactly this change. If the review has ended, reopen the note and preview it again.",
        )
    }

    /// Without a confirmation the host reviews the change. With it exactly
    /// the reviewed change is applied.
    pub(super) async fn full_change(&mut self, input: Input) -> Result<Report, String> {
        let context = self.full_context()?;
        let topic = matches!(&input.edit, InputEdit::Exact(edit) if names_topic(edit));
        let scope = change_scope(&input.id, input.expected, topic);
        let mut about = None;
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
            InputEdit::Unlink(index) => {
                let get = Action::Get {
                    id: input.id.clone(),
                };
                let visit = self
                    .full_visit(Some(sharing), get)
                    .await?
                    .ok_or(UNAVAILABLE)?;
                let Outcome::Note { note, links, .. } = visit.reply.result else {
                    return Err(CHANGED.into());
                };
                if note.revision != input.expected {
                    return Err(self.conflict().into());
                }
                let link = link_ref(&links, index)
                    .ok_or("Diese Verknüpfung lässt sich nicht eindeutig bestimmen.")?;
                about = links.get(index).map(|link| self.link_row(link));
                Edit::Unlink { link, topic: false }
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
                about,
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
        let report = self.full_note(command).await?;
        // Without a confirmed change the command line must not end well.
        if report.json["data"]["state"] == "unconfirmed" {
            return Err(format!(
                "{} Dieselbe Zeile mit unverändertem --confirm erneut senden.",
                self.unconfirmed_text()
            ));
        }
        Ok(report)
    }

    fn conflict(&self) -> &'static str {
        self.label(
            "personal.notes_conflict",
            "Revision conflict. Reopen the note before changing it.",
        )
    }

    /// `full_verify` already bound `valid_until` to every review in use.
    pub(super) async fn full_visit(
        &mut self,
        sharing: Option<NonZeroU64>,
        action: Action,
    ) -> Result<Option<Visit>, Missed> {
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
            let linked = matches!(
                &request.action,
                Action::Preview { change } | Action::Apply { change, .. } if links(&change.edit)
            );
            if linked {
                return Err(self
                    .label(
                        "personal.review_invalid",
                        "Check the current selection, length and format.",
                    )
                    .into());
            }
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
            Err(error) => {
                return Err(Missed {
                    text: failure.to_owned(),
                    kind: lapse(&request.action, &error),
                });
            }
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

    fn link_kind(&self, kind: LinkKind) -> &'static str {
        match kind {
            LinkKind::Memory => self.label("personal.notes_link_memory", "Memory fact"),
            LinkKind::Job => self.label("personal.notes_link_job", "Job"),
            LinkKind::Goal => self.label("personal.notes_link_goal", "Goal"),
            LinkKind::Task => self.label("personal.notes_link_task", "Task"),
            LinkKind::Evidence => self.label("personal.notes_link_evidence", "Research evidence"),
        }
    }

    /// Kind and words of the chosen row, or the names of the request itself.
    fn target_text(&self, target: &Target, about: Option<&str>) -> String {
        let (kind, name) = match target {
            Target::Note { id } => (self.label("personal.notes_link_note", "Note"), id.clone()),
            Target::Memory { space, fact } => {
                (self.link_kind(LinkKind::Memory), format!("{space}/{fact}"))
            }
            Target::Goal { id } => (self.link_kind(LinkKind::Goal), id.clone()),
            Target::Task { id } => (self.link_kind(LinkKind::Task), id.clone()),
            Target::Evidence { schedule, run } => (
                self.link_kind(LinkKind::Evidence),
                format!("{schedule} · {}", run.as_str()),
            ),
        };
        format!("{kind} · {}", about.unwrap_or(&name))
    }

    pub(super) fn withdrawn_text(&self, kind: Option<LinkKind>) -> String {
        format!(
            "{} · {}",
            self.label(
                "personal.link_withdrawn_one",
                "The one link whose source no longer exists",
            ),
            kind.map_or_else(
                || self.label("personal.notes_link_note", "Note"),
                |kind| self.link_kind(kind)
            )
        )
    }

    pub(super) fn link_label(&self, remove: bool) -> &'static str {
        if remove {
            self.label("personal.link_remove", "Remove link")
        } else {
            self.label("personal.link_add", "Add link")
        }
    }

    /// Kind and state only. The opaque target of the host is never shown.
    fn link_row(&self, link: &AssistantNoteLink) -> String {
        let kind = self.link_kind(link.kind);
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
    /// `about` is what the owner chose and never comes from the answer.
    fn change_text(
        &self,
        change: &Change,
        schedules: &[AssistantLinkedSchedule],
        about: Option<&str>,
    ) -> String {
        let revision = change.expected.to_string();
        let subject = if names_topic(&change.edit) {
            format!(
                "{} · {} · v{revision}",
                self.label("personal.notes_link_topic", "Research topic"),
                change.id
            )
        } else {
            format!("{} · v{revision}", change.id)
        };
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
            Edit::Link { target, source, .. } => {
                let mut text = format!(
                    "{subject} · {}\n{}",
                    self.link_label(false),
                    self.target_text(target, about)
                );
                if *source {
                    text.push('\n');
                    text.push_str(self.label(
                        "personal.link_source_note",
                        "Used as a source. Schedules of this note stop once the source is forgotten.",
                    ));
                }
                text
            }
            Edit::Unlink { link, .. } => {
                let link = match link {
                    LinkRef::Target { target } => self.target_text(target, about),
                    LinkRef::Row { link, .. } => {
                        about.unwrap_or(self.link_kind(*link)).to_owned()
                    }
                    LinkRef::Withdrawn { link } => self.withdrawn_text(*link),
                };
                format!("{subject} · {}\n{link}", self.link_label(true))
            }
            Edit::Remember { space, fact } => format!(
                "{subject} · {}\n{space}/{fact}\n{}",
                self.remember_label(),
                self.label(
                    "personal.link_remember_needs",
                    "Needs the memory share of this device with saving for this space.",
                )
            ),
            Edit::Task { objective } => format!(
                "{subject} · {}\n{}\n{}",
                self.task_label(),
                objective.as_deref().unwrap_or_else(|| self.label(
                    "personal.link_task_default",
                    "Title of the note, or its text without a title",
                )),
                self.label(
                    "personal.link_task_needs",
                    "Needs the planning share of this device with editing. The task is a draft and starts nothing.",
                )
            ),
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

    fn remember_label(&self) -> &'static str {
        self.label("personal.link_remember", "Save as fact")
    }

    fn task_label(&self) -> &'static str {
        self.label("personal.link_task", "Create task draft")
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

    /// Reads the note again without an earlier review.
    pub(super) fn reopen_note(&self, id: String) -> OptionRow {
        option(
            self.label("personal.notes_open", "Open note"),
            Command::Notebook(NotebookCommand::Get { id, review: None }),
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

    fn full_report(&self, visit: &Visit, context: &str, shown: Shown) -> Result<Report, String> {
        // The ID in the answer then belongs to a topic, which has no note view.
        let topic = matches!(
            &visit.action,
            Action::Preview { change } | Action::Apply { change, .. } if names_topic(&change.edit)
        );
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
                self.relations(
                    &mut report,
                    (id, rows),
                    (*removed, *more),
                    &follow,
                    shown.edit,
                );
            }
            (
                Action::Preview { change },
                Outcome::Review {
                    review: approval,
                    review_until,
                    schedules,
                },
            ) => {
                let text = self.change_text(change, schedules, shown.about.as_deref());
                let digest = change_digest(change, approval)?;
                let apply = seal(review, context, Scope::FullApply(&digest, *review_until))?;
                let confirm = format!("{}.{approval}.{apply}", review_until.as_nanosecond());
                report.json["data"]["confirmation"] = json!(confirm);
                report.cli_notes.push(format!(
                    "Nach Prüfung mit --confirm {confirm} und denselben Daten bestätigen."
                ));
                let ask = !schedules.is_empty()
                    || matches!(
                        change.edit,
                        Edit::Save { .. }
                            | Edit::Delete {}
                            | Edit::Remember { .. }
                            | Edit::Task { .. }
                    );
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
                if change.expected > 0 && !topic {
                    report.view.options.push(self.open_note(&change.id, follow));
                }
            }
            (
                Action::Preview { change } | Action::Apply { change, .. },
                Outcome::ChoiceRequired { id, schedules },
            ) if !topic => {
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
                    let command = preview(change, shown.about.clone(), edit.clone());
                    report.view.options.push(option(label, command));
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
                    self.applied_label(action)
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
                if !*deleted && !topic {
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
                    if !topic {
                        report.view.options.push(self.open_note(id, follow));
                    }
                }
            }
            (
                Action::Preview { change } | Action::Apply { change, .. },
                Outcome::Protected { id },
            ) if links(&change.edit) => {
                // A missing, a hidden and a closed target get this one answer.
                report.view.rows.push(format!(
                    "{id} · {}",
                    self.label(
                        "personal.link_refused",
                        "Not possible. Either the target is not available to this device or a required share is missing.",
                    )
                ));
                if !topic {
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

    fn applied_label(&self, action: &Action) -> &'static str {
        let edit = match action {
            Action::Apply { change, .. } => Some(&change.edit),
            _ => None,
        };
        match edit {
            Some(Edit::Link { .. }) => self.label("personal.link_added", "Link added"),
            Some(Edit::Unlink { .. }) => self.label("personal.link_removed", "Link removed"),
            Some(Edit::Remember { .. }) => self.label("personal.link_remembered", "Saved as fact"),
            Some(Edit::Task { .. }) => self.label("personal.link_task_made", "Task draft created"),
            _ => self.label("personal.notes_saved", "Note saved"),
        }
    }

    /// Without `edit` the note cannot be changed here.
    fn relations(
        &self,
        report: &mut Report,
        (id, found): (&str, &[AssistantNoteRelation]),
        (removed, more): (u16, bool),
        follow: &str,
        edit: Option<(u64, String)>,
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
        let Some((expected, review)) = edit else {
            return;
        };
        let mut unlink = |label: &str, link| {
            let change = Change {
                id: id.to_owned(),
                expected,
                edit: Edit::Unlink { link, topic: false },
                schedules: None,
            };
            report.view.options.push(option(
                &format!("{} · {label}", self.link_label(true)),
                preview(change, None, review.clone()),
            ));
        };
        for row in found {
            if row.kind == AssistantNoteRelationKind::Note && !row.incoming {
                let target = Target::Note { id: row.id.clone() };
                unlink(&row.id, LinkRef::Target { target });
            }
        }
        if removed == 1 {
            unlink(
                &self.withdrawn_text(None),
                LinkRef::Withdrawn { link: None },
            );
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
            rows.extend(
                (1_usize..)
                    .zip(links)
                    .map(|(number, link)| format!("{number}. {}", self.link_row(link))),
            );
        }
        rows.push(
            self.label(
                "personal.notes_link_hint",
                "You can only link what this device already sees.",
            )
            .to_owned(),
        );
        let (id, expected) = (&note.id, note.revision);
        let follow = seal(review, context, Scope::FullRead)?;
        let edit = note
            .editable
            .then(|| seal(review, context, Scope::FullNote(id, expected)))
            .transpose()?;
        report.json["data"]["related_review"] = json!(follow);
        report
            .cli_notes
            .push(format!("related --id {id} --review {follow}"));
        report.view.options.push(option(
            self.label("personal.notes_link_related", "Show references"),
            Command::Notebook(NotebookCommand::Full(FullNote::Related {
                id: id.clone(),
                review: follow.clone(),
                edit: edit.clone().map(|edit| (expected, edit)),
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
        let Some(edit) = edit else {
            if writable {
                report.view.rows.push(self.guarded().to_owned());
            }
            return Ok(());
        };
        report.json["data"]["review"] = json!(edit);
        report.cli_notes.push(format!(
            "save / check / pin / archive / delete / link / unlink / remember / task --id {id} --revision {expected} --review {edit}"
        ));
        report
            .cli_notes
            .push(format!("link-topics --review {follow}"));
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
                preview(change(Edit::Check { index, done }), None, edit.clone()),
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
            preview(change(Edit::Pin { pinned }), None, edit.clone()),
        ));
        let archived = !note.archived;
        options.push(option(
            self.archive_label(archived),
            preview(change(Edit::Archive { archived }), None, edit.clone()),
        ));
        options.push(option(
            self.label("personal.notes_remove", "Delete note"),
            preview(change(Edit::Delete {}), None, edit.clone()),
        ));
        for (index, link) in links.iter().enumerate() {
            let Some(found) = link_ref(links, index) else {
                continue;
            };
            let edit_link = change(Edit::Unlink {
                link: found,
                topic: false,
            });
            options.push(option(
                &format!(
                    "{} · {} · {}",
                    self.link_label(true),
                    index + 1,
                    self.link_kind(link.kind)
                ),
                preview(edit_link, Some(self.link_row(link)), edit.clone()),
            ));
        }
        let subject = LinkSubject {
            id: id.clone(),
            expected,
            topic: false,
        };
        options.push(option(
            self.link_label(false),
            Command::Notebook(NotebookCommand::Full(FullNote::Links {
                subject: subject.clone(),
                remove: false,
                review: edit.clone(),
            })),
        ));
        options.push(option(
            self.label("personal.link_topics", "Links of research topics"),
            Command::Notebook(NotebookCommand::Full(FullNote::Topics {
                note: Some(id.clone()),
                offset: 0,
                review: follow,
            })),
        ));
        // The host makes nothing of an archived note or of its own checks.
        if !note.archived && !id.starts_with("setup-") {
            options.push(option(
                self.remember_label(),
                Command::Notebook(NotebookCommand::Full(FullNote::Spaces {
                    subject: subject.clone(),
                    review: edit.clone(),
                })),
            ));
            options.push(option(
                self.task_label(),
                Command::EditNote(NoteEditor::Objective {
                    subject,
                    draft: task_draft(content),
                    review: edit,
                }),
            ));
        }
        Ok(())
    }
}

pub(super) fn preview(change: Change, about: Option<String>, review: String) -> Command {
    Command::Notebook(NotebookCommand::Full(FullNote::Preview {
        change,
        about,
        review,
    }))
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

    fn edited(edit: Edit) -> Change {
        Change {
            edit,
            ..change(None)
        }
    }

    fn unlink_note(topic: bool) -> Edit {
        Edit::Unlink {
            link: LinkRef::Withdrawn { link: None },
            topic,
        }
    }

    #[test]
    fn a_change_of_a_topic_never_uses_the_review_of_a_note() -> TestResult {
        let review = Review::at(
            NonZeroU64::MIN,
            Timestamp::from_second(10)?,
            Timestamp::from_second(30)?,
        )?;
        let scope = |topic| {
            let change = edited(unlink_note(topic));
            seal(
                review,
                "alice",
                change_scope(&change.id, change.expected, names_topic(&change.edit)),
            )
        };
        let (note, topic) = (scope(false)?, scope(true)?);
        assert_ne!(note, topic);
        assert_eq!(note, seal(review, "alice", Scope::FullNote("trip", 1))?);
        assert_eq!(topic, seal(review, "alice", Scope::TopicLinks("trip", 1))?);
        Ok(())
    }

    #[test]
    fn only_an_unknown_preview_is_missing_and_only_a_lost_link_can_repeat() {
        let call = SdkError::RemoteCall;
        let preview = |edit| Action::Preview {
            change: edited(edit),
        };
        let apply = |edit| Action::Apply {
            change: edited(edit),
            review: "ab".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
        };
        let task = || Edit::Task { objective: None };
        use RemoteCallErrorKind as K;
        for (action, error, expected) in [
            (preview(task()), K::Protocol, Lapse::Unsupported),
            (preview(task()), K::Transport, Lapse::Failed),
            (apply(task()), K::Transport, Lapse::Unconfirmed),
            (apply(task()), K::Protocol, Lapse::Failed),
            (apply(task()), K::AuthorityDenied, Lapse::Failed),
            // An earlier kind of change keeps its rule and is never repeated.
            (preview(Edit::Delete {}), K::Protocol, Lapse::Failed),
            (apply(Edit::Delete {}), K::Transport, Lapse::Failed),
        ] {
            assert_eq!(lapse(&action, &call(error)), expected);
        }
    }

    #[test]
    fn several_withdrawn_links_of_one_kind_cannot_be_named() {
        let link = |kind, target: Option<&str>| AssistantNoteLink {
            kind,
            target: target.map(str::to_owned),
            revision: None,
            current_revision: None,
            state: if target.is_some() {
                LinkState::Current
            } else {
                LinkState::Withdrawn
            },
        };
        let mut links = vec![
            link(LinkKind::Memory, Some("00aa00aa00aa00aa")),
            link(LinkKind::Memory, None),
        ];
        assert!(matches!(
            link_ref(&links, 0),
            Some(LinkRef::Row { link: LinkKind::Memory, target }) if target == "00aa00aa00aa00aa"
        ));
        assert!(matches!(
            link_ref(&links, 1),
            Some(LinkRef::Withdrawn {
                link: Some(LinkKind::Memory)
            })
        ));
        links.push(link(LinkKind::Memory, None));
        assert!(link_ref(&links, 1).is_none() && link_ref(&links, 2).is_none());
        assert!(link_ref(&links, 3).is_none());
    }

    #[test]
    fn a_task_draft_takes_the_title_or_a_text_of_one_line() {
        let content = |title: Option<&str>, text: &str| AssistantNoteContent {
            title: title.map(str::to_owned),
            text: text.into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        };
        assert_eq!(
            task_draft(&content(Some("Trip"), "one\ntwo")).as_str(),
            "Trip"
        );
        assert_eq!(task_draft(&content(None, " pack \n")).as_str(), "pack");
        assert!(task_draft(&content(None, "one\ntwo")).is_empty());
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
