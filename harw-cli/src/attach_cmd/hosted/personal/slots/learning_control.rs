//! What the assistant has learned, with the ways to correct, forget, pin or
//! pause it. Every step carries its own typed input, so nothing is kept here.
//! A change is previewed, confirmed and sent once. A lost answer is shown as
//! unconfirmed, and only the owner can send exactly the same change again. A
//! new permission to learn is given only on the server. A shared lesson leaves
//! in the wording that the host has stored, and never in another one.

use std::time::Instant;

use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantLearningCopyState as CopyState, AssistantLearningDestination as Destination,
    AssistantLearningNote as Note, AssistantLearningNoteSource as NoteSource,
    AssistantLearningReader as Reader, AssistantLearningSharedCopy as SharedCopy,
};
use harw_tui::{
    hosted::personal::slots::{
        Domain,
        learning_control::{
            Action, Choice, Confirmed, activity_reason, activity_state, confidence, mode,
            note_assertion, note_field, note_source, note_state, reader_state, refusal,
            sensitivity, source, title,
        },
        persona_editor::{learned_field, learned_scope, learned_value},
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::{ContentDigest, SessionId};
use harwness_sdk::{
    AssistantConversationMemory as Memory, AssistantLearnedField as Field,
    AssistantLearnedPreference as Preference, AssistantLearnedValue as Value,
    AssistantLearningActivityRow as ActivityRow, AssistantLearningActivityState as Progress,
    AssistantLearningControlAction as Call, AssistantLearningControlChange as Change,
    AssistantLearningControlReply as Reply, AssistantLearningControlRequest as Request,
    AssistantLearningControlResult as Outcome, AssistantLearningEvidence as Evidence,
    AssistantLearningFieldRow as FieldRow, AssistantLearningMode as Mode,
    AssistantLearningPolicy as Policy, AssistantLearningRefusal as Refusal,
    AssistantLearningSlot as Place, AssistantLearningSource as Source, AssistantThreadId,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, View, digest,
    projection_deadline,
};
use super::{Handled, Slot, work_control};

/// The menu entry is only a candidate. The host decides about the right.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

// Offered steps to a narrower permission. The host decides again.
const CHECKS: [u16; 6] = [1, 2, 4, 8, 16, 32];
const INTERVALS: [u32; 3] = [3_600, 21_600, 86_400];
const ENDS: [u32; 4] = [3_600, 86_400, 604_800, 2_592_000];
/// Characters of a note that a menu entry shows. The page has all of it.
const LABEL_CHARS: usize = 40;

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.learning_control(action))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed on the host.
    Function,
    /// The host refused this device.
    Right,
}

enum Answer {
    Reply(Box<Reply>, Instant),
    Missing(Missing),
    /// No usable answer. A change may have arrived.
    Lost,
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing right.
fn missing(error: &SdkError) -> Option<Missing> {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                ) =>
        {
            Some(Missing::Function)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(Missing::Right),
        _ => None,
    }
}

/// Binds a choice to one assistant on one server.
fn owner(
    binding: &str,
    instance: &impl Serialize,
    definition: &impl Serialize,
    revision: impl Serialize,
) -> Result<String, String> {
    digest(&(
        "harw.cli.personal.learning-control.v1",
        binding,
        instance,
        definition,
        revision,
    ))
}

/// A step of one conversation never applies in another one. The owner of the
/// main conversation stays as it is.
fn owner_in(owner: String, thread: Option<&AssistantThreadId>) -> Result<String, String> {
    match thread {
        None => Ok(owner),
        Some(thread) => digest(&(owner, thread)),
    }
}

/// A choice never reaches another assistant or another server.
fn belongs(action: &Action, owner: &str) -> bool {
    match action {
        Action::Open | Action::Activity { .. } | Action::Notes { .. } | Action::Sharing { .. } => {
            true
        }
        Action::Slot(choice) => choice.owner == owner,
        Action::Preview { owner: of, .. } | Action::ShareTo { owner: of, .. } => of == owner,
        Action::Apply(ready) => ready.owner == owner,
    }
}

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::LearningControl(action)),
        confirmation: None,
    }
}

fn reload(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_learning_control.reload", "Reload"),
        Action::Open,
    )
}

/// The older review, in which the owner decides about waiting messages.
fn proposals(language: UiLanguage) -> OptionRow {
    OptionRow {
        label: tr_for(
            language,
            "uia_learning_control.proposals",
            "Review proposals",
        )
        .into(),
        command: Command::learning(),
        confirmation: None,
    }
}

/// One finished page for a report.
#[derive(Default)]
struct Page {
    rows: Vec<String>,
    options: Vec<OptionRow>,
}

impl Page {
    fn put(self, report: &mut Report) {
        report.view.rows.extend(self.rows);
        report.view.options.extend(self.options);
    }
}

impl Chat {
    async fn learning_control(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let owner = self.learning_owner()?;
        if !belongs(&action, &owner) {
            let notice = self.label(
                "uia_learning_control.foreign",
                "This belongs to another UIA or to an older state of this one. Nothing was sent now.",
            );
            return self.learning_notice("changed", vec![notice.into()]);
        }
        match action {
            Action::Open => self.learning_open(&owner).await,
            Action::Slot(choice) => {
                let mut report = self.learning_report("slot")?;
                slot_page(self.language, &choice).put(&mut report);
                Ok(report)
            }
            Action::Activity { from } => self.learning_activity(from).await,
            Action::Notes { from } => self.learning_notes(&owner, from).await,
            Action::Sharing { from } => self.learning_sharing(&owner, from).await,
            Action::ShareTo {
                expected,
                note,
                text,
                ..
            } => {
                self.learning_destinations(&owner, expected, note, &text)
                    .await
            }
            Action::Preview {
                owner,
                expected,
                change,
                before,
            } => self.learning_preview(owner, expected, change, before).await,
            Action::Apply(ready) => self.learning_apply(*ready).await,
        }
    }

    fn learning_owner(&self) -> Result<String, String> {
        let row = self.selected()?;
        let owner = owner(
            self.store.binding(),
            &row.instance,
            &row.definition,
            row.config_revision,
        )?;
        owner_in(owner, work_control::conversation(self)?.as_ref())
    }

    /// One exchange. It is never repeated here.
    async fn learning_call(&self, action: Call) -> Result<Answer, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let writes = action.writes();
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call = self
            .client
            .learning_control_if_current(&self.selection, grant, action, || {
                self.store.check().is_ok() && Instant::now() < deadline
            });
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                return Ok(missing(&error).map_or(Answer::Lost, Answer::Missing));
            }
            _ => return Ok(Answer::Lost),
        };
        // The change is stored. No later check can make that uncertain again.
        let stored = matches!(
            reply.result,
            Outcome::Applied { .. } | Outcome::Shared { .. }
        );
        let current = stored
            || (self.verify().await.is_ok()
                && self.require_grant(reply.grant_revision).is_ok()
                && projection_deadline(start, reply.checked_at, reply.expires_at).is_ok());
        if current {
            Ok(Answer::Reply(Box::new(reply), start))
        } else if writes {
            Ok(Answer::Lost)
        } else {
            Err(CHANGED.into())
        }
    }

    /// The limits of a request. A wrong one must not look like a lost call.
    fn learning_valid(&self, action: &Call) -> Result<bool, String> {
        let row = self.selected()?;
        let request = Request {
            instance: row.instance.clone(),
            definition: row.definition.clone(),
            config_revision: row.config_revision,
            grant_revision: self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision,
            action: action.clone(),
        };
        Ok(request.validate().is_ok())
    }

    fn learning_report(&self, status: &str) -> Result<Report, String> {
        self.report(title(self.language), json!({ "status": status }))
    }

    /// The outcome of a change is shown even if the selection ended meanwhile.
    fn learning_result(&self, status: &str) -> Report {
        self.learning_report(status).unwrap_or_else(|_| Report {
            view: View {
                title: title(self.language).into(),
                ..View::default()
            },
            json: json!({"version": 1, "data": {"status": status}}),
            cli_notes: Vec::new(),
        })
    }

    /// Some sentences and the way back to a fresh read.
    fn learning_notice(&self, status: &str, rows: Vec<String>) -> Result<Report, String> {
        let mut report = self.learning_report(status)?;
        report.view.rows.extend(rows);
        report.view.options.push(reload(self.language));
        Ok(report)
    }

    /// A withdrawn device grant looks the same, so the permissions are read
    /// first.
    async fn learning_missing(&mut self, missing: Missing) -> Result<Report, String> {
        self.refresh(None).await?;
        self.require(Capability::ReadConversation)?;
        if missing == Missing::Right {
            let notice = self.label(
                "uia_learning_control.no_access",
                "The server refused this request. The state may have changed, or this device is not an owner device with permanent access.",
            );
            return self.learning_notice("no_access", vec![notice.into()]);
        }
        let mut report = self.learning_report("not_offered")?;
        report.view.rows.push(
            self.label(
                "uia_learning_control.not_offered",
                "This server does not offer this view. You can still review proposals.",
            )
            .into(),
        );
        report.view.options.push(proposals(self.language));
        Ok(report)
    }

    /// Nothing was sent that could have an effect.
    fn learning_unanswered(&self) -> Result<Report, String> {
        let notice = self.label(
            "uia_learning_control.unanswered",
            "The server did not answer. This step changed nothing.",
        );
        self.learning_notice("unavailable", vec![notice.into()])
    }

    /// The command runs on the server only. It is shown and never executed.
    fn learning_grant(&self) -> Result<[String; 2], String> {
        let row = self.selected()?;
        Ok([
            self.label(
                "uia_learning_control.grant_hint",
                "A device cannot give a new permission to learn. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
            )
            .into(),
            format!(
                "harw uia persona --device {} --instance {} learning configure --field FIELD --scope SCOPE --learning-mode propose --allow-remote-review",
                self.source.enrollment.local.node_id().as_str(),
                row.instance.key.instance_id.as_str()
            ),
        ])
    }

    async fn learning_open(&mut self, owner: &str) -> Result<Report, String> {
        let thread = work_control::conversation(self)?;
        let call = Call::Status {
            thread: thread.clone(),
        };
        let reply = match self.learning_call(call).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.learning_missing(missing).await,
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let mut report = self.learning_report("view")?;
        overview_page(self.language, owner, thread.as_ref(), &reply)
            .ok_or(CHANGED)?
            .put(&mut report);
        report.view.rows.extend(self.learning_grant()?);
        Ok(report)
    }

    async fn learning_activity(&mut self, from: Option<(u16, u64)>) -> Result<Report, String> {
        let call = Call::Activity {
            offset: from.map_or(0, |(offset, _)| offset),
            expected: from.map(|(_, generation)| generation),
        };
        let reply = match self.learning_call(call).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.learning_missing(missing).await,
            Answer::Lost => return self.learning_unanswered(),
        };
        let Some(page) = activity_page(self.language, &reply) else {
            return self.learning_outcome(&reply.result, None);
        };
        let mut report = self.learning_report("activity")?;
        page.put(&mut report);
        Ok(report)
    }

    async fn learning_notes(
        &mut self,
        owner: &str,
        from: Option<(u16, u64)>,
    ) -> Result<Report, String> {
        let call = Call::Notes {
            offset: from.map_or(0, |(offset, _)| offset),
            expected: from.map(|(_, generation)| generation),
        };
        let reply = match self.learning_call(call).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.learning_missing(missing).await,
            // An older server and a server that cannot read look the same.
            Answer::Lost => {
                let notice = self.label(
                    "uia_learning_control.notes_unavailable",
                    "The notes are not available on this server at the moment. That does not mean that there are none.",
                );
                return self.learning_notice("unavailable", vec![notice.into()]);
            }
        };
        let Some(page) = notes_page(self.language, owner, &reply) else {
            return self.learning_outcome(&reply.result, None);
        };
        let mut report = self.learning_report("notes")?;
        page.put(&mut report);
        Ok(report)
    }

    async fn learning_sharing(&mut self, owner: &str, from: Option<u16>) -> Result<Report, String> {
        let call = Call::Sharing {
            offset: from.unwrap_or(0),
        };
        let reply = match self.learning_call(call).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.learning_missing(missing).await,
            Answer::Lost => return self.learning_unshown(),
        };
        let Some(page) = sharing_page(self.language, owner, &reply) else {
            return self.learning_outcome(&reply.result, None);
        };
        let mut report = self.learning_report("sharing")?;
        page.put(&mut report);
        Ok(report)
    }

    /// The spaces for one lesson. The preview decides again with the state of
    /// the note as the owner has seen it.
    async fn learning_destinations(
        &mut self,
        owner: &str,
        expected: u64,
        note: ContentDigest,
        text: &str,
    ) -> Result<Report, String> {
        let reply = match self.learning_call(Call::Sharing { offset: 0 }).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.learning_missing(missing).await,
            Answer::Lost => return self.learning_unshown(),
        };
        let Some(page) = destination_page(self.language, owner, expected, note, text, &reply)
        else {
            return self.learning_outcome(&reply.result, None);
        };
        let mut report = self.learning_report("destinations")?;
        page.put(&mut report);
        report.view.rows.extend(self.learning_wording(note)?);
        Ok(report)
    }

    /// Never the same as a space without copies.
    fn learning_unshown(&self) -> Result<Report, String> {
        let notice = self.label(
            "uia_learning_control.copies_unavailable",
            "The shared spaces are not available on this server at the moment. It is unknown what is shared there.",
        );
        self.learning_notice("unavailable", vec![notice.into()])
    }

    /// The command runs on the server only. It is shown and never executed.
    fn learning_wording(&self, note: ContentDigest) -> Result<[String; 2], String> {
        let row = self.selected()?;
        Ok([
            self.label(
                "uia_learning_control.share_wording_server",
                "The stored wording is shared. For another wording, first replace the note on the server:",
            )
            .into(),
            format!(
                "harw uia persona --device {} --instance {} learning note add --field lessons_learned --text TEXT --reason REASON --replaces {note}",
                self.source.enrollment.local.node_id().as_str(),
                row.instance.key.instance_id.as_str()
            ),
        ])
    }

    async fn learning_preview(
        &mut self,
        owner: String,
        expected: u64,
        change: Change,
        before: Option<Box<Choice>>,
    ) -> Result<Report, String> {
        let language = self.language;
        let call = Call::Preview {
            expected,
            change: change.clone(),
        };
        if !self.learning_valid(&call)? {
            let notice = tr_for(
                language,
                "uia_learning_control.invalid",
                "This change is not possible. Load the current state.",
            );
            return self.learning_notice("invalid", vec![notice.into()]);
        }
        let (reply, start) = match self.learning_call(call).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Missing(missing) => return self.learning_missing(missing).await,
            Answer::Lost => return self.learning_unanswered(),
        };
        let (review, review_until, rows) = match &reply.result {
            Outcome::Review {
                review,
                review_until,
                discards,
                preferences_removed,
            } => (
                review,
                *review_until,
                review_rows(
                    language,
                    &change,
                    before.as_deref(),
                    *discards,
                    *preferences_removed,
                ),
            ),
            Outcome::ShareReview {
                review,
                review_until,
                ..
            } => (
                review,
                *review_until,
                share_rows(language, &change, &reply.result).ok_or(CHANGED)?,
            ),
            _ => return self.learning_outcome(&reply.result, Some(&change)),
        };
        let Ok(until) =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(review_until))
        else {
            return self.learning_notice("expired", vec![ended(language)]);
        };
        // Only a review shortens the page. Other pages keep the lease.
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let label = match &change {
            Change::Share { .. } => tr_for(
                language,
                "uia_learning_control.share_confirm",
                "Share exactly this text",
            ),
            Change::Unshare { .. } => take_back_label(language),
            change if change.narrows() => tr_for(language, "uia_learning_control.apply", "Apply"),
            _ => tr_for(
                language,
                "uia_learning_control.apply_exact",
                "Apply this exact change",
            ),
        };
        let ready = Confirmed {
            owner,
            expected,
            change,
            review: review.clone(),
            review_until,
            // Made once for this preview and never again.
            request_id: SessionId::new().as_str().to_owned(),
            grant: reply.grant_revision,
        };
        let mut report = self.learning_report("review")?;
        // The confirmation repeats everything that the host has previewed.
        report.view.options.push(OptionRow {
            confirmation: Some(rows.join("\n")),
            ..offer(label, Action::Apply(Box::new(ready)))
        });
        report.view.options.push(back(language));
        report.view.rows.extend(rows);
        Ok(report)
    }

    async fn learning_apply(&mut self, ready: Confirmed) -> Result<Report, String> {
        self.require_grant(ready.grant)?;
        let language = self.language;
        if !open(&ready, Timestamp::now()) {
            return self.learning_notice("expired", vec![ended(language)]);
        }
        let reply = match self.learning_call(apply(&ready)).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(_) | Answer::Lost => {
                let mut report = self.learning_result("unconfirmed");
                unconfirmed_page(language, ready, Timestamp::now()).put(&mut report);
                return Ok(report);
            }
        };
        let (Outcome::Applied {
            receipt, replayed, ..
        }
        | Outcome::Shared {
            receipt, replayed, ..
        }) = &reply.result
        else {
            return self.learning_outcome(&reply.result, Some(&ready.change));
        };
        let notice = applied_text(language, &ready.change, *replayed);
        let mut report = self.learning_result("applied");
        report.view.rows.push(notice.into());
        report
            .view
            .rows
            .push(receipt_text(language, &receipt.to_string()));
        report.view.options.push(back(language));
        Ok(report)
    }

    /// Exactly what the host reports. An earlier attempt may still have taken
    /// effect, so no text here claims that nothing was saved.
    fn learning_outcome(
        &self,
        result: &Outcome,
        change: Option<&Change>,
    ) -> Result<Report, String> {
        let language = self.language;
        let (status, notice) = match result {
            Outcome::Conflict {} => (
                "conflict",
                tr_for(
                    language,
                    "uia_learning_control.conflict",
                    "The learning state has changed in the meantime. Check the current state before you try again.",
                ),
            ),
            Outcome::Protected {} => ("protected", read_only(language)),
            Outcome::Unchanged {} => ("unchanged", unchanged(language, change)),
            Outcome::Refused { reason } => ("refused", refused(language, *reason, change)),
            Outcome::Status { .. }
            | Outcome::Activity { .. }
            | Outcome::Notes { .. }
            | Outcome::Sharing { .. }
            | Outcome::Review { .. }
            | Outcome::ShareReview { .. }
            | Outcome::Applied { .. }
            | Outcome::Shared { .. }
            | Outcome::NoteFields { .. }
            | Outcome::NoteReview { .. }
            | Outcome::NoteRefused { .. } => return Err(CHANGED.into()),
        };
        self.learning_notice(status, vec![notice.into()])
    }
}

/// An older server knows only the switch of the main conversation.
fn refused(language: UiLanguage, reason: Refusal, change: Option<&Change>) -> &'static str {
    let named = matches!(
        change,
        Some(Change::Conversation {
            thread: Some(_),
            ..
        })
    );
    if named && reason == Refusal::NotSupported {
        tr_for(
            language,
            "uia_learning_control.thread_unsupported",
            "The server does not support this for this conversation. It may be too old for that. The main conversation is not affected.",
        )
    } else {
        refusal(language, reason)
    }
}

/// Another attempt is byte for byte the same request.
fn apply(ready: &Confirmed) -> Call {
    Call::Apply {
        expected: ready.expected,
        change: ready.change.clone(),
        review: ready.review.clone(),
        review_until: ready.review_until,
        request_id: ready.request_id.clone(),
    }
}

fn applied_text(language: UiLanguage, change: &Change, replayed: bool) -> &'static str {
    if replayed {
        return tr_for(
            language,
            "uia_learning_control.replayed",
            "This change had already been applied.",
        );
    }
    match change {
        Change::Share { .. } => tr_for(
            language,
            "uia_learning_control.share_done",
            "The lesson is shared.",
        ),
        Change::Unshare { .. } => tr_for(
            language,
            "uia_learning_control.copy_removed",
            "The shared copy is taken back.",
        ),
        _ => tr_for(
            language,
            "uia_learning_control.applied",
            "The change has been applied.",
        ),
    }
}

fn open(ready: &Confirmed, now: Timestamp) -> bool {
    now < ready.review_until
}

fn ended(language: UiLanguage) -> String {
    tr_for(
        language,
        "uia_learning_control.ended",
        "The time for this confirmation is over. Nothing was sent now. If an earlier attempt was not confirmed, check the current state first.",
    )
    .into()
}

fn read_only(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.read_only",
        "This device can only read here.",
    )
}

/// After an exclusion this is the proof that everything is deleted.
fn unchanged(language: UiLanguage, change: Option<&Change>) -> &'static str {
    if matches!(
        change,
        Some(Change::Conversation {
            remember: false,
            ..
        })
    ) {
        tr_for(
            language,
            "uia_learning_control.nothing_left",
            "The conversation is excluded, and nothing is left to delete.",
        )
    } else {
        tr_for(
            language,
            "uia_learning_control.unchanged",
            "This already applies.",
        )
    }
}

fn back(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(
            language,
            "uia_learning_control.back",
            "Back to the overview",
        ),
        Action::Open,
    )
}

/// A second attempt is the owner's decision and only possible in time.
fn unconfirmed_page(language: UiLanguage, ready: Confirmed, now: Timestamp) -> Page {
    let mut page = Page::default();
    page.rows.push(
        tr_for(
            language,
            "uia_learning_control.unconfirmed",
            "The change is not confirmed. It may already be saved. Check the current state before you decide.",
        )
        .into(),
    );
    if open(&ready, now) {
        page.options.push(OptionRow {
            confirmation: Some(
                tr_for(
                    language,
                    "uia_learning_control.again_confirm",
                    "Send exactly the same change once more? The server applies it only once.",
                )
                .into(),
            ),
            ..offer(
                tr_for(
                    language,
                    "uia_learning_control.again",
                    "Send the same change again",
                ),
                Action::Apply(Box::new(ready)),
            )
        });
    }
    page.options.push(reload(language));
    page
}

/// The choice of exactly this conversation. Any other answer is unknown.
fn remembered(memory: Option<&Memory>, thread: Option<&AssistantThreadId>) -> Option<bool> {
    memory
        .filter(|memory| memory.thread.as_ref() == thread)
        .map(|memory| memory.remember)
}

/// Everything about one place, even if the host sent only a part of it.
fn choices(owner: &str, reply: &Reply) -> Vec<Choice> {
    let Outcome::Status {
        paused,
        fields,
        slots,
        preferences,
        conversation,
        ..
    } = &reply.result
    else {
        return Vec::new();
    };
    let alone = preferences
        .iter()
        .map(|row| row.slot)
        .filter(|slot| !slots.iter().any(|row| row.slot == *slot));
    slots
        .iter()
        .map(|row| row.slot)
        .chain(alone)
        .map(|slot| Choice {
            owner: owner.to_owned(),
            expected: reply.generation,
            checked_at: reply.checked_at,
            writable: reply.writable,
            paused: *paused,
            // The host checks a correction with the main conversation only.
            remembered: remembered(conversation.as_ref(), None),
            slot,
            field: fields.iter().find(|row| row.field == slot.field).cloned(),
            row: slots.iter().find(|row| row.slot == slot).cloned(),
            preference: preferences.iter().find(|row| row.slot == slot).cloned(),
        })
        .collect()
}

/// Nothing to tell and nothing to change.
fn quiet(choice: &Choice) -> bool {
    choice.preference.is_none()
        && choice.row.as_ref().is_some_and(|row| {
            row.mode == Mode::Manual
                && row.policy.is_none()
                && row.last_check.is_none()
                && !row.incomplete
        })
}

/// The whole state in the same order as in the other clients. `shown` is the
/// conversation on display. None for another result.
fn overview_page(
    language: UiLanguage,
    owner: &str,
    shown: Option<&AssistantThreadId>,
    reply: &Reply,
) -> Option<Page> {
    let Outcome::Status {
        paused,
        fields,
        pending,
        conversation,
        ..
    } = &reply.result
    else {
        return None;
    };
    let ask = |label: String, change: Change| {
        offer(
            label,
            Action::Preview {
                owner: owner.to_owned(),
                expected: reply.generation,
                change,
                before: None,
            },
        )
    };
    let mut page = Page::default();
    if work_control::in_project(shown) {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.project",
                "This conversation belongs to a project with its own memory. Learning from it cannot be switched here.",
            )
            .into(),
        );
    } else {
        let remembered = remembered(conversation.as_ref(), shown);
        page.rows.extend(conversation_rows(language, remembered));
        if reply.writable {
            page.options.extend(
                conversation_changes(language, remembered, shown)
                    .into_iter()
                    .map(|(label, change)| ask(label.into(), change)),
            );
        }
    }
    let (state, step, change) = if *paused {
        (
            tr_for(
                language,
                "uia_learning_control.paused",
                "Learning is paused.",
            ),
            resume_label(language),
            Change::Resume {},
        )
    } else {
        (
            tr_for(
                language,
                "uia_learning_control.active",
                "Learning is active.",
            ),
            pause_label(language),
            Change::Pause {},
        )
    };
    page.rows.push(state.into());
    page.rows.extend(pending_rows(language, *pending));
    if reply.writable {
        page.options.push(ask(step.into(), change));
    } else {
        page.rows.push(read_only(language).into());
    }
    if *pending > 0 {
        page.options.push(proposals(language));
    }
    let choices = choices(owner, reply);
    // A value whose field the host did not describe is still shown.
    let mut names: Vec<Field> = fields.iter().map(|row| row.field).collect();
    for choice in &choices {
        if !names.contains(&choice.slot.field) {
            names.push(choice.slot.field);
        }
    }
    for name in names {
        page.rows.push(learned_field(language, name).into());
        if let Some(row) = fields.iter().find(|row| row.field == name) {
            page.rows.extend(field_rows(language, row));
            if reply.writable {
                page.options.push(if row.pinned {
                    ask(unpin_label(language, name), Change::Unpin { field: name })
                } else {
                    ask(pin_label(language, name), Change::Pin { field: name })
                });
            }
        }
        for choice in choices.iter().filter(|choice| choice.slot.field == name) {
            page.rows.extend(slot_rows(language, choice));
            if !quiet(choice) {
                page.options.push(offer(
                    place(language, choice.slot),
                    Action::Slot(Box::new(choice.clone())),
                ));
            }
        }
    }
    page.options.push(offer(
        tr_for(
            language,
            "uia_learning_control.activity",
            "Learning activity",
        ),
        Action::Activity { from: None },
    ));
    page.options.push(offer(
        tr_for(language, "uia_learning_control.notes", "Short notes"),
        Action::Notes { from: None },
    ));
    page.options.push(copies(language));
    page.options.push(reload(language));
    Some(page)
}

fn copies(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_learning_control.copies", "Shared lessons"),
        Action::Sharing { from: None },
    )
}

/// An unknown choice is never shown as included.
fn conversation_rows(language: UiLanguage, remembered: Option<bool>) -> [String; 2] {
    let state = match remembered {
        Some(true) => tr_for(
            language,
            "uia_learning_control.included",
            "included in learning and memory",
        ),
        Some(false) => tr_for(
            language,
            "uia_learning_control.excluded",
            "excluded from learning and memory",
        ),
        None => tr_for(
            language,
            "uia_learning_control.unknown",
            "unknown whether it is included in learning and memory",
        ),
    };
    let hint = if remembered == Some(false) {
        tr_for(
            language,
            "uia_learning_control.excluded_hint",
            "The exclusion can be stored before everything is deleted. Check the deletion again to remove what may be left.",
        )
    } else {
        tr_for(
            language,
            "uia_learning_control.exclude_hint",
            "Excluding it deletes waiting learning messages and the stored summary. The messages themselves and everything already learned or saved stay.",
        )
    };
    [
        tr_args_for(
            language,
            "uia_learning_control.conversation",
            "This conversation: {state}",
            &[("state", state)],
        ),
        format!("  {hint}"),
    ]
}

/// While the choice is unknown only the exclusion is offered.
fn conversation_changes(
    language: UiLanguage,
    remembered: Option<bool>,
    shown: Option<&AssistantThreadId>,
) -> Vec<(&'static str, Change)> {
    let change = |remember| Change::Conversation {
        thread: shown.cloned(),
        remember,
    };
    if remembered == Some(false) {
        vec![
            (include_label(language), change(true)),
            (
                tr_for(
                    language,
                    "uia_learning_control.check_deletion",
                    "Check deletion again",
                ),
                change(false),
            ),
        ]
    } else {
        vec![(exclude_label(language), change(false))]
    }
}

fn exclude_label(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.exclude",
        "Exclude this conversation",
    )
}

fn include_label(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.include",
        "Include this conversation again",
    )
}

fn pause_label(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_learning_control.pause", "Pause learning")
}

fn resume_label(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_learning_control.resume", "Resume learning")
}

fn pin_label(language: UiLanguage, field: Field) -> String {
    tr_args_for(
        language,
        "uia_learning_control.pin",
        "Pin: {field}",
        &[("field", learned_field(language, field))],
    )
}

fn unpin_label(language: UiLanguage, field: Field) -> String {
    tr_args_for(
        language,
        "uia_learning_control.unpin",
        "Unpin: {field}",
        &[("field", learned_field(language, field))],
    )
}

fn forget_label(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.forget",
        "Forget the learned value",
    )
}

fn manual_label(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_learning_control.manual", "Switch to manual")
}

fn limit_label(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.limit",
        "Narrow the permission",
    )
}

fn correct_label(language: UiLanguage, value: Value) -> String {
    tr_args_for(
        language,
        "uia_learning_control.correct",
        "Correct the learned value to: {value}",
        &[("value", learned_value(language, value))],
    )
}

fn pending_rows(language: UiLanguage, pending: u16) -> Vec<String> {
    if pending == 0 {
        return vec![
            tr_for(
                language,
                "uia_learning_control.pending_none",
                "Waiting messages: none",
            )
            .into(),
        ];
    }
    vec![
        tr_args_for(
            language,
            "uia_learning_control.pending",
            "Waiting messages: {count}",
            &[("count", &pending.to_string())],
        ),
        tr_for(
            language,
            "uia_learning_control.pending_where",
            "You decide about them in the review of proposals.",
        )
        .into(),
    ]
}

fn place(language: UiLanguage, slot: Place) -> String {
    format!(
        "{} · {}",
        learned_field(language, slot.field),
        learned_scope(language, slot.scope)
    )
}

fn field_rows(language: UiLanguage, row: &FieldRow) -> Vec<String> {
    let mut rows = vec![tr_args_for(
        language,
        "uia_learning_control.ceiling",
        "At most: {mode}, set by the installed UIA",
        &[("mode", mode(language, row.ceiling))],
    )];
    if row.owner_set {
        rows.push(
            tr_for(
                language,
                "uia_learning_control.owner_set",
                "Set by you, so no learned value applies.",
            )
            .into(),
        );
    }
    if row.pinned {
        rows.push(
            tr_for(
                language,
                "uia_learning_control.pinned",
                "Pinned: learning does not change this field.",
            )
            .into(),
        );
    }
    rows.into_iter().map(|row| format!("  {row}")).collect()
}

/// A slot without anything to tell takes a single line.
fn slot_rows(language: UiLanguage, choice: &Choice) -> Vec<String> {
    let scope = learned_scope(language, choice.slot.scope);
    if quiet(choice) {
        let quiet = tr_for(
            language,
            "uia_learning_control.quiet",
            "manual, nothing learned",
        );
        return vec![format!("  {scope}: {quiet}")];
    }
    let stored = choice.row.as_ref().map_or_else(
        || tr_for(language, "uia_learning_control.mode_unknown", "unknown"),
        |row| mode(language, row.mode),
    );
    let mut rows = vec![tr_args_for(
        language,
        "uia_learning_control.mode",
        "Mode: {mode}",
        &[("mode", stored)],
    )];
    if let Some(row) = &choice.row {
        if let Some(policy) = &row.policy {
            rows.extend(policy_rows(language, policy, choice.checked_at));
        }
        rows.push(row.last_check.map_or_else(
            || {
                tr_for(
                    language,
                    "uia_learning_control.last_check_none",
                    "Last check: no check recorded",
                )
                .to_owned()
            },
            |time| {
                tr_args_for(
                    language,
                    "uia_learning_control.last_check",
                    "Last check: {time}",
                    &[("time", &time_text(time))],
                )
            },
        ));
        if row.incomplete {
            rows.push(
                tr_for(
                    language,
                    "uia_learning_control.incomplete",
                    "Not every message since the last check could be considered.",
                )
                .into(),
            );
        }
    }
    match &choice.preference {
        Some(preference) => rows.extend(preference_rows(language, preference)),
        None => rows.push(
            tr_for(
                language,
                "uia_learning_control.learned_none",
                "Nothing learned",
            )
            .into(),
        ),
    }
    std::iter::once(format!("  {scope}"))
        .chain(rows.into_iter().map(|row| format!("    {row}")))
        .collect()
}

fn time_text(at: Timestamp) -> String {
    Timestamp::from_second(at.as_second())
        .unwrap_or(at)
        .to_string()
}

/// A unit that divides the time exactly.
fn duration_text(language: UiLanguage, seconds: u32) -> String {
    let (key, english, count) = if seconds > 86_400 && seconds.is_multiple_of(86_400) {
        (
            "uia_learning_control.days",
            "{count} days",
            seconds / 86_400,
        )
    } else if seconds >= 3_600 && seconds.is_multiple_of(3_600) {
        ("uia_learning_control.hours", "{count} h", seconds / 3_600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        ("uia_learning_control.minutes", "{count} min", seconds / 60)
    } else {
        ("uia_learning_control.seconds", "{count} s", seconds)
    };
    tr_args_for(language, key, english, &[("count", &count.to_string())])
}

fn interval_text(language: UiLanguage, seconds: u32) -> String {
    tr_args_for(
        language,
        "uia_learning_control.interval",
        "At most one check every {time}",
        &[("time", &duration_text(language, seconds))],
    )
}

fn remaining_text(language: UiLanguage, remaining: u16) -> String {
    tr_args_for(
        language,
        "uia_learning_control.remaining",
        "Checks left: {count}",
        &[("count", &remaining.to_string())],
    )
}

fn end_text(language: UiLanguage, at: Timestamp) -> String {
    if at == Timestamp::MAX {
        return tr_for(
            language,
            "uia_learning_control.end_open",
            "The permission applies until you withdraw it.",
        )
        .into();
    }
    tr_args_for(
        language,
        "uia_learning_control.end",
        "End of the permission: {time}",
        &[("time", &time_text(at))],
    )
}

fn policy_rows(language: UiLanguage, policy: &Policy, checked_at: Timestamp) -> Vec<String> {
    let mut rows: Vec<_> = policy
        .sources
        .iter()
        .map(|from| {
            tr_args_for(
                language,
                "uia_learning_control.source",
                "Learns from: {source}",
                &[("source", source(language, *from))],
            )
        })
        .collect();
    rows.push(interval_text(language, policy.interval_seconds));
    rows.push(remaining_text(language, policy.remaining));
    rows.push(end_text(language, policy.expires_at));
    if policy.expires_at <= checked_at {
        rows.push(
            tr_for(
                language,
                "uia_learning_control.policy_expired",
                "This permission has expired and permits nothing.",
            )
            .into(),
        );
    }
    let model = if policy.allow_model {
        tr_for(
            language,
            "uia_learning_control.model_yes",
            "A model may take part in the check.",
        )
    } else {
        tr_for(
            language,
            "uia_learning_control.model_no",
            "No model takes part in the check.",
        )
    };
    let remote = if policy.allow_remote_review {
        tr_for(
            language,
            "uia_learning_control.remote_yes",
            "This device may review the proposals.",
        )
    } else {
        tr_for(
            language,
            "uia_learning_control.remote_no",
            "This device may not review the proposals.",
        )
    };
    rows.extend([model.to_owned(), remote.to_owned()]);
    rows
}

fn learned_text(language: UiLanguage, value: &str) -> String {
    tr_args_for(
        language,
        "uia_learning_control.learned",
        "Learned: {value}",
        &[("value", value)],
    )
}

/// Where the value comes from. Nothing unknown gets a friendlier name.
fn preference_rows(language: UiLanguage, row: &Preference) -> Vec<String> {
    let said = if row.explicit {
        tr_for(
            language,
            "uia_learning_control.explicit",
            "You said this directly.",
        )
    } else {
        tr_for(
            language,
            "uia_learning_control.derived",
            "This was derived, not said directly.",
        )
    };
    let until = row.valid_until.map_or_else(
        || {
            tr_for(
                language,
                "uia_learning_control.value_open",
                "This value has no known end.",
            )
            .to_owned()
        },
        |time| {
            tr_args_for(
                language,
                "uia_learning_control.value_until",
                "This value applies until: {time}",
                &[("time", &time_text(time))],
            )
        },
    );
    vec![
        learned_text(language, learned_value(language, row.value)),
        said.into(),
        evidence_text(language, row.evidence.as_ref()),
        tr_args_for(
            language,
            "uia_learning_control.sensitivity",
            "Sensitivity: {value}",
            &[("value", sensitivity(language, row.sensitivity))],
        ),
        until,
    ]
}

/// None means that the host has recorded no time.
fn known_time(language: UiLanguage, at: Option<Timestamp>) -> String {
    at.map_or_else(
        || {
            tr_for(
                language,
                "uia_learning_control.time_unknown",
                "time not recorded",
            )
            .to_owned()
        },
        time_text,
    )
}

/// The kind and time of the evidence only, never its text or message.
fn evidence_text(language: UiLanguage, evidence: Option<&Evidence>) -> String {
    evidence.map_or_else(
        || {
            tr_for(
                language,
                "uia_learning_control.evidence_none",
                "Evidence: source not recorded",
            )
            .to_owned()
        },
        |evidence| {
            tr_args_for(
                language,
                "uia_learning_control.evidence",
                "Evidence: {source} · {time}",
                &[
                    ("source", source(language, evidence.source)),
                    ("time", &known_time(language, evidence.observed_at)),
                ],
            )
        },
    )
}

/// A device can never correct what comes from verified work.
const fn corrections(field: Field) -> &'static [Value] {
    match field {
        Field::CommunicationStyle => &[
            Value::Concise,
            Value::Detailed,
            Value::Conversational,
            Value::Formal,
        ],
        Field::Interests => &[Value::Music, Value::Science, Value::Literature, Value::Art],
        Field::SelfDescription | Field::WorkingStyle => &[],
    }
}

/// Each step changes one limit and keeps the others exactly.
fn limits(language: UiLanguage, choice: &Choice) -> Vec<(String, Change)> {
    let Some(policy) = choice.limitable() else {
        return Vec::new();
    };
    let change = |budget, interval_seconds, expires_at| Change::Configure {
        slot: choice.slot,
        mode: Mode::Propose,
        sources: vec![Source::OwnerMessages],
        interval_seconds,
        budget,
        expires_at,
        allow_model: false,
        allow_remote_review: true,
    };
    let checks = CHECKS
        .into_iter()
        .filter(|left| *left < policy.remaining)
        .map(|left| {
            (
                remaining_text(language, left),
                change(left, policy.interval_seconds, policy.expires_at),
            )
        });
    let intervals = INTERVALS
        .into_iter()
        .filter(|seconds| *seconds > policy.interval_seconds)
        .map(|seconds| {
            (
                interval_text(language, seconds),
                change(policy.remaining, seconds, policy.expires_at),
            )
        });
    let ends = ENDS.into_iter().filter_map(|seconds| {
        let end = choice
            .checked_at
            .checked_add(SignedDuration::from_secs(i64::from(seconds)))
            .ok()
            .filter(|end| *end < policy.expires_at)?;
        let label = tr_args_for(
            language,
            "uia_learning_control.ends_in",
            "End in {time}",
            &[("time", &duration_text(language, seconds))],
        );
        Some((
            label,
            change(policy.remaining, policy.interval_seconds, end),
        ))
    });
    checks.chain(intervals).chain(ends).collect()
}

/// One field and scope with everything that this device may ask for.
fn slot_page(language: UiLanguage, choice: &Choice) -> Page {
    let ask = |label: String, change: Change| {
        offer(
            label,
            Action::Preview {
                owner: choice.owner.clone(),
                expected: choice.expected,
                change,
                before: Some(Box::new(choice.clone())),
            },
        )
    };
    let slot = choice.slot;
    let mut page = Page::default();
    page.rows.push(learned_field(language, slot.field).into());
    if let Some(field) = &choice.field {
        page.rows.extend(field_rows(language, field));
    }
    page.rows.extend(slot_rows(language, choice));
    if !choice.writable {
        page.rows.push(read_only(language).into());
    }
    if let Some(preference) = choice.correctable() {
        for value in corrections(slot.field) {
            if *value != preference.value {
                page.options.push(ask(
                    correct_label(language, *value),
                    Change::Correct {
                        slot,
                        value: *value,
                        replaces: preference.reference,
                    },
                ));
            }
        }
    } else if choice.preference.is_some() {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.not_correctable",
                "A correction needs a current permission with remote review for this device, active learning, no pin, and the main conversation open and included.",
            )
            .into(),
        );
    }
    if choice.writable && choice.preference.is_some() {
        page.options
            .push(ask(forget_label(language).into(), Change::Forget { slot }));
    }
    let learns = choice
        .row
        .as_ref()
        .is_some_and(|row| row.mode != Mode::Manual);
    if choice.writable && learns {
        page.options.push(ask(
            manual_label(language).into(),
            Change::SetManual { slot },
        ));
    }
    for (label, change) in limits(language, choice) {
        page.options
            .push(ask(format!("{} · {label}", limit_label(language)), change));
    }
    page.options.push(back(language));
    page
}

/// What exactly is changed, and the whole effect of it.
fn effect(language: UiLanguage, change: &Change, discards: u16) -> (String, String) {
    let at = |label: &str, slot: &Place| format!("{label} · {}", place(language, *slot));
    match change {
        Change::Configure { slot, .. } => (
            at(limit_label(language), slot),
            tr_for(
                language,
                "uia_learning_control.effect_limit",
                "The permission becomes narrower. This device cannot widen it again.",
            )
            .into(),
        ),
        Change::SetManual { slot } => (
            at(manual_label(language), slot),
            tr_for(
                language,
                "uia_learning_control.effect_manual",
                "The learning permission and the waiting messages of this area are removed. The learned value stays. This device cannot switch learning on again here.",
            )
            .into(),
        ),
        Change::Pause {} => (
            pause_label(language).into(),
            tr_for(
                language,
                "uia_learning_control.effect_pause",
                "No more checks take place. Learned values and waiting messages stay.",
            )
            .into(),
        ),
        Change::Resume {} => (
            resume_label(language).into(),
            tr_for(
                language,
                "uia_learning_control.effect_resume",
                "The checks continue within the existing permissions.",
            )
            .into(),
        ),
        Change::Pin { field } => (
            pin_label(language, *field),
            tr_for(
                language,
                "uia_learning_control.effect_pin",
                "Learning no longer changes this whole field, in no area. Your own edits stay possible.",
            )
            .into(),
        ),
        Change::Unpin { field } => (
            unpin_label(language, *field),
            tr_for(
                language,
                "uia_learning_control.effect_unpin",
                "Learning may change this field again within the existing permissions.",
            )
            .into(),
        ),
        Change::Correct { slot, value, .. } => (
            at(&correct_label(language, *value), slot),
            tr_for(
                language,
                "uia_learning_control.effect_correct",
                "The learned value is replaced. Older waiting messages of this area are discarded.",
            )
            .into(),
        ),
        Change::Forget { slot } => (
            at(forget_label(language), slot),
            tr_for(
                language,
                "uia_learning_control.effect_forget",
                "The learned value is removed, also from versions that can be restored. The learning permission and the waiting messages of this area are removed too. The original message stays in the conversation. This device cannot switch learning on again here.",
            )
            .into(),
        ),
        Change::Conversation { remember: true, .. } => (
            include_label(language).into(),
            tr_for(
                language,
                "uia_learning_control.effect_include",
                "This conversation may be learned from and summarised again, within the existing permissions. What was deleted does not come back. A later summary can also cover messages from the excluded time.",
            )
            .into(),
        ),
        Change::Conversation {
            remember: false, ..
        } => (
            exclude_label(language).into(),
            tr_args_for(
                language,
                "uia_learning_control.effect_exclude",
                "This conversation is excluded from learning and memory. Deleted now: {count} waiting learning messages and the stored summary of this conversation, if there is one. Kept: the messages themselves, values already learned and facts already saved. From then on nothing new from this conversation is learned, summarised or saved.",
                &[("count", &discards.to_string())],
            ),
        ),
        // Both have their own review, which also names the text and the
        // recipients.
        Change::Note { .. } => (
            tr_for(
                language,
                "uia_learning_control.refused_unsupported",
                "The server does not support this change.",
            )
            .into(),
            String::new(),
        ),
        Change::Share { .. } => (share_label(language).into(), not_sent(language).into()),
        Change::Unshare { .. } => (
            take_back_label(language).into(),
            taken_back(language).into(),
        ),
    }
}

/// The old line above the new one. A line that stays the same is shown once.
fn compared(language: UiLanguage, old: Option<String>, new: String) -> Vec<String> {
    let Some(old) = old.filter(|old| *old != new) else {
        return vec![new];
    };
    vec![
        tr_args_for(
            language,
            "uia_learning_control.before",
            "Before: {value}",
            &[("value", &old)],
        ),
        tr_args_for(
            language,
            "uia_learning_control.after",
            "After: {value}",
            &[("value", &new)],
        ),
    ]
}

/// The whole effect as the host has previewed it. The host refuses a preview
/// of an older generation, so `before` still applies.
fn review_rows(
    language: UiLanguage,
    change: &Change,
    before: Option<&Choice>,
    discards: u16,
    removed: u16,
) -> Vec<String> {
    let (subject, effect) = effect(language, change, discards);
    let mut rows = vec![
        tr_for(
            language,
            "uia_learning_control.review",
            "This change is applied after your confirmation:",
        )
        .to_owned(),
        subject,
        effect,
    ];
    let learned = before
        .and_then(|choice| choice.preference.as_ref())
        .map(|preference| learned_value(language, preference.value));
    match change {
        Change::Configure {
            interval_seconds,
            budget,
            expires_at,
            ..
        } => {
            let policy = before
                .and_then(|choice| choice.row.as_ref())
                .and_then(|row| row.policy.as_ref());
            rows.extend(compared(
                language,
                policy.map(|policy| remaining_text(language, policy.remaining)),
                remaining_text(language, *budget),
            ));
            rows.extend(compared(
                language,
                policy.map(|policy| interval_text(language, policy.interval_seconds)),
                interval_text(language, *interval_seconds),
            ));
            rows.extend(compared(
                language,
                policy.map(|policy| end_text(language, policy.expires_at)),
                end_text(language, *expires_at),
            ));
        }
        Change::Correct { value, .. } => rows.extend(compared(
            language,
            learned.map(str::to_owned),
            learned_value(language, *value).into(),
        )),
        Change::SetManual { .. } | Change::Forget { .. } => {
            rows.extend(learned.map(|value| learned_text(language, value)));
        }
        Change::Pause {}
        | Change::Resume {}
        | Change::Pin { .. }
        | Change::Unpin { .. }
        | Change::Conversation { .. }
        | Change::Share { .. }
        | Change::Unshare { .. }
        | Change::Note { .. } => {}
    }
    // The text about the exclusion already names this number.
    let named = matches!(
        change,
        Change::Conversation {
            remember: false,
            ..
        }
    );
    if discards > 0 && !named {
        rows.push(tr_args_for(
            language,
            "uia_learning_control.discards",
            "Waiting messages that are removed: {count}",
            &[("count", &discards.to_string())],
        ));
    }
    if removed > 0 {
        rows.push(tr_args_for(
            language,
            "uia_learning_control.values_removed",
            "Learned values that are removed: {count}",
            &[("count", &removed.to_string())],
        ));
    }
    rows
}

fn share_label(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_learning_control.share", "Share this lesson")
}

fn take_back_label(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_learning_control.copy_remove", "Take back")
}

fn not_sent(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.share_not_sent",
        "The reason and the conversation are not sent.",
    )
}

fn taken_back(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.copy_remove_effect",
        "The copy is removed from the shared space, so the next recall there no longer finds it. Answers already given with it are not undone. Your note stays.",
    )
}

fn unreadable(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.copy_unreadable",
        "The text cannot be read now.",
    )
}

fn no_readers(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_learning_control.share_readers_none",
        "No assistant has the right to read this space yet.",
    )
}

fn space_text(language: UiLanguage, space: &str) -> String {
    tr_args_for(
        language,
        "uia_learning_control.share_space",
        "Shared space: {space}",
        &[("space", space)],
    )
}

fn write_end(language: UiLanguage, until: Option<Timestamp>) -> String {
    until.map_or_else(
        || {
            tr_for(
                language,
                "uia_learning_control.share_until_open",
                "This UIA may write there until you take the right back.",
            )
            .to_owned()
        },
        |time| {
            tr_args_for(
                language,
                "uia_learning_control.share_until",
                "This UIA may write there until: {time}",
                &[("time", &time_text(time))],
            )
        },
    )
}

fn sources_text(language: UiLanguage, sources: &[NoteSource]) -> String {
    let names: Vec<_> = sources
        .iter()
        .map(|source| note_source(language, *source))
        .collect();
    tr_args_for(
        language,
        "uia_learning_control.note_source",
        "Evidence: {sources}",
        &[("sources", &names.join(", "))],
    )
}

/// An unknown route is named as such and never left out.
fn reader_row(language: UiLanguage, reader: &Reader) -> String {
    let route = match (&reader.provider, &reader.model) {
        (Some(provider), Some(model)) => format!("{provider} / {model}"),
        _ => tr_for(
            language,
            "uia_learning_control.share_route_unknown",
            "Processing model unknown",
        )
        .to_owned(),
    };
    format!(
        "  {} · {} · {route}",
        reader.instance.as_str(),
        reader_state(language, reader.state)
    )
}

/// What leaves and who receives it, or what is taken back. None for a review
/// of another change.
fn share_rows(language: UiLanguage, change: &Change, result: &Outcome) -> Option<Vec<String>> {
    let Outcome::ShareReview {
        space,
        text,
        readers,
        until,
        sources,
        replaces,
        duplicate,
        ..
    } = result
    else {
        return None;
    };
    let shares = match change {
        Change::Share { .. } => true,
        Change::Unshare { .. } => false,
        _ => return None,
    };
    let head = if shares {
        tr_for(
            language,
            "uia_learning_control.share_exact",
            "Exactly this text leaves this assistant",
        )
    } else {
        tr_for(
            language,
            "uia_learning_control.copy_remove_exact",
            "This copy is taken back",
        )
    };
    let text = match text {
        Some(text) => text.as_str(),
        // Nobody confirms a text that is not shown.
        None if shares => return None,
        None => unreadable(language),
    };
    let mut rows = vec![
        tr_for(
            language,
            "uia_learning_control.review",
            "This change is applied after your confirmation:",
        )
        .to_owned(),
        format!("{head}:"),
        format!("  {text}"),
        space_text(language, space),
    ];
    if readers.is_empty() {
        rows.push(no_readers(language).into());
    } else {
        let receivers = tr_for(
            language,
            "uia_learning_control.share_receivers",
            "Assistants with a stored right to read",
        );
        rows.push(format!("{receivers}:"));
        rows.extend(readers.iter().map(|reader| reader_row(language, reader)));
    }
    if !shares {
        rows.push(taken_back(language).into());
        return Some(rows);
    }
    rows.push(sources_text(language, sources));
    rows.push(write_end(language, *until));
    if *replaces {
        rows.push(
            tr_for(
                language,
                "uia_learning_control.share_replaces",
                "An earlier copy of this lesson is replaced.",
            )
            .into(),
        );
    }
    if *duplicate {
        rows.push(
            tr_for(
                language,
                "uia_learning_control.share_duplicate",
                "The shared space already contains exactly this text.",
            )
            .into(),
        );
    }
    rows.extend([
        tr_for(
            language,
            "uia_learning_control.share_later",
            "Assistants that get the right to read later see it too.",
        )
        .to_owned(),
        not_sent(language).to_owned(),
        tr_for(
            language,
            "uia_learning_control.share_revocable",
            "You can take the copy back at any time.",
        )
        .to_owned(),
    ]);
    Some(rows)
}

/// Enough to tell two menu entries apart.
pub(super) fn shortened(text: &str) -> String {
    let mut chars = text.chars();
    let mut short: String = chars.by_ref().take(LABEL_CHARS).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

/// None for another result. A share is offered only where the host allows it.
fn notes_page(language: UiLanguage, owner: &str, reply: &Reply) -> Option<Page> {
    let Outcome::Notes { rows, next_offset } = &reply.result else {
        return None;
    };
    let mut page = Page::default();
    page.rows.push(
        tr_for(
            language,
            "uia_learning_control.notes_hint",
            "Notes are information and never give a permission. Only a confirmed, current lesson without a project or sensitive content can be shared.",
        )
        .into(),
    );
    if rows.is_empty() {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.notes_empty",
                "There are no notes.",
            )
            .into(),
        );
    }
    for note in rows {
        page.rows.extend(note_rows(language, note));
        if reply.writable && note.shareable {
            page.options.push(offer(
                format!("{} · {}", share_label(language), shortened(&note.text)),
                Action::ShareTo {
                    owner: owner.to_owned(),
                    expected: reply.generation,
                    note: note.id,
                    text: note.text.clone(),
                },
            ));
        }
    }
    if let Some(offset) = next_offset {
        page.options.push(offer(
            tr_for(language, "uia_learning_control.notes_more", "More notes"),
            Action::Notes {
                from: Some((*offset, reply.generation)),
            },
        ));
    }
    page.options.push(copies(language));
    page.options.push(back(language));
    Some(page)
}

fn note_rows(language: UiLanguage, note: &Note) -> Vec<String> {
    let mut rows = vec![
        note.text.clone(),
        format!(
            "{} · {}",
            note_assertion(language, note.assertion),
            note_state(language, note.state)
        ),
        tr_args_for(
            language,
            "uia_learning_control.note_reason",
            "Reason: {reason}",
            &[("reason", &note.reason)],
        ),
        sources_text(language, &note.sources),
    ];
    if let Some(project) = &note.project {
        rows.push(tr_args_for(
            language,
            "uia_learning_control.note_project",
            "Project: {project}",
            &[("project", project)],
        ));
    }
    rows.push(tr_args_for(
        language,
        "uia_learning_control.note_confidence",
        "Confidence: {value}",
        &[("value", confidence(language, note.confidence))],
    ));
    rows.push(tr_args_for(
        language,
        "uia_learning_control.sensitivity",
        "Sensitivity: {value}",
        &[("value", sensitivity(language, note.sensitivity))],
    ));
    rows.push(tr_args_for(
        language,
        "uia_learning_control.note_observed",
        "Recorded: {time}",
        &[("time", &known_time(language, note.observed_at))],
    ));
    rows.push(match note.valid_until {
        None => tr_for(
            language,
            "uia_learning_control.note_open_end",
            "No known end",
        )
        .into(),
        Some(time) if note.expired => tr_args_for(
            language,
            "uia_learning_control.note_expired",
            "Expired: {time}",
            &[("time", &time_text(time))],
        ),
        Some(time) => tr_args_for(
            language,
            "uia_learning_control.note_until",
            "Applies until: {time}",
            &[("time", &time_text(time))],
        ),
    });
    rows.push(
        if note.for_model {
            tr_for(
                language,
                "uia_learning_control.note_model",
                "The model may read this note if its field is also released.",
            )
        } else {
            tr_for(
                language,
                "uia_learning_control.note_owner_only",
                "The model does not get this note.",
            )
        }
        .into(),
    );
    std::iter::once(format!(
        "{} · {}",
        note_field(language, &note.field),
        learned_scope(language, note.scope)
    ))
    .chain(rows.into_iter().map(|row| format!("  {row}")))
    .collect()
}

/// The own copies in shared spaces. None for another result.
fn sharing_page(language: UiLanguage, owner: &str, reply: &Reply) -> Option<Page> {
    let Outcome::Sharing {
        copies,
        next_offset,
        ..
    } = &reply.result
    else {
        return None;
    };
    let mut page = Page::default();
    if copies.is_empty() {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.copies_empty",
                "This UIA has not shared any lesson.",
            )
            .into(),
        );
    }
    for copy in copies {
        page.rows.extend(copy_rows(language, copy));
        if reply.writable {
            let shown = copy
                .text
                .as_deref()
                .map_or_else(|| copy.fact.clone(), shortened);
            page.options.push(offer(
                format!("{} · {} · {shown}", take_back_label(language), copy.space),
                Action::Preview {
                    owner: owner.to_owned(),
                    expected: reply.generation,
                    change: Change::Unshare {
                        space: copy.space.clone(),
                        fact: copy.fact.clone(),
                        revision: copy.revision,
                    },
                    before: None,
                },
            ));
        }
    }
    if !reply.writable {
        page.rows.push(read_only(language).into());
    }
    if let Some(offset) = next_offset {
        page.options.push(offer(
            tr_for(
                language,
                "uia_learning_control.copies_more",
                "More shared lessons",
            ),
            Action::Sharing {
                from: Some(*offset),
            },
        ));
    }
    page.options.push(back(language));
    Some(page)
}

fn copy_rows(language: UiLanguage, copy: &SharedCopy) -> Vec<String> {
    let text = copy.text.as_deref().unwrap_or_else(|| unreadable(language));
    let mut rows = vec![
        space_text(language, &copy.space),
        format!("  {text}"),
        format!("  {}", time_text(copy.updated)),
    ];
    if copy.state == CopyState::SourceChanged {
        rows.push(format!(
            "  {}",
            tr_for(
                language,
                "uia_learning_control.copy_changed",
                "The source changed. Check this copy.",
            )
        ));
    }
    rows
}

/// Every space that this assistant may write lessons to. Choosing one only
/// asks for the review.
fn destination_page(
    language: UiLanguage,
    owner: &str,
    expected: u64,
    note: ContentDigest,
    text: &str,
    reply: &Reply,
) -> Option<Page> {
    let Outcome::Sharing { destinations, .. } = &reply.result else {
        return None;
    };
    let mut page = Page::default();
    page.rows.push(text.to_owned());
    if destinations.is_empty() {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.share_none",
                "This UIA may not write lessons to any shared space. First create a shared space in the memory settings. Then give this UIA the right to write lessons there and the other assistants the right to read.",
            )
            .into(),
        );
    } else {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.share_hint",
                "Choose the shared space. Every assistant with the right to read there receives the text. Nothing is sent before you confirm the review.",
            )
            .into(),
        );
    }
    for destination in destinations {
        page.rows.extend(destination_rows(language, destination));
        if reply.writable {
            page.options.push(offer(
                tr_args_for(
                    language,
                    "uia_learning_control.share_to",
                    "Check sharing to {space}",
                    &[("space", &destination.space)],
                ),
                Action::Preview {
                    owner: owner.to_owned(),
                    expected,
                    change: Change::Share {
                        note,
                        space: destination.space.clone(),
                        text: None,
                    },
                    before: None,
                },
            ));
        }
    }
    if !reply.writable {
        page.rows.push(read_only(language).into());
    }
    page.options.push(offer(
        tr_for(language, "uia_learning_control.notes", "Short notes"),
        Action::Notes { from: None },
    ));
    page.options.push(back(language));
    Some(page)
}

fn destination_rows(language: UiLanguage, destination: &Destination) -> [String; 3] {
    let names: Vec<_> = destination.readers.iter().map(|id| id.as_str()).collect();
    let names = names.join(", ");
    let unnamed = usize::from(destination.reader_count).saturating_sub(destination.readers.len());
    let readers = if destination.reader_count == 0 {
        no_readers(language).to_owned()
    } else if unnamed == 0 {
        tr_args_for(
            language,
            "uia_learning_control.share_readers",
            "Recipients: {names}",
            &[("names", &names)],
        )
    } else {
        tr_args_for(
            language,
            "uia_learning_control.share_readers_more",
            "Recipients: {names} and {count} more",
            &[("names", &names), ("count", &unnamed.to_string())],
        )
    };
    [
        space_text(language, &destination.space),
        format!("  {readers}"),
        format!("  {}", write_end(language, destination.until)),
    ]
}

fn receipt_text(language: UiLanguage, receipt: &str) -> String {
    tr_args_for(
        language,
        "uia_learning_control.receipt",
        "Receipt: {receipt}",
        &[("receipt", receipt)],
    )
}

fn activity_page(language: UiLanguage, reply: &Reply) -> Option<Page> {
    let Outcome::Activity { rows, next_offset } = &reply.result else {
        return None;
    };
    let mut page = Page::default();
    if rows.is_empty() {
        page.rows.push(
            tr_for(
                language,
                "uia_learning_control.activity_empty",
                "No activity recorded.",
            )
            .into(),
        );
    }
    for row in rows {
        page.rows.extend(activity_rows(language, row));
    }
    if let Some(offset) = next_offset {
        page.options.push(offer(
            tr_for(
                language,
                "uia_learning_control.activity_older",
                "Older entries",
            ),
            Action::Activity {
                from: Some((*offset, reply.generation)),
            },
        ));
    }
    page.options.push(back(language));
    Some(page)
}

fn activity_rows(language: UiLanguage, row: &ActivityRow) -> Vec<String> {
    let state = activity_state(language, row.state);
    let state = row.reason.map_or_else(
        || state.to_owned(),
        |reason| format!("{state} · {}", activity_reason(language, reason)),
    );
    let mut rows = vec![
        format!("{state} · {}", known_time(language, row.checked_at)),
        format!("  {}", place(language, row.slot)),
        format!("  {}", evidence_text(language, row.evidence.as_ref())),
    ];
    // Only a completed check moves the revision.
    if row.state == Progress::Completed {
        let versions = tr_args_for(
            language,
            "uia_learning_control.versions",
            "Personality version: {before} → {after}",
            &[
                ("before", &row.before.to_string()),
                ("after", &row.after.to_string()),
            ],
        );
        rows.push(format!("  {versions}"));
    }
    if let Some(receipt) = &row.receipt {
        rows.push(format!(
            "  {}",
            receipt_text(language, &receipt.to_string())
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;
    const REVIEWED: &str = "2026-01-02T10:01:00Z";

    fn style() -> serde_json::Value {
        json!({"field":"communication_style","scope":"instance"})
    }

    fn reply(result: serde_json::Value) -> serde_json::Result<Reply> {
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "generation":4, "persona_revision":7,
            "checked_at":"2026-01-02T10:00:00Z", "expires_at":"2026-01-02T10:01:30Z",
            "writable":true, "result":result,
        }))
    }

    /// One learned value with a permission that this device may narrow.
    fn status() -> serde_json::Value {
        json!({
            "kind":"status", "paused":false, "pending":2,
            "fields":[{"field":"communication_style","ceiling":"propose","owner_set":false,
                       "pinned":false}],
            "slots":[{"slot":style(), "mode":"propose", "incomplete":false, "policy":{
                "sources":["owner_messages"], "interval_seconds":3_600, "remaining":4,
                "expires_at":"2026-01-02T12:00:00Z", "allow_model":false,
                "allow_remote_review":true,
            }}],
            "preferences":[{"slot":style(), "value":"concise", "reference":"ef".repeat(32),
                            "explicit":false, "sensitivity":"unspecified"}],
            "conversation":{"remember":true},
        })
    }

    fn confirmed() -> Result<Confirmed, jiff::Error> {
        Ok(Confirmed {
            owner: "owner".into(),
            expected: 4,
            change: Change::Pause {},
            review: "cd".repeat(32),
            review_until: REVIEWED.parse()?,
            request_id: "request-1".into(),
            grant: NonZeroU64::MIN,
        })
    }

    fn action(option: &OptionRow) -> Option<&Action> {
        match &option.command {
            Command::Domain(Domain::LearningControl(action)) => Some(action),
            _ => None,
        }
    }

    fn changes(page: &Page) -> Vec<&Change> {
        page.options
            .iter()
            .filter_map(action)
            .filter_map(|action| match action {
                Action::Preview { change, .. } => Some(change),
                _ => None,
            })
            .collect()
    }

    fn has(page: &Page, line: &str) -> bool {
        page.rows.iter().any(|row| row.trim_start() == line)
    }

    #[test]
    fn an_unconfirmed_change_repeats_the_identical_request_only_in_time() -> TestResult {
        let ready = confirmed()?;
        let first = serde_json::to_value(apply(&ready))?;
        let before = ready
            .review_until
            .checked_sub(SignedDuration::from_secs(1))?;
        let page = unconfirmed_page(LANGUAGE, ready.clone(), before);
        let again: Vec<_> = page
            .options
            .iter()
            .filter(|option| matches!(action(option), Some(Action::Apply(_))))
            .collect();
        assert_eq!(again.len(), 1);
        assert!(again[0].confirmation.is_some());
        let Some(Action::Apply(second)) = action(again[0]) else {
            return Err("no second attempt".into());
        };
        assert_eq!(serde_json::to_value(apply(second))?, first);
        let end = ready.review_until;
        let page = unconfirmed_page(LANGUAGE, ready, end);
        assert_eq!(page.options.len(), 1);
        assert!(matches!(
            page.options.first().and_then(action),
            Some(Action::Open)
        ));
        Ok(())
    }

    #[test]
    fn the_exclusion_names_what_is_deleted_and_what_stays() {
        let exclude = |remember| Change::Conversation {
            thread: None,
            remember,
        };
        let text = review_rows(LANGUAGE, &exclude(false), None, 3, 0).join("\n");
        for part in [
            "Deleted now: 3 waiting learning messages and the stored summary",
            "Kept: the messages themselves, values already learned and facts already saved.",
            "nothing new from this conversation is learned, summarised or saved",
        ] {
            assert!(text.contains(part), "{part}");
        }
        // One number is not shown twice.
        assert!(!text.contains("Waiting messages that are removed"));
        let text = review_rows(LANGUAGE, &exclude(true), None, 0, 0).join("\n");
        assert!(text.contains("What was deleted does not come back."));
        assert_ne!(
            unchanged(LANGUAGE, Some(&exclude(false))),
            unchanged(LANGUAGE, Some(&exclude(true)))
        );
    }

    #[test]
    fn forgetting_names_the_end_of_the_permission() -> TestResult {
        let slot: Place = serde_json::from_value(style())?;
        for change in [Change::Forget { slot }, Change::SetManual { slot }] {
            let text = review_rows(LANGUAGE, &change, None, 2, 1).join("\n");
            for part in [
                "Communication style · everywhere",
                "This device cannot switch learning on again here.",
                "Waiting messages that are removed: 2",
                "Learned values that are removed: 1",
            ] {
                assert!(text.contains(part), "{part}");
            }
        }
        Ok(())
    }

    #[test]
    fn an_unknown_conversation_is_not_shown_as_remembered() -> TestResult {
        let mut unknown = status();
        unknown["conversation"] = serde_json::Value::Null;
        let mut excluded = status();
        excluded["conversation"] = json!({"remember":false});
        for (state, line, offered) in [
            (
                status(),
                "This conversation: included in learning and memory",
                vec![false],
            ),
            (
                unknown,
                "This conversation: unknown whether it is included in learning and memory",
                vec![false],
            ),
            (
                excluded,
                "This conversation: excluded from learning and memory",
                vec![true, false],
            ),
        ] {
            let page = overview_page(LANGUAGE, "owner", None, &reply(state)?).ok_or("view")?;
            assert!(has(&page, line), "{line}");
            let switches: Vec<_> = changes(&page)
                .into_iter()
                .filter_map(|change| match change {
                    Change::Conversation {
                        thread: None,
                        remember,
                    } => Some(*remember),
                    _ => None,
                })
                .collect();
            assert_eq!(switches, offered, "{line}");
        }
        Ok(())
    }

    /// The conversations that the switches on one page name.
    fn switches(page: &Page) -> Vec<(Option<&str>, bool)> {
        changes(page)
            .into_iter()
            .filter_map(|change| match change {
                Change::Conversation { thread, remember } => {
                    Some((thread.as_ref().map(AssistantThreadId::as_str), *remember))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_switch_names_the_conversation_on_display() -> TestResult {
        let house = AssistantThreadId::parse("house")?;
        let own = |remember: bool| json!({"thread":"house", "remember":remember});
        let unknown = "This conversation: unknown whether it is included in learning and memory";
        for (memory, line, offered) in [
            (
                own(true),
                "This conversation: included in learning and memory",
                vec![(Some("house"), false)],
            ),
            (
                own(false),
                "This conversation: excluded from learning and memory",
                vec![(Some("house"), true), (Some("house"), false)],
            ),
            // An older server says nothing, and another answer says nothing here.
            (
                serde_json::Value::Null,
                unknown,
                vec![(Some("house"), false)],
            ),
            (
                json!({"thread":"other", "remember":false}),
                unknown,
                vec![(Some("house"), false)],
            ),
            (
                json!({"remember":true}),
                unknown,
                vec![(Some("house"), false)],
            ),
        ] {
            let mut state = status();
            state["conversation"] = memory;
            let page =
                overview_page(LANGUAGE, "owner", Some(&house), &reply(state)?).ok_or("view")?;
            assert!(has(&page, line), "{line}");
            assert_eq!(switches(&page), offered, "{line}");
        }
        let mut state = status();
        state["conversation"] = own(true);
        let page = overview_page(LANGUAGE, "owner", None, &reply(state)?).ok_or("view")?;
        assert!(has(&page, unknown));
        assert_eq!(switches(&page), [(None, false)]);
        Ok(())
    }

    #[test]
    fn a_project_offers_no_switch_and_names_the_reason() -> TestResult {
        let project = AssistantThreadId::parse(&format!("project-{}", "ab".repeat(32)))?;
        let mut state = status();
        state["conversation"] = serde_json::Value::Null;
        let page =
            overview_page(LANGUAGE, "owner", Some(&project), &reply(state)?).ok_or("view")?;
        assert!(has(
            &page,
            "This conversation belongs to a project with its own memory. Learning from it cannot be switched here."
        ));
        assert!(
            !page
                .rows
                .iter()
                .any(|row| row.contains("This conversation:"))
        );
        assert!(switches(&page).is_empty());
        let offered = changes(&page);
        assert!(
            offered
                .iter()
                .any(|change| matches!(change, Change::Pause {}))
        );
        assert!(
            offered
                .iter()
                .any(|change| matches!(change, Change::Pin { .. }))
        );
        Ok(())
    }

    #[test]
    fn a_named_conversation_never_decides_about_a_correction() -> TestResult {
        let corrects = |state: serde_json::Value| -> Result<bool, Box<dyn std::error::Error>> {
            let choices = choices("owner", &reply(state)?);
            let [choice] = choices.as_slice() else {
                return Err("one choice".into());
            };
            let page = slot_page(LANGUAGE, choice);
            let offered = changes(&page)
                .into_iter()
                .any(|change| matches!(change, Change::Correct { .. }));
            assert_eq!(offered, choice.remembered == Some(true));
            Ok(offered)
        };
        assert!(corrects(status())?);
        let mut named = status();
        named["conversation"] = json!({"thread":"house", "remember":true});
        assert!(!corrects(named)?);
        Ok(())
    }

    #[test]
    fn a_step_belongs_to_one_conversation() -> TestResult {
        let (house, other) = (
            AssistantThreadId::parse("house")?,
            AssistantThreadId::parse("other")?,
        );
        let main = owner("server", &"assistant-1", &"definition", 5)?;
        // The owner of the main conversation stays the same.
        assert_eq!(owner_in(main.clone(), None)?, main);
        let named = owner_in(main.clone(), Some(&house))?;
        assert_ne!(named, main);
        assert_ne!(named, owner_in(main.clone(), Some(&other))?);
        let preview = |owner: &str| Action::Preview {
            owner: owner.to_owned(),
            expected: 4,
            change: Change::Pause {},
            before: None,
        };
        assert!(belongs(&preview(&named), &named));
        assert!(!belongs(&preview(&main), &named) && !belongs(&preview(&named), &main));
        Ok(())
    }

    #[test]
    fn a_refused_switch_of_a_named_conversation_leaves_the_main_one_alone() -> TestResult {
        let change = |thread| Change::Conversation {
            thread,
            remember: false,
        };
        let named = change(Some(AssistantThreadId::parse("house")?));
        let text = refused(LANGUAGE, Refusal::NotSupported, Some(&named));
        assert!(text.contains("The main conversation is not affected."));
        assert_ne!(
            text,
            refused(UiLanguage::German, Refusal::NotSupported, Some(&named))
        );
        for (reason, change) in [
            (Refusal::NotSupported, Some(&change(None))),
            (Refusal::NotSupported, None),
            (Refusal::Paused, Some(&named)),
        ] {
            assert_eq!(refused(LANGUAGE, reason, change), refusal(LANGUAGE, reason));
        }
        Ok(())
    }

    #[test]
    fn unknown_facts_stay_unknown() -> TestResult {
        let page = overview_page(LANGUAGE, "owner", None, &reply(status())?).ok_or("view")?;
        for line in [
            "Waiting messages: 2",
            "Mode: proposals",
            "Last check: no check recorded",
            "Learned: concise",
            "Evidence: source not recorded",
            "Sensitivity: unknown",
            "This value has no known end.",
        ] {
            assert!(has(&page, line), "{line}");
        }
        // The waiting messages are decided in the older review.
        assert!(
            page.options
                .iter()
                .any(|option| matches!(option.command, Command::Learning { .. }))
        );
        // A value without its slot row is still shown.
        let mut alone = status();
        alone["slots"] = json!([]);
        let page = overview_page(LANGUAGE, "owner", None, &reply(alone)?).ok_or("view")?;
        assert!(has(&page, "Mode: unknown") && has(&page, "Learned: concise"));
        Ok(())
    }

    #[test]
    fn a_slot_offers_only_narrower_limits_and_other_values() -> TestResult {
        let reply = reply(status())?;
        let choices = choices("owner", &reply);
        let [choice] = choices.as_slice() else {
            return Err("one choice".into());
        };
        let policy = choice.limitable().ok_or("policy")?;
        let page = slot_page(LANGUAGE, choice);
        let mut limits = 0;
        let mut values = Vec::new();
        for change in changes(&page) {
            match change {
                Change::Configure {
                    mode,
                    budget,
                    interval_seconds,
                    expires_at,
                    allow_model,
                    allow_remote_review,
                    ..
                } => {
                    limits += 1;
                    assert!(*mode == Mode::Propose && !allow_model && *allow_remote_review);
                    let narrower = [
                        *budget < policy.remaining,
                        *interval_seconds > policy.interval_seconds,
                        *expires_at < policy.expires_at,
                    ];
                    assert_eq!(narrower.iter().filter(|step| **step).count(), 1);
                    assert!(
                        *budget <= policy.remaining
                            && *interval_seconds >= policy.interval_seconds
                            && *expires_at <= policy.expires_at
                    );
                }
                Change::Correct { value, .. } => values.push(*value),
                _ => {}
            }
        }
        // Two smaller budgets, two longer intervals and one earlier end.
        assert_eq!(limits, 5);
        assert_eq!(
            values,
            [Value::Detailed, Value::Conversational, Value::Formal]
        );
        Ok(())
    }

    #[test]
    fn the_review_of_a_slot_names_the_old_state_too() -> TestResult {
        let reply = reply(status())?;
        let choices = choices("owner", &reply);
        let [choice] = choices.as_slice() else {
            return Err("one choice".into());
        };
        let review = |wanted: fn(&Change) -> bool| {
            slot_page(LANGUAGE, choice)
                .options
                .iter()
                .filter_map(action)
                .find_map(|action| match action {
                    Action::Preview { change, before, .. } if wanted(change) => {
                        Some(review_rows(LANGUAGE, change, before.as_deref(), 0, 0))
                    }
                    _ => None,
                })
        };
        let rows = review(|change| matches!(change, Change::Configure { .. })).ok_or("limit")?;
        assert_eq!(
            rows[3..],
            [
                "Before: Checks left: 4",
                "After: Checks left: 1",
                "At most one check every 1 h",
                "End of the permission: 2026-01-02T12:00:00Z",
            ]
        );
        let rows = review(|change| matches!(change, Change::Correct { .. })).ok_or("correct")?;
        assert_eq!(rows[3..], ["Before: concise", "After: detailed"]);
        let rows = review(|change| matches!(change, Change::Forget { .. })).ok_or("forget")?;
        assert_eq!(rows[3..], ["Learned: concise"]);
        Ok(())
    }

    #[test]
    fn a_reading_device_is_offered_no_change() -> TestResult {
        let mut reply = reply(status())?;
        reply.writable = false;
        let page = overview_page(LANGUAGE, "owner", None, &reply).ok_or("view")?;
        assert!(changes(&page).is_empty());
        assert!(has(&page, "This device can only read here."));
        for choice in choices("owner", &reply) {
            assert!(changes(&slot_page(LANGUAGE, &choice)).is_empty());
        }
        Ok(())
    }

    #[test]
    fn older_activity_belongs_to_the_first_page() -> TestResult {
        let page = activity_page(
            LANGUAGE,
            &reply(json!({"kind":"activity", "next_offset":32, "rows":[
                {"id":"ab".repeat(32), "slot":style(), "state":"completed", "before":6,
                 "after":7},
                {"id":"cd".repeat(32), "slot":style(), "state":"blocked", "reason":"budget_used",
                 "before":6, "after":6},
            ]}))?,
        )
        .ok_or("activity")?;
        assert!(has(&page, "Completed · time not recorded"));
        assert!(has(&page, "Blocked · no checks left · time not recorded"));
        let versions = page.rows.iter().filter(|row| row.contains("version"));
        assert_eq!(versions.count(), 1);
        assert!(matches!(
            page.options.first().and_then(action),
            Some(Action::Activity {
                from: Some((32, 4))
            })
        ));
        Ok(())
    }

    fn lesson(shareable: bool) -> serde_json::Value {
        json!({"id":"a1".repeat(32), "field":"lessons_learned", "text":"Check the plan first",
               "reason":"Two plans had gaps", "sources":["verified_work"],
               "assertion":"observed", "scope":"instance", "expired":false,
               "sensitivity":"normal", "for_model":false, "state":"active",
               "shareable":shareable})
    }

    fn sharing(destinations: serde_json::Value, copies: serde_json::Value) -> serde_json::Value {
        json!({"kind":"sharing", "destinations":destinations, "copies":copies})
    }

    fn share_review(text: Option<&str>) -> serde_json::Result<Outcome> {
        let mut review = json!({
            "kind":"share_review", "review":"cd".repeat(32), "review_until":REVIEWED,
            "space":"team", "sources":["verified_work"], "replaces":true, "duplicate":true,
            "readers":[
                {"instance":"assistant-2", "state":"active", "provider":"local",
                 "model":"small"},
                {"instance":"assistant-3", "state":"unavailable"},
            ],
        });
        if let Some(text) = text {
            review["text"] = json!(text);
        }
        serde_json::from_value(review)
    }

    fn share() -> serde_json::Result<Change> {
        serde_json::from_value(json!({"kind":"share", "note":"a1".repeat(32), "space":"team"}))
    }

    fn unshare() -> serde_json::Result<Change> {
        serde_json::from_value(
            json!({"kind":"unshare", "space":"team", "fact":"lesson-1", "revision":2}),
        )
    }

    #[test]
    fn a_note_shows_what_is_unknown_and_only_a_released_one_can_be_shared() -> TestResult {
        let mut open = lesson(true);
        open["id"] = json!("a2".repeat(32));
        let mut notes = reply(json!({"kind":"notes", "next_offset":2,
                                     "rows":[lesson(false), open]}))?;
        let page = notes_page(LANGUAGE, "owner", &notes).ok_or("notes")?;
        for line in [
            "Lesson from work · everywhere",
            "Check the plan first",
            "Observed · accepted",
            "Reason: Two plans had gaps",
            "Evidence: verified work",
            "Confidence: unknown",
            "Recorded: time not recorded",
            "No known end",
            "The model does not get this note.",
        ] {
            assert!(has(&page, line), "{line}");
        }
        let offered: Vec<_> = page.options.iter().filter_map(action).collect();
        assert!(matches!(
            offered.as_slice(),
            [
                Action::ShareTo { expected: 4, .. },
                Action::Notes { from: Some((2, 4)) },
                Action::Sharing { from: None },
                Action::Open,
            ]
        ));
        notes.writable = false;
        let page = notes_page(LANGUAGE, "owner", &notes).ok_or("notes")?;
        assert!(
            !page
                .options
                .iter()
                .filter_map(action)
                .any(|action| matches!(action, Action::ShareTo { .. }))
        );
        Ok(())
    }

    #[test]
    fn a_lesson_goes_only_to_a_space_that_the_owner_opened() -> TestResult {
        let Change::Share { note, .. } = share()? else {
            return Err("share".into());
        };
        let page = |destinations| -> Result<Page, Box<dyn std::error::Error>> {
            let reply = reply(sharing(destinations, json!([])))?;
            Ok(
                destination_page(LANGUAGE, "owner", 4, note, "Check the plan first", &reply)
                    .ok_or("spaces")?,
            )
        };
        let none = page(json!([]))?;
        assert!(changes(&none).is_empty());
        assert!(
            none.rows
                .iter()
                .any(|row| row.contains("First create a shared space"))
        );
        let some = page(json!([{"space":"team", "readers":["assistant-2"], "reader_count":9}]))?;
        assert!(has(&some, "Recipients: assistant-2 and 8 more"));
        assert!(has(
            &some,
            "This UIA may write there until you take the right back."
        ));
        // The stored wording is shared, so the request carries no text.
        assert!(matches!(
            changes(&some).as_slice(),
            [Change::Share { space, text: None, .. }] if space == "team"
        ));
        Ok(())
    }

    #[test]
    fn the_review_of_a_share_shows_the_text_and_every_reader() -> TestResult {
        let review = share_review(Some("Check the plan first"))?;
        let rows = share_rows(LANGUAGE, &share()?, &review).ok_or("review")?;
        assert_eq!(
            rows[1..],
            [
                "Exactly this text leaves this assistant:",
                "  Check the plan first",
                "Shared space: team",
                "Assistants with a stored right to read:",
                "  assistant-2 · Active · local / small",
                "  assistant-3 · Assistant not available · Processing model unknown",
                "Evidence: verified work",
                "This UIA may write there until you take the right back.",
                "An earlier copy of this lesson is replaced.",
                "The shared space already contains exactly this text.",
                "Assistants that get the right to read later see it too.",
                "The reason and the conversation are not sent.",
                "You can take the copy back at any time.",
            ]
        );
        // A text that is not shown is never confirmed.
        assert!(share_rows(LANGUAGE, &share()?, &share_review(None)?).is_none());
        assert!(share_rows(LANGUAGE, &Change::Pause {}, &review).is_none());
        let back = share_rows(LANGUAGE, &unshare()?, &share_review(None)?)
            .ok_or("withdrawal")?
            .join("\n");
        assert!(back.contains("The text cannot be read now."));
        assert!(back.contains("Answers already given with it are not undone."));
        Ok(())
    }

    #[test]
    fn an_own_copy_can_be_taken_back_and_shows_a_changed_source() -> TestResult {
        let copies = json!([
            {"space":"team", "fact":"lesson-1", "revision":2,
             "updated":"2026-01-02T09:00:00Z", "state":"source_changed"},
        ]);
        let mut reply = reply(sharing(json!([]), copies))?;
        let page = sharing_page(LANGUAGE, "owner", &reply).ok_or("copies")?;
        assert!(has(&page, "The text cannot be read now."));
        assert!(has(&page, "The source changed. Check this copy."));
        assert!(!has(&page, "This UIA has not shared any lesson."));
        assert!(changes(&page) == [&unshare()?]);
        reply.writable = false;
        let page = sharing_page(LANGUAGE, "owner", &reply).ok_or("copies")?;
        assert!(changes(&page).is_empty());
        // Another answer is never read as an empty list.
        reply.result = serde_json::from_value(json!({"kind":"conflict"}))?;
        assert!(sharing_page(LANGUAGE, "owner", &reply).is_none());
        assert!(notes_page(LANGUAGE, "owner", &reply).is_none());
        Ok(())
    }

    #[test]
    fn a_share_is_repeated_with_the_identical_request() -> TestResult {
        for change in [share()?, unshare()?] {
            let ready = Confirmed {
                change,
                ..confirmed()?
            };
            let first = serde_json::to_value(apply(&ready))?;
            let before = ready
                .review_until
                .checked_sub(SignedDuration::from_secs(1))?;
            let page = unconfirmed_page(LANGUAGE, ready, before);
            let Some(Action::Apply(again)) = page.options.first().and_then(action) else {
                return Err("no second attempt".into());
            };
            assert_eq!(serde_json::to_value(apply(again))?, first);
        }
        Ok(())
    }

    #[test]
    fn a_share_of_another_owner_is_refused() -> TestResult {
        let Change::Share { note, .. } = share()? else {
            return Err("share".into());
        };
        let to = Action::ShareTo {
            owner: "owner".into(),
            expected: 4,
            note,
            text: String::new(),
        };
        assert!(belongs(&to, "owner") && !belongs(&to, "other"));
        Ok(())
    }

    #[test]
    fn a_preview_of_another_owner_is_refused() -> TestResult {
        let own = owner("server", &"assistant-1", &"definition", 5)?;
        let preview = |owner: &str| Action::Preview {
            owner: owner.to_owned(),
            expected: 4,
            change: Change::Pause {},
            before: None,
        };
        assert!(belongs(&preview(&own), &own));
        for other in [
            owner("other", &"assistant-1", &"definition", 5)?,
            owner("server", &"assistant-2", &"definition", 5)?,
            owner("server", &"assistant-1", &"other", 5)?,
            owner("server", &"assistant-1", &"definition", 6)?,
        ] {
            assert!(!belongs(&preview(&other), &own));
        }
        assert!(!belongs(&Action::Apply(Box::new(confirmed()?)), &own));
        for choice in choices("owner", &reply(status())?) {
            assert!(!belongs(&Action::Slot(Box::new(choice)), &own));
        }
        Ok(())
    }

    #[test]
    fn a_missing_right_does_not_look_like_a_lost_function() {
        assert_eq!(
            missing(&SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied)),
            Some(Missing::Right)
        );
        assert_eq!(
            missing(&SdkError::RemoteCall(RemoteCallErrorKind::Busy)),
            None
        );
    }
}
