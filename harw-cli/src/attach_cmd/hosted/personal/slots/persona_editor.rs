//! Identity and personality of the assistant. Every step carries its own typed
//! input, so nothing is kept here. A change is previewed, confirmed and sent
//! once. A lost answer is shown as unconfirmed, and only the owner can send
//! exactly the same change again. Entries, files and refusals never end the
//! selection, because that would lose the draft.

use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _, path::Path, time::Instant};

use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            persona_editor::{
                Action, AgeMode, Confirmed, Draft, ImportForm, Input, Kind, Target, anniversary,
                document, field, initiative, kind, learned_field, learned_scope, learned_value,
                learning_rule, origin, refusal, source, title, value_text,
            },
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::SessionId;
use harwness_sdk::{
    AssistantLearnedField as LearnedField, AssistantPersonaAge as Age,
    AssistantPersonaAnniversary as Anniversary, AssistantPersonaChange as Change,
    AssistantPersonaDifference as Difference, AssistantPersonaDocument as Document,
    AssistantPersonaEdit as Edit, AssistantPersonaEditorAction as Call,
    AssistantPersonaEditorReply as Reply, AssistantPersonaEditorRequest as Request,
    AssistantPersonaEditorResult as Outcome, AssistantPersonaField as Field,
    AssistantPersonaFieldRow as Row, AssistantPersonaHistoryRow as HistoryRow,
    AssistantPersonaInitiative as Initiative,
    AssistantPersonaLearnedDifference as LearnedDifference, AssistantPersonaLearning as Learning,
    AssistantPersonaLearningMode as LearningMode, AssistantPersonaOrigin as Origin,
    AssistantPersonaUnmapped as Unmapped, AssistantPersonaValue as Value, RemoteCallErrorKind,
    RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, View, digest,
    projection_deadline,
};
use super::{Handled, Slot};
use crate::personal_uia_persona::Import;

/// The menu entry is only a candidate. The host decides about the right.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.persona_editor(action))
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

/// The entries that a check without an effect leads back to.
enum Entries {
    Draft(Box<Draft>),
    Import(Box<ImportForm>),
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

/// Binds a draft to one assistant on one server. The display name is left out,
/// because a change of the name must not cut off its own repetition.
fn owner(
    binding: &str,
    instance: &impl Serialize,
    definition: &impl Serialize,
    revision: impl Serialize,
) -> Result<String, String> {
    digest(&(
        "harw.cli.personal.persona-editor.v1",
        binding,
        instance,
        definition,
        revision,
    ))
}

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::PersonaEditor(action)),
        confirmation: None,
    }
}

/// Opens a local editor. It only leads back to one of the actions here.
fn enter(label: impl Into<String>, target: Target) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Persona(Input::new(target)))),
        confirmation: None,
    }
}

fn reload(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_persona_editor.reload", "Reload"),
        Action::Open,
    )
}

fn learning_row(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_persona_editor.learning", "Learning rule"),
        Action::Learning,
    )
}

fn history_row(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_persona_editor.history", "History"),
        Action::History { before: None },
    )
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
    async fn persona_editor(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let owner = self.persona_owner()?;
        // Entries never reach another assistant or another server.
        let belongs = match &action {
            Action::Open | Action::Learning | Action::History { .. } | Action::Export { .. } => {
                true
            }
            Action::Draft(draft) | Action::Field { draft, .. } => draft.owner == owner,
            Action::Preview { owner: of, .. } => *of == owner,
            Action::Apply(ready) => ready.owner == owner,
            Action::Import { form, .. } => form.owner == owner,
        };
        if !belongs {
            return self.persona_notice(
                "changed",
                vec![
                    self.label(
                        "uia_persona_editor.foreign",
                        "These entries belong to another UIA or to an older state of this one. Nothing was sent.",
                    )
                    .into(),
                ],
            );
        }
        match action {
            Action::Open => self.persona_open(owner).await,
            Action::Draft(draft) => self.persona_draft(&draft, Vec::new()),
            Action::Field { draft, field } => {
                let mut report = self.persona_report("field")?;
                field_page(self.language, &draft, field).put(&mut report);
                Ok(report)
            }
            Action::Preview {
                owner,
                expected,
                change,
                draft,
            } => {
                self.persona_preview(owner, expected, change, draft.map(Entries::Draft))
                    .await
            }
            Action::Apply(ready) => self.persona_apply(*ready).await,
            Action::Learning => self.persona_learning(owner).await,
            Action::History { before } => self.persona_history(owner, before).await,
            Action::Import { form, check: false } => self.persona_import(&form, Vec::new()),
            Action::Import { form, check: true } => match read_import(self.language, &form) {
                Ok(change) => {
                    let expected = form.expected;
                    self.persona_preview(owner, expected, change, Some(Entries::Import(form)))
                        .await
                }
                Err(notice) => self.persona_import(&form, vec![notice]),
            },
            Action::Export { path } => self.persona_export(Path::new(&path)).await,
        }
    }

    fn persona_owner(&self) -> Result<String, String> {
        let row = self.selected()?;
        owner(
            self.store.binding(),
            &row.instance,
            &row.definition,
            row.config_revision,
        )
    }

    /// One exchange. It is never repeated here.
    async fn persona_call(&self, action: Call) -> Result<Answer, String> {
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
            .persona_editor_if_current(&self.selection, grant, action, || {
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
        let stored = matches!(reply.result, Outcome::Applied { .. });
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

    /// The limits of a request. A wrong entry must not look like a lost call.
    fn persona_valid(&self, action: &Call) -> Result<bool, String> {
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

    fn persona_report(&self, status: &str) -> Result<Report, String> {
        self.report(title(self.language), json!({ "status": status }))
    }

    /// The outcome of a change is shown even if the selection ended meanwhile.
    fn persona_result(&self, status: &str) -> Report {
        self.persona_report(status).unwrap_or_else(|_| Report {
            view: View {
                title: title(self.language).into(),
                ..View::default()
            },
            json: json!({"version": 1, "data": {"status": status}}),
            cli_notes: Vec::new(),
        })
    }

    /// Some sentences and the way back to a fresh read.
    fn persona_notice(&self, status: &str, rows: Vec<String>) -> Result<Report, String> {
        let mut report = self.persona_report(status)?;
        report.view.rows.extend(rows);
        report.view.options.push(reload(self.language));
        Ok(report)
    }

    /// The entries of a draft, under what happened to them.
    fn persona_draft(&self, draft: &Draft, notice: Vec<String>) -> Result<Report, String> {
        let mut report = self.persona_report("draft")?;
        report.view.rows.extend(notice);
        draft_page(self.language, draft).put(&mut report);
        Ok(report)
    }

    /// A step without an effect. The entries stay available.
    fn persona_back(
        &self,
        status: &str,
        entries: Option<&Entries>,
        notice: Vec<String>,
    ) -> Result<Report, String> {
        match entries {
            Some(Entries::Draft(draft)) => self.persona_draft(draft, notice),
            Some(Entries::Import(form)) => self.persona_import(form, notice),
            None => self.persona_notice(status, notice),
        }
    }

    /// A withdrawn device grant looks the same, so the permissions are read
    /// first.
    async fn persona_missing(
        &mut self,
        missing: Missing,
        entries: Option<&Entries>,
    ) -> Result<Report, String> {
        self.refresh(None).await?;
        self.require(Capability::ReadConversation)?;
        if missing == Missing::Right {
            let notice = self.label(
                "uia_persona_editor.no_access",
                "The server refused this request. The state may have changed, or this device is not an owner device.",
            );
            return self.persona_back("no_access", entries, vec![notice.into()]);
        }
        let mut report = self.persona_report("not_offered")?;
        report.view.rows.push(
            self.label(
                "uia_persona_editor.not_offered",
                "This server does not offer this function. It needs a newer harw version and a running gateway.",
            )
            .into(),
        );
        // An older server can still name the revision.
        if self.require(Capability::ReadPersonaRevision).is_ok() {
            report.view.options.push(OptionRow {
                label: self
                    .label(
                        "uia_persona_editor.show_revision",
                        "Show the current revision",
                    )
                    .into(),
                command: Command::Persona,
                confirmation: None,
            });
        }
        Ok(report)
    }

    /// The command runs on the server only. It is shown and never executed.
    fn persona_read_only(&self) -> Result<Vec<String>, String> {
        let row = self.selected()?;
        Ok(vec![
            self.label(
                "uia_persona_editor.read_only",
                "This device can only read here. To allow changes, run this on the server, check the preview, then repeat it with the --confirm value shown:",
            )
            .into(),
            format!(
                "harw uia persona --device {} --instance {} remote-edit --access edit",
                self.source.enrollment.local.node_id().as_str(),
                row.instance.key.instance_id.as_str()
            ),
        ])
    }

    async fn persona_open(&mut self, owner: String) -> Result<Report, String> {
        let reply = match self.persona_call(Call::Show {}).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.persona_missing(missing, None).await,
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let language = self.language;
        let mut report = self.persona_report("view")?;
        report
            .view
            .rows
            .extend(view_rows(language, &reply).ok_or(CHANGED)?);
        let Outcome::View { fields, .. } = reply.result else {
            return Err(CHANGED.into());
        };
        let expected = reply.persona_revision;
        if reply.writable {
            let draft = Draft::new(owner.clone(), expected, fields);
            report.view.options.extend(edit_options(language, &draft));
            report.view.options.push(offer(
                tr_for(language, "uia_persona_editor.import", "Import from files"),
                Action::Import {
                    form: Box::new(ImportForm {
                        owner,
                        expected,
                        ..ImportForm::default()
                    }),
                    check: false,
                },
            ));
        } else {
            report.view.rows.extend(self.persona_read_only()?);
        }
        report.view.options.push(learning_row(language));
        report.view.options.push(history_row(language));
        report.view.options.push(enter(
            tr_for(language, "uia_persona_editor.export", "Export to a file"),
            Target::Export,
        ));
        report.view.options.push(reload(language));
        Ok(report)
    }

    async fn persona_learning(&mut self, owner: String) -> Result<Report, String> {
        let reply = match self.persona_call(Call::ShowLearning {}).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.persona_missing(missing, None).await,
            // An older server and a server that cannot read look the same.
            Answer::Lost => {
                let notice = self.label(
                    "uia_persona_editor.learning_unavailable",
                    "The learning rule is not available on this server at the moment. That does not mean that none applies.",
                );
                return self.persona_notice("unavailable", vec![notice.into()]);
            }
        };
        let mut report = self.persona_report("learning")?;
        learning_page(self.language, &owner, &reply)
            .ok_or(CHANGED)?
            .put(&mut report);
        if !reply.writable {
            report.view.rows.extend(self.persona_read_only()?);
        }
        Ok(report)
    }

    async fn persona_preview(
        &mut self,
        owner: String,
        expected: u64,
        change: Change,
        entries: Option<Entries>,
    ) -> Result<Report, String> {
        let language = self.language;
        let call = Call::Preview {
            expected,
            change: change.clone(),
        };
        if !self.persona_valid(&call)? {
            let notice = tr_for(
                language,
                "uia_persona_editor.invalid",
                "Check your input. A value is too long, repeated or not allowed.",
            );
            return self.persona_back("invalid", entries.as_ref(), vec![notice.into()]);
        }
        let (reply, start) = match self.persona_call(call).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Missing(missing) => {
                return self.persona_missing(missing, entries.as_ref()).await;
            }
            Answer::Lost => return self.persona_unanswered(entries.as_ref()),
        };
        let Some(rows) = review_rows(language, &reply.result) else {
            return self.persona_outcome(reply.result, entries).await;
        };
        // The rule for learning has a review of its own. Neither one stands for
        // the other.
        let learning = matches!(change, Change::Learning { .. });
        let (review, review_until, share_name) = match &reply.result {
            Outcome::Review {
                review,
                review_until,
                name_becomes_visible,
                ..
            } if !learning => (review, review_until, *name_becomes_visible),
            Outcome::LearningReview {
                review,
                review_until,
                ..
            } if learning => (review, review_until, false),
            _ => return Err(CHANGED.into()),
        };
        let Ok(until) =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(*review_until))
        else {
            return self.persona_back("expired", entries.as_ref(), vec![ended(language)]);
        };
        // Only a review shortens the page. Other pages keep the lease.
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let draft = match entries {
            Some(Entries::Draft(draft)) => Some(draft),
            Some(Entries::Import(_)) | None => None,
        };
        let label = if share_name {
            tr_for(
                language,
                "uia_persona_editor.apply_share",
                "Save this change and show the new name to others",
            )
        } else {
            tr_for(language, "uia_persona_editor.apply", "Save this change")
        };
        let ready = Confirmed {
            owner,
            expected,
            change,
            review: review.clone(),
            review_until: *review_until,
            // Made once for this preview and never again.
            request_id: SessionId::new().as_str().to_owned(),
            share_name,
            grant: reply.grant_revision,
            draft: draft.clone(),
        };
        let mut report = self.persona_report("review")?;
        // The confirmation repeats everything that the host has previewed.
        report.view.options.push(OptionRow {
            confirmation: Some(rows.join("\n")),
            ..offer(label, Action::Apply(Box::new(ready)))
        });
        if let Some(draft) = draft {
            report.view.options.push(back(language, &draft));
        }
        report.view.options.push(reload(language));
        report.view.rows.extend(rows);
        Ok(report)
    }

    /// Nothing was sent that could have an effect.
    fn persona_unanswered(&self, entries: Option<&Entries>) -> Result<Report, String> {
        let notice = self.label(
            "uia_persona_editor.unanswered",
            "The server did not answer. Nothing was changed.",
        );
        self.persona_back("unavailable", entries, vec![notice.into()])
    }

    async fn persona_apply(&mut self, ready: Confirmed) -> Result<Report, String> {
        self.require_grant(ready.grant)?;
        let language = self.language;
        if !open(&ready, Timestamp::now()) {
            let entries = ready.draft.map(Entries::Draft);
            let mut report =
                self.persona_back("expired", entries.as_ref(), vec![ended(language)])?;
            report.view.options.push(history_row(language));
            return Ok(report);
        }
        let reply = match self.persona_call(apply(&ready)).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(_) | Answer::Lost => {
                let mut report = self.persona_result("unconfirmed");
                unconfirmed_page(language, ready, Timestamp::now()).put(&mut report);
                return Ok(report);
            }
        };
        let Outcome::Applied {
            revision,
            receipt,
            replayed,
        } = &reply.result
        else {
            return self
                .persona_outcome(reply.result, ready.draft.map(Entries::Draft))
                .await;
        };
        let (key, english) = if *replayed {
            (
                "uia_persona_editor.replayed",
                "This change was already saved as revision {revision}.",
            )
        } else {
            (
                "uia_persona_editor.applied",
                "The change was saved as revision {revision}.",
            )
        };
        let mut report = self.persona_result("applied");
        report.view.rows.push(tr_args_for(
            language,
            key,
            english,
            &[("revision", &revision.to_string())],
        ));
        report
            .view
            .rows
            .push(receipt_text(language, &receipt.to_string()));
        report.view.options.push(history_row(language));
        report.view.options.push(reload(language));
        Ok(report)
    }

    /// Exactly what the host reports. Nothing was stored in all these cases.
    async fn persona_outcome(
        &mut self,
        result: Outcome,
        entries: Option<Entries>,
    ) -> Result<Report, String> {
        let language = self.language;
        let (status, notice) = match result {
            Outcome::Conflict {} => return self.persona_conflict(entries).await,
            Outcome::Protected {} => ("protected", self.persona_read_only()?),
            Outcome::Unchanged {} => (
                "unchanged",
                vec![
                    tr_for(
                        language,
                        "uia_persona_editor.unchanged",
                        "This already applies. Nothing changes.",
                    )
                    .into(),
                ],
            ),
            Outcome::Refused { reason, field: at } => {
                let reason = refusal(language, reason);
                let text = at.map_or_else(
                    || reason.to_owned(),
                    |at| format!("{}: {reason}", field(language, at)),
                );
                ("refused", vec![text])
            }
            _ => return Err(CHANGED.into()),
        };
        self.persona_back(status, entries.as_ref(), notice)
    }

    /// The entries stay and are compared with the current values. Reads once
    /// and sends no change.
    async fn persona_conflict(&mut self, entries: Option<Entries>) -> Result<Report, String> {
        let language = self.language;
        let notice = tr_for(
            language,
            "uia_persona_editor.conflict",
            "The personality has changed on the server. This change was not saved.",
        )
        .to_owned();
        let Some(entries) = entries else {
            return self.persona_notice("conflict", vec![notice]);
        };
        let reply = match self.persona_call(Call::Show {}).await {
            Ok(Answer::Reply(reply, _)) => *reply,
            // The next check finds the same conflict and reads again.
            _ => return self.persona_back("conflict", Some(&entries), vec![notice]),
        };
        let Outcome::View { fields, .. } = reply.result else {
            return self.persona_back("conflict", Some(&entries), vec![notice]);
        };
        let mut rows = vec![notice];
        let next = match entries {
            Entries::Draft(draft) => {
                let (next, compared) = rebase(language, *draft, reply.persona_revision, fields);
                rows.extend(compared);
                Entries::Draft(Box::new(next))
            }
            // The files are read and previewed again for the new revision.
            Entries::Import(mut form) => {
                form.expected = reply.persona_revision;
                Entries::Import(form)
            }
        };
        self.persona_back("conflict", Some(&next), rows)
    }

    async fn persona_history(
        &mut self,
        owner: String,
        before: Option<u64>,
    ) -> Result<Report, String> {
        let reply = match self.persona_call(Call::History { before }).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.persona_missing(missing, None).await,
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let mut report = self.persona_report("history")?;
        history_page(self.language, &owner, &reply)
            .ok_or(CHANGED)?
            .put(&mut report);
        Ok(report)
    }

    fn persona_import(&self, form: &ImportForm, notice: Vec<String>) -> Result<Report, String> {
        let mut report = self.persona_report("import")?;
        report.view.rows.extend(notice);
        import_page(self.language, form).put(&mut report);
        Ok(report)
    }

    async fn persona_export(&mut self, path: &Path) -> Result<Report, String> {
        let language = self.language;
        // Ask first, so that a refused path needs no reply.
        if taken(path).await {
            return self.persona_unwritten();
        }
        let reply = match self.persona_call(Call::Export {}).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => return self.persona_missing(missing, None).await,
            Answer::Lost => return self.persona_unanswered(None),
        };
        let Outcome::Exported { toml, .. } = &reply.result else {
            return self.persona_outcome(reply.result, None).await;
        };
        let (target, text) = (path.to_path_buf(), toml.clone());
        let written =
            tokio::task::spawn_blocking(move || write_new(&target, text.as_bytes())).await;
        if !matches!(written, Ok(Ok(()))) {
            return self.persona_unwritten();
        }
        self.persona_notice(
            "exported",
            vec![
                tr_args_for(
                    language,
                    "uia_persona_editor.exported",
                    "Exported to {path}",
                    &[("path", &path.display().to_string())],
                ),
                tr_for(
                    language,
                    "uia_persona_editor.export_learned",
                    "Learned values are not included.",
                )
                .into(),
                tr_for(
                    language,
                    "uia_persona_editor.export_empty",
                    "Lists that are empty on purpose are not included.",
                )
                .into(),
            ],
        )
    }

    fn persona_unwritten(&self) -> Result<Report, String> {
        let notice = self.label(
            "uia_persona_editor.export_failed",
            "The new file could not be written completely. An existing file is never replaced. Choose another path.",
        );
        let mut report = self.persona_notice("not_exported", vec![notice.into()])?;
        report.view.options.insert(
            0,
            enter(
                self.label("uia_persona_editor.export", "Export to a file"),
                Target::Export,
            ),
        );
        Ok(report)
    }
}

/// Whether something already has this name, also a link. The check may block,
/// so it leaves the runtime. An unfinished check refuses the path.
async fn taken(path: &Path) -> bool {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::symlink_metadata(path).is_ok())
        .await
        .unwrap_or(true)
}

/// A new private file. An existing file, also a link, stays untouched.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The text of the chosen files as one change, or what is wrong with them.
fn read_import(language: UiLanguage, form: &ImportForm) -> Result<Change, String> {
    fn chosen(path: &str) -> Option<&Path> {
        (!path.is_empty()).then(|| Path::new(path))
    }
    let toml = chosen(&form.toml);
    let markdown = [&form.identity, &form.personality, &form.user].map(|path| chosen(path));
    if toml.is_some() == markdown.iter().any(Option::is_some) {
        return Err(tr_for(
            language,
            "uia_persona_editor.import_source",
            "Choose either the TOML file or at least one of the other documents.",
        )
        .into());
    }
    for path in toml.into_iter().chain(markdown.into_iter().flatten()) {
        // Opening a pipe would wait for its other end.
        if !std::fs::metadata(path).is_ok_and(|data| data.is_file()) {
            return Err(tr_args_for(
                language,
                "uia_persona_editor.import_no_file",
                "This is not a readable file: {path}",
                &[("path", &path.display().to_string())],
            ));
        }
    }
    let lf = |text: String| text.replace("\r\n", "\n");
    Ok(match Import::read(language, toml, markdown)? {
        Import::Toml(text) => Change::ImportToml { text: lf(text) },
        Import::Markdown {
            identity,
            personality,
            user,
        } => Change::ImportMarkdown {
            identity: identity.map(lf),
            personality: personality.map(lf),
            user: user.map(lf),
        },
    })
}

/// Another attempt is byte for byte the same request.
fn apply(ready: &Confirmed) -> Call {
    Call::Apply {
        expected: ready.expected,
        change: ready.change.clone(),
        review: ready.review.clone(),
        review_until: ready.review_until,
        request_id: ready.request_id.clone(),
        share_name: ready.share_name,
    }
}

fn open(ready: &Confirmed, now: Timestamp) -> bool {
    now < ready.review_until
}

fn ended(language: UiLanguage) -> String {
    tr_for(
        language,
        "uia_persona_editor.ended",
        "The time for this confirmation is over. Nothing was sent now. If an earlier attempt was not confirmed, check the history first.",
    )
    .into()
}

/// A second attempt is the owner's decision and only possible in time.
fn unconfirmed_page(language: UiLanguage, ready: Confirmed, now: Timestamp) -> Page {
    let mut page = Page::default();
    page.rows.push(
        tr_for(
            language,
            "uia_persona_editor.unconfirmed",
            "The change is not confirmed. It may already be saved. Check the history before you decide.",
        )
        .into(),
    );
    if open(&ready, now) {
        page.options.push(OptionRow {
            confirmation: Some(
                tr_for(
                    language,
                    "uia_persona_editor.again_confirm",
                    "Send exactly the same change once more? The server saves it only once.",
                )
                .into(),
            ),
            ..offer(
                tr_for(
                    language,
                    "uia_persona_editor.again",
                    "Send the same change again",
                ),
                Action::Apply(Box::new(ready)),
            )
        });
    }
    page.options.push(history_row(language));
    page.options.push(reload(language));
    page
}

/// None is not set, which differs from an empty list.
fn shown(language: UiLanguage, value: Option<&Value>) -> String {
    value.map_or_else(
        || origin(language, Origin::Unset).to_owned(),
        |value| value_text(language, value),
    )
}

/// A value for one language always names it.
fn name(language: UiLanguage, of: Field, tag: Option<&str>) -> String {
    let name = field(language, of);
    tag.map_or_else(|| name.to_owned(), |tag| format!("{name} ({tag})"))
}

fn known(language: UiLanguage, value: Option<String>) -> String {
    value.unwrap_or_else(|| tr_for(language, "uia_persona_editor.unknown", "not known").to_owned())
}

fn revision_text(language: UiLanguage, revision: u64) -> String {
    tr_args_for(
        language,
        "uia_persona_editor.revision",
        "Revision {revision}",
        &[("revision", &revision.to_string())],
    )
}

fn receipt_text(language: UiLanguage, receipt: &str) -> String {
    tr_args_for(
        language,
        "uia_persona_editor.receipt",
        "Receipt: {receipt}",
        &[("receipt", receipt)],
    )
}

fn view_rows(language: UiLanguage, reply: &Reply) -> Option<Vec<String>> {
    let Outcome::View {
        fields,
        created_at,
        age_years,
        next_anniversary,
    } = &reply.result
    else {
        return None;
    };
    let mut rows = vec![revision_text(language, reply.persona_revision)];
    rows.extend(fields.iter().map(|row| {
        let name = name(language, row.field, row.language.as_deref());
        let from = origin(language, row.origin);
        row.value.as_ref().map_or_else(
            || format!("{name}: {from}"),
            |value| format!("{name}: {} · {from}", value_text(language, value)),
        )
    }));
    if fields.iter().any(|row| row.language.is_some()) {
        rows.push(
            tr_for(
                language,
                "uia_persona_editor.language_note",
                "Values for one language only change through an import.",
            )
            .into(),
        );
    }
    rows.push(tr_args_for(
        language,
        "uia_persona_editor.age_now",
        "Age today: {age}",
        &[(
            "age",
            &known(language, age_years.map(|age| age.to_string())),
        )],
    ));
    rows.push(tr_args_for(
        language,
        "uia_persona_editor.anniversary_next",
        "Next anniversary: {date}",
        &[(
            "date",
            &known(language, next_anniversary.map(|date| date.to_string())),
        )],
    ));
    // This is the age of the installation and not of the persona.
    rows.push(tr_args_for(
        language,
        "uia_persona_editor.created",
        "This UIA was created: {time}",
        &[(
            "time",
            &known(language, created_at.map(|time| time.to_string())),
        )],
    ));
    Some(rows)
}

/// One row for each field that this host can edit. A row for one language is
/// not among them, because an edit cannot name a language.
fn edit_options(language: UiLanguage, draft: &Draft) -> Vec<OptionRow> {
    draft
        .rows
        .iter()
        .filter(|row| row.language.is_none())
        .map(|row| {
            offer(
                tr_args_for(
                    language,
                    "uia_persona_editor.edit",
                    "Edit: {field}",
                    &[("field", field(language, row.field))],
                ),
                Action::Field {
                    draft: Box::new(draft.clone()),
                    field: row.field,
                },
            )
        })
        .collect()
}

fn back(language: UiLanguage, draft: &Draft) -> OptionRow {
    offer(
        tr_for(language, "uia_persona_editor.back", "Back to your entries"),
        Action::Draft(Box::new(draft.clone())),
    )
}

fn wanted(language: UiLanguage, edit: &Edit) -> String {
    match edit {
        Edit::Inherit {} => tr_for(
            language,
            "uia_persona_editor.inherit",
            "Use the inherited value",
        )
        .into(),
        Edit::Set { value } => value_text(language, value),
    }
}

fn before_text(language: UiLanguage, value: Option<&Value>) -> String {
    let text = tr_args_for(
        language,
        "uia_persona_editor.before",
        "Before: {value}",
        &[("value", &shown(language, value))],
    );
    format!("  {text}")
}

fn now_text(language: UiLanguage, value: Option<&Value>) -> String {
    let text = tr_args_for(
        language,
        "uia_persona_editor.now",
        "Now: {value}",
        &[("value", &shown(language, value))],
    );
    format!("  {text}")
}

fn yours_text(language: UiLanguage, edit: &Edit) -> String {
    let text = tr_args_for(
        language,
        "uia_persona_editor.yours",
        "Your entry: {value}",
        &[("value", &wanted(language, edit))],
    );
    format!("  {text}")
}

fn draft_page(language: UiLanguage, draft: &Draft) -> Page {
    let mut page = Page::default();
    let current = |of| draft.row(of).and_then(|row| row.value.as_ref());
    if draft.edits.is_empty() {
        page.rows
            .push(tr_for(language, "uia_persona_editor.no_entries", "No entries yet.").into());
    } else {
        page.rows.push(
            tr_for(
                language,
                "uia_persona_editor.entries",
                "Your entries, not saved yet:",
            )
            .into(),
        );
        for row in &draft.edits {
            page.rows.push(field(language, row.field).into());
            page.rows.push(now_text(language, current(row.field)));
            page.rows.push(yours_text(language, &row.edit));
        }
        page.options.push(offer(
            tr_for(language, "uia_persona_editor.check", "Check this change"),
            Action::Preview {
                owner: draft.owner.clone(),
                expected: draft.expected,
                change: Change::Edit {
                    fields: draft.edits.clone(),
                },
                draft: Some(Box::new(draft.clone())),
            },
        ));
    }
    page.options.extend(edit_options(language, draft));
    page.options.push(offer(
        tr_for(language, "uia_persona_editor.discard", "Discard and reload"),
        Action::Open,
    ));
    page
}

fn field_page(language: UiLanguage, draft: &Draft, of: Field) -> Page {
    // The host cannot edit a field without a row.
    let Some(row) = draft.row(of) else {
        return draft_page(language, draft);
    };
    let mut page = Page::default();
    page.rows.push(format!(
        "{} · {}",
        field(language, of),
        origin(language, row.origin)
    ));
    page.rows.push(now_text(language, row.value.as_ref()));
    if let Some(edit) = draft.edit(of) {
        page.rows.push(yours_text(language, edit));
    }
    let set = |label: String, value: Value| {
        offer(label, Action::Draft(Box::new(draft.clone().set(of, value))))
    };
    let value = || Target::Value {
        draft: Box::new(draft.clone()),
        field: of,
    };
    let age = |mode| Target::Age {
        draft: Box::new(draft.clone()),
        mode,
    };
    match kind(of) {
        Kind::Text => page.options.push(enter(
            tr_for(language, "uia_persona_editor.enter_text", "Enter a text"),
            value(),
        )),
        Kind::Labels => {
            page.options.push(enter(
                tr_for(language, "uia_persona_editor.enter_list", "Enter a list"),
                value(),
            ));
            let empty = Value::Labels { labels: Vec::new() };
            page.options.push(set(value_text(language, &empty), empty));
        }
        Kind::Age => {
            page.options.push(enter(
                tr_for(
                    language,
                    "uia_persona_editor.enter_birth",
                    "Enter a birth date",
                ),
                age(AgeMode::BirthDate),
            ));
            page.options.push(enter(
                tr_for(
                    language,
                    "uia_persona_editor.enter_anchored",
                    "Enter an age that grows from a date",
                ),
                age(AgeMode::Anchored),
            ));
            page.options.push(enter(
                tr_for(
                    language,
                    "uia_persona_editor.enter_fixed",
                    "Enter an age that stays the same",
                ),
                age(AgeMode::Fixed),
            ));
            let none = Value::Age {
                age: Age::Unspecified {},
            };
            page.options.push(set(value_text(language, &none), none));
        }
        Kind::Initiative => {
            for value in [Initiative::Reactive, Initiative::Proactive] {
                page.options.push(set(
                    initiative(language, value).into(),
                    Value::Initiative { initiative: value },
                ));
            }
        }
        Kind::Anniversary => {
            for value in [Anniversary::Off, Anniversary::Notify] {
                page.options.push(set(
                    anniversary(language, value).into(),
                    Value::Anniversary { anniversary: value },
                ));
            }
        }
    }
    if row.origin == Origin::Owner {
        page.options.push(offer(
            wanted(language, &Edit::Inherit {}),
            Action::Draft(Box::new(draft.clone().inherit(of))),
        ));
    }
    if draft.edit(of).is_some() {
        page.options.push(offer(
            tr_for(language, "uia_persona_editor.remove", "Remove this entry"),
            Action::Draft(Box::new(draft.clone().keep(of))),
        ));
    }
    page.options.push(back(language, draft));
    page
}

/// The same entries for the current revision, and each one next to its value
/// before and now.
fn rebase(
    language: UiLanguage,
    draft: Draft,
    expected: u64,
    rows: Vec<Row>,
) -> (Draft, Vec<String>) {
    let next = Draft {
        owner: draft.owner.clone(),
        expected,
        rows,
        edits: draft.edits.clone(),
    };
    let mut compared = Vec::new();
    for row in &draft.edits {
        let stored = |of: &Draft| of.row(row.field).and_then(|row| row.value.clone());
        compared.push(field(language, row.field).to_owned());
        compared.push(before_text(language, stored(&draft).as_ref()));
        compared.push(now_text(language, stored(&next).as_ref()));
        compared.push(yours_text(language, &row.edit));
    }
    (next, compared)
}

fn difference(language: UiLanguage, row: &Difference) -> String {
    let side = |value: Option<&Value>| {
        value.map_or_else(
            || {
                tr_for(
                    language,
                    "uia_persona_editor.no_own",
                    "no value of your own",
                )
                .to_owned()
            },
            |value| value_text(language, value),
        )
    };
    format!(
        "{}: {} → {}",
        name(language, row.field, row.language.as_deref()),
        side(row.previous.as_ref()),
        side(row.current.as_ref())
    )
}

fn learned(language: UiLanguage, row: &LearnedDifference) -> String {
    let side = |value: Option<_>| {
        value.map_or_else(
            || tr_for(language, "uia_persona_editor.no_learned", "nothing learned"),
            |value| learned_value(language, value),
        )
    };
    format!(
        "{} · {} · {}: {} → {}",
        origin(language, Origin::Learned),
        learned_field(language, row.slot.field),
        learned_scope(language, row.slot.scope),
        side(row.previous),
        side(row.current)
    )
}

fn unmapped_rows(language: UiLanguage, unmapped: &[Unmapped], more: bool) -> Vec<String> {
    let mut rows = Vec::new();
    for row in unmapped {
        rows.push(tr_args_for(
            language,
            "uia_persona_editor.unmapped",
            "Not imported from {document}:",
            &[("document", document(language, row.document))],
        ));
        rows.extend(row.text.lines().map(|line| format!("  {line}")));
    }
    if more {
        rows.push(
            tr_for(
                language,
                "uia_persona_editor.unmapped_more",
                "More text was not imported.",
            )
            .into(),
        );
    }
    rows
}

fn ends_text(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_persona_editor.learning_ends",
        "Every automatic permission given before ends with this change.",
    )
}

fn own_permission(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_persona_editor.learning_own_permission",
        "Each automatic field still needs its own permission.",
    )
}

/// Whether both rules allow the same. The order of the fields has no meaning.
fn same_rule(one: &Learning, other: &Learning) -> bool {
    one.mode == other.mode
        && one.automatic_fields.len() == other.automatic_fields.len()
        && one
            .automatic_fields
            .iter()
            .all(|field| other.automatic_fields.contains(field))
}

/// Every rule that the host accepts here.
fn rules(enabled: bool, selectable: &[LearnedField]) -> Vec<Learning> {
    let plain = |mode| Learning {
        mode,
        automatic_fields: Vec::new(),
    };
    let mut rules = vec![plain(LearningMode::Off)];
    if enabled {
        rules.push(plain(LearningMode::Proposals));
        // Only two fields can be learned automatically, so each choice of them
        // is one row.
        let fields = &selectable[..selectable.len().min(2)];
        rules.extend((1_u32..1 << fields.len()).map(|chosen| {
            Learning {
                mode: LearningMode::Automatic,
                automatic_fields: fields
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| chosen & (1_u32 << *at) != 0)
                    .map(|(_, field)| *field)
                    .collect(),
            }
        }));
    }
    rules
}

/// The rule in force and every other choice. None for another result.
fn learning_page(language: UiLanguage, owner: &str, reply: &Reply) -> Option<Page> {
    let Outcome::Learning {
        chosen,
        inherited,
        enabled,
        selectable,
    } = &reply.result
    else {
        return None;
    };
    let mut page = Page::default();
    page.rows.push(tr_args_for(
        language,
        "uia_persona_editor.learning_now",
        "In force: {rule}",
        &[(
            "rule",
            &learning_rule(language, chosen.as_ref().unwrap_or(inherited)),
        )],
    ));
    page.rows.push(
        if chosen.is_some() {
            tr_for(
                language,
                "uia_persona_editor.learning_chosen",
                "You chose this rule.",
            )
        } else {
            tr_for(
                language,
                "uia_persona_editor.learning_inherited",
                "This rule follows the installed definition.",
            )
        }
        .into(),
    );
    page.rows.push(tr_args_for(
        language,
        "uia_persona_editor.learning_definition",
        "Rule of the installed definition: {rule}",
        &[("rule", &learning_rule(language, inherited))],
    ));
    if !enabled {
        page.rows.push(
            tr_for(
                language,
                "uia_persona_editor.learning_closed",
                "The installed definition forbids learning. No choice changes that.",
            )
            .into(),
        );
    } else if selectable.is_empty() {
        page.rows.push(
            tr_for(
                language,
                "uia_persona_editor.learning_no_fields",
                "No field can learn automatically here.",
            )
            .into(),
        );
    } else {
        page.rows.push(own_permission(language).into());
    }
    if reply.writable {
        page.rows.push(ends_text(language).into());
        let ask = |label: String, choice| {
            offer(
                label,
                Action::Preview {
                    owner: owner.to_owned(),
                    expected: reply.persona_revision,
                    change: Change::Learning { choice },
                    draft: None,
                },
            )
        };
        if chosen.is_some() {
            page.options.push(ask(
                tr_for(
                    language,
                    "uia_persona_editor.learning_follow",
                    "Follow the installed definition",
                )
                .into(),
                None,
            ));
        }
        for rule in rules(*enabled, selectable) {
            if chosen.as_ref().is_some_and(|now| same_rule(now, &rule)) {
                continue;
            }
            page.options.push(ask(
                tr_args_for(
                    language,
                    "uia_persona_editor.learning_choose",
                    "Choose: {rule}",
                    &[("rule", &learning_rule(language, &rule))],
                ),
                Some(rule),
            ));
        }
    }
    page.options.push(history_row(language));
    page.options.push(reload(language));
    Some(page)
}

/// The rule before and after, with what ends in any case.
fn learning_rows(
    language: UiLanguage,
    previous: &Learning,
    next: &Learning,
    inherits: bool,
) -> Vec<String> {
    let mut rows = vec![
        tr_for(
            language,
            "uia_persona_editor.review",
            "This change is saved after your confirmation:",
        )
        .to_owned(),
        tr_for(language, "uia_persona_editor.learning", "Learning rule").to_owned(),
        tr_args_for(
            language,
            "uia_persona_editor.before",
            "Before: {value}",
            &[("value", &learning_rule(language, previous))],
        ),
        tr_args_for(
            language,
            "uia_persona_editor.after",
            "After: {value}",
            &[("value", &learning_rule(language, next))],
        ),
    ];
    if inherits {
        rows.push(
            tr_for(
                language,
                "uia_persona_editor.learning_inherits",
                "The installed definition decides again.",
            )
            .into(),
        );
    }
    rows.push(ends_text(language).into());
    if next.mode == LearningMode::Automatic {
        rows.push(own_permission(language).into());
    }
    rows
}

/// The whole effect as the host has previewed it. None for another result.
fn review_rows(language: UiLanguage, result: &Outcome) -> Option<Vec<String>> {
    if let Outcome::LearningReview {
        previous,
        next,
        inherits,
        ..
    } = result
    {
        return Some(learning_rows(language, previous, next, *inherits));
    }
    let Outcome::Review {
        changes,
        learned_changes,
        name_becomes_visible,
        unmapped,
        unmapped_more,
        ..
    } = result
    else {
        return None;
    };
    let mut rows = vec![
        tr_for(
            language,
            "uia_persona_editor.review",
            "This change is saved after your confirmation:",
        )
        .to_owned(),
    ];
    rows.extend(changes.iter().map(|row| difference(language, row)));
    rows.extend(learned_changes.iter().map(|row| learned(language, row)));
    if changes.is_empty() && learned_changes.is_empty() {
        rows.push(
            tr_for(
                language,
                "uia_persona_editor.same_values",
                "The values stay the same. Only a new revision is saved.",
            )
            .into(),
        );
    }
    if *name_becomes_visible {
        rows.push(
            tr_for(
                language,
                "uia_persona_editor.name_visible",
                "Everyone who can see this UIA will see the new name.",
            )
            .into(),
        );
    }
    rows.extend(unmapped_rows(language, unmapped, *unmapped_more));
    Some(rows)
}

fn history_page(language: UiLanguage, owner: &str, reply: &Reply) -> Option<Page> {
    let Outcome::History { rows, next_before } = &reply.result else {
        return None;
    };
    let mut page = Page::default();
    for row in rows {
        page.rows.extend(history_rows(language, row));
        if reply.writable && row.revision < reply.persona_revision {
            page.options.push(offer(
                tr_args_for(
                    language,
                    "uia_persona_editor.restore",
                    "Check a return to revision {revision}",
                    &[("revision", &row.revision.to_string())],
                ),
                Action::Preview {
                    owner: owner.to_owned(),
                    expected: reply.persona_revision,
                    change: Change::Restore {
                        revision: row.revision,
                    },
                    draft: None,
                },
            ));
        }
    }
    if next_before.is_some() {
        page.options.push(offer(
            tr_for(
                language,
                "uia_persona_editor.history_more",
                "Older revisions",
            ),
            Action::History {
                before: *next_before,
            },
        ));
    }
    page.options.push(offer(
        tr_for(
            language,
            "uia_persona_editor.current",
            "Show the current values",
        ),
        Action::Open,
    ));
    Some(page)
}

fn history_rows(language: UiLanguage, row: &HistoryRow) -> Vec<String> {
    let time = row.recorded_at.map_or_else(
        || {
            tr_for(
                language,
                "uia_persona_editor.time_unknown",
                "time not recorded",
            )
            .to_owned()
        },
        |time| time.to_string(),
    );
    let mut from = source(language, row.source).to_owned();
    if let Some(revision) = row.restored_revision {
        from = format!("{from} ({})", revision_text(language, revision));
    }
    let mut rows = vec![format!(
        "{} · {from} · {time}",
        revision_text(language, row.revision)
    )];
    let mut details: Vec<_> = row
        .changes
        .iter()
        .map(|row| difference(language, row))
        .collect();
    details.extend(row.learned_changes.iter().map(|row| learned(language, row)));
    if row.learned_value_forgotten {
        details.push(
            tr_for(
                language,
                "uia_persona_editor.forgotten",
                "A learned value was forgotten and is no longer shown.",
            )
            .into(),
        );
    }
    if let Some(receipt) = &row.receipt {
        details.push(receipt_text(language, &receipt.to_string()));
    }
    rows.extend(details.into_iter().map(|line| format!("  {line}")));
    rows
}

fn import_page(language: UiLanguage, form: &ImportForm) -> Page {
    let mut page = Page::default();
    page.rows.push(
        tr_for(
            language,
            "uia_persona_editor.import_rule",
            "Choose the exported TOML file, or up to three text documents with headings, 28 KiB in total. The preview shows text without a matching field. It is never saved.",
        )
        .into(),
    );
    for of in [
        Document::Toml,
        Document::Identity,
        Document::Personality,
        Document::User,
    ] {
        let path = form.path(of);
        let path = if path.is_empty() {
            tr_for(language, "uia_persona_editor.import_none", "no file chosen")
        } else {
            path
        };
        page.rows
            .push(format!("{}: {path}", document(language, of)));
        page.options.push(enter(
            tr_args_for(
                language,
                "uia_persona_editor.import_choose",
                "Choose a file: {document}",
                &[("document", document(language, of))],
            ),
            Target::Path {
                form: Box::new(form.clone()),
                document: of,
            },
        ));
    }
    page.options.push(offer(
        tr_for(
            language,
            "uia_persona_editor.import_check",
            "Check this import",
        ),
        Action::Import {
            form: Box::new(form.clone()),
            check: true,
        },
    ));
    page.options.push(offer(
        tr_for(language, "uia_persona_editor.discard", "Discard and reload"),
        Action::Open,
    ));
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;
    const REVIEWED: &str = "2026-01-02T10:01:00Z";

    fn text(value: &str) -> Value {
        Value::Text { text: value.into() }
    }

    fn row(of: Field, tag: Option<&str>, value: Option<Value>) -> Row {
        Row {
            field: of,
            language: tag.map(str::to_owned),
            origin: if value.is_some() {
                Origin::Owner
            } else {
                Origin::Unset
            },
            value,
        }
    }

    fn rows(name: &str) -> Vec<Row> {
        vec![
            row(Field::Name, None, Some(text(name))),
            row(Field::FormOfAddress, None, None),
            row(Field::FormOfAddress, Some("de"), Some(text("du"))),
        ]
    }

    fn draft() -> Draft {
        Draft::new("owner".into(), 4, rows("Mira")).set(Field::Name, text("Sol"))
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
            "config_revision":5, "grant_revision":2, "persona_revision":4,
            "checked_at":"2026-01-02T10:00:00Z", "expires_at":"2026-01-02T10:01:30Z",
            "writable":true, "result":result,
        }))
    }

    fn confirmed() -> Result<Confirmed, jiff::Error> {
        Ok(Confirmed {
            owner: "owner".into(),
            expected: 4,
            change: Change::Edit {
                fields: draft().edits,
            },
            review: "cd".repeat(32),
            review_until: REVIEWED.parse()?,
            request_id: "request-1".into(),
            share_name: true,
            grant: NonZeroU64::MIN,
            draft: Some(Box::new(draft())),
        })
    }

    fn action(option: &OptionRow) -> Option<&Action> {
        match &option.command {
            Command::Domain(Domain::PersonaEditor(action)) => Some(action),
            _ => None,
        }
    }

    #[test]
    fn a_language_row_is_shown_apart_and_offers_no_edit() -> TestResult {
        let shown = view_rows(
            LANGUAGE,
            &reply(json!({"kind":"view","fields":[
                {"field":"form_of_address","origin":"unset"},
                {"field":"form_of_address","language":"de","origin":"owner",
                 "value":{"kind":"text","text":"du"}},
            ]}))?,
        )
        .ok_or("view")?;
        for line in [
            "Form of address for the UIA: Not set",
            "Form of address for the UIA (de): du · Set by you",
            // Unknown is neither zero nor empty.
            "Age today: not known",
            "Next anniversary: not known",
            "This UIA was created: not known",
        ] {
            assert!(shown.iter().any(|row| row == line), "{line}");
        }
        let offered: Vec<_> = edit_options(LANGUAGE, &draft())
            .iter()
            .filter_map(action)
            .filter_map(|action| match action {
                Action::Field { field, .. } => Some(*field),
                _ => None,
            })
            .collect();
        assert_eq!(offered, [Field::Name, Field::FormOfAddress]);
        Ok(())
    }

    #[test]
    fn a_second_attempt_sends_the_identical_change_only_in_time() -> TestResult {
        let ready = confirmed()?;
        let first = serde_json::to_value(apply(&ready))?;
        let before = ready
            .review_until
            .checked_sub(jiff::SignedDuration::from_secs(1))?;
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
        assert!(
            !page
                .options
                .iter()
                .any(|option| matches!(action(option), Some(Action::Apply(_))))
        );
        assert!(
            page.options
                .iter()
                .any(|option| matches!(action(option), Some(Action::History { before: None })))
        );
        Ok(())
    }

    #[test]
    fn a_conflict_keeps_the_entries_and_shows_all_three_values() {
        let (next, compared) = rebase(LANGUAGE, draft(), 7, rows("Luna"));
        assert_eq!(next.expected, 7);
        assert_eq!(next.owner, "owner");
        assert!(next.edits == draft().edits);
        assert_eq!(
            compared,
            ["Name", "  Before: Mira", "  Now: Luna", "  Your entry: Sol"]
        );
        let page = draft_page(LANGUAGE, &next);
        assert!(matches!(
            page.options.first().and_then(action),
            Some(Action::Preview {
                expected: 7,
                draft: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn a_visible_name_is_part_of_the_confirmation() -> TestResult {
        let mut result = json!({
            "kind":"review","review":"cd".repeat(32),"review_until":REVIEWED,
            "changes":[{"field":"name","current":{"kind":"text","text":"Sol"}}],
            "learned_changes":[{
                "slot":{"field":"communication_style","scope":"instance"},
                "previous":"concise",
            }],
            "name_becomes_visible":true,
            "unmapped":[{"document":"user","text":"one\ntwo"}],"unmapped_more":true,
        });
        let visible = "Everyone who can see this UIA will see the new name.";
        let rows = review_rows(LANGUAGE, &reply(result.clone())?.result).ok_or("review")?;
        for line in [
            "Name: no value of your own → Sol",
            "Learned · Communication style · everywhere: concise → nothing learned",
            visible,
            "  two",
            "More text was not imported.",
        ] {
            assert!(rows.iter().any(|row| row == line), "{line}");
        }
        result["name_becomes_visible"] = json!(false);
        let rows = review_rows(LANGUAGE, &reply(result)?.result).ok_or("review")?;
        assert!(!rows.iter().any(|row| row == visible));
        assert!(review_rows(LANGUAGE, &Outcome::Unchanged {}).is_none());
        Ok(())
    }

    #[test]
    fn only_an_earlier_revision_can_be_restored_with_the_right() -> TestResult {
        let mut reply = reply(json!({
            "kind":"history","next_before":3,"rows":[
                {"revision":4,"source":"owner_edit","changes":[],"learned_changes":[],
                 "learned_value_forgotten":true},
                {"revision":3,"source":"unknown","changes":[],"learned_changes":[],
                 "learned_value_forgotten":false},
            ],
        }))?;
        let restores = |page: &Page| -> Vec<(u64, u64)> {
            page.options
                .iter()
                .filter_map(action)
                .filter_map(|action| match action {
                    Action::Preview {
                        expected,
                        change: Change::Restore { revision },
                        ..
                    } => Some((*expected, *revision)),
                    _ => None,
                })
                .collect()
        };
        let page = history_page(LANGUAGE, "owner", &reply).ok_or("history")?;
        assert_eq!(restores(&page), [(4, 3)]);
        assert!(
            page.rows
                .iter()
                .any(|row| row.contains("time not recorded"))
        );
        assert!(page.rows.iter().any(|row| row.contains("was forgotten")));
        reply.writable = false;
        let page = history_page(LANGUAGE, "owner", &reply).ok_or("history")?;
        assert!(restores(&page).is_empty());
        Ok(())
    }

    #[test]
    fn an_export_never_replaces_a_file() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("persona.toml");
        write_new(&path, b"first")?;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(write_new(&path, b"second").is_err());
        assert_eq!(std::fs::read(&path)?, b"first");
        let link = folder.path().join("link.toml");
        std::os::unix::fs::symlink(folder.path().join("target.toml"), &link)?;
        assert!(write_new(&link, b"second").is_err());
        assert!(!folder.path().join("target.toml").exists());
        Ok(())
    }

    #[tokio::test]
    async fn an_export_path_is_taken_by_a_file_and_by_a_dangling_link() -> TestResult {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("persona.toml");
        assert!(!taken(&path).await);
        std::fs::write(&path, b"first")?;
        assert!(taken(&path).await);
        let link = folder.path().join("link.toml");
        std::os::unix::fs::symlink(folder.path().join("target.toml"), &link)?;
        assert!(taken(&link).await);
        Ok(())
    }

    #[test]
    fn an_import_needs_one_kind_of_regular_file_and_uses_lf() -> TestResult {
        let folder = tempfile::tempdir()?;
        let path = |name: &str| folder.path().join(name).display().to_string();
        std::fs::write(folder.path().join("a.toml"), "a = 1\r\nb = 2\r\n")?;
        std::fs::write(folder.path().join("user.md"), "# Name\r\nLiz\r\n")?;
        let form = |toml: String, user: String| ImportForm {
            toml,
            user,
            ..ImportForm::default()
        };
        assert!(matches!(
            read_import(LANGUAGE, &form(path("a.toml"), String::new()))?,
            Change::ImportToml { text } if text == "a = 1\nb = 2\n"
        ));
        assert!(matches!(
            read_import(LANGUAGE, &form(String::new(), path("user.md")))?,
            Change::ImportMarkdown { identity: None, personality: None, user: Some(text) }
                if text == "# Name\nLiz\n"
        ));
        for wrong in [
            form(String::new(), String::new()),
            form(path("a.toml"), path("user.md")),
            form(path("missing.toml"), String::new()),
            // A folder stands for everything that is not a regular file.
            form(folder.path().display().to_string(), String::new()),
        ] {
            assert!(read_import(LANGUAGE, &wrong).is_err());
        }
        Ok(())
    }

    /// The caller compares this digest before each use of a draft.
    #[test]
    fn a_draft_belongs_to_exactly_one_assistant() -> TestResult {
        let own = owner("server", &"assistant-1", &"definition", 5)?;
        assert_eq!(own, owner("server", &"assistant-1", &"definition", 5)?);
        for other in [
            owner("other", &"assistant-1", &"definition", 5)?,
            owner("server", &"assistant-2", &"definition", 5)?,
            owner("server", &"assistant-1", &"other", 5)?,
            owner("server", &"assistant-1", &"definition", 6)?,
        ] {
            assert_ne!(own, other);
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

    fn learning(chosen: serde_json::Value, enabled: bool) -> serde_json::Result<Reply> {
        let mut result = json!({"kind":"learning", "inherited":{"mode":"off"},
                                "enabled":enabled,
                                "selectable":["communication_style", "interests"]});
        if !chosen.is_null() {
            result["chosen"] = chosen;
        }
        reply(result)
    }

    /// The offered rules. None follows the definition again.
    fn choices(page: &Page) -> Vec<Option<&Learning>> {
        page.options
            .iter()
            .filter_map(action)
            .filter_map(|action| match action {
                Action::Preview {
                    expected: 4,
                    change: Change::Learning { choice },
                    draft: None,
                    ..
                } => Some(choice.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_learning_rule_that_the_host_accepts_is_offered() -> TestResult {
        let open = learning(json!(null), true)?;
        let page = learning_page(LANGUAGE, "owner", &open).ok_or("learning")?;
        let offered: Vec<_> = choices(&page)
            .into_iter()
            .map(|choice| choice.map(|rule| learning_rule(LANGUAGE, rule)))
            .collect();
        assert_eq!(
            offered,
            [
                "off",
                "proposals, every change waits for you",
                "automatic for: Communication style",
                "automatic for: Interests",
                "automatic for: Communication style, Interests",
            ]
            .map(|rule| Some(rule.to_owned()))
        );
        for line in [
            "In force: off",
            "This rule follows the installed definition.",
            "Every automatic permission given before ends with this change.",
            "Each automatic field still needs its own permission.",
        ] {
            assert!(page.rows.iter().any(|row| row == line), "{line}");
        }
        // The rule in force is not offered again, in whatever order it is.
        let chosen = learning(
            json!({"mode":"automatic", "automatic_fields":["interests", "communication_style"]}),
            true,
        )?;
        let page = learning_page(LANGUAGE, "owner", &chosen).ok_or("learning")?;
        let offered = choices(&page);
        assert_eq!(offered.len(), 5);
        assert!(offered[0].is_none());
        assert!(
            offered[1..]
                .iter()
                .flatten()
                .all(|rule| rule.automatic_fields.len() < 2)
        );
        Ok(())
    }

    #[test]
    fn a_closed_definition_and_a_reading_device_offer_less() -> TestResult {
        let mut closed = learning(json!(null), false)?;
        let page = learning_page(LANGUAGE, "owner", &closed).ok_or("learning")?;
        assert!(matches!(
            choices(&page).as_slice(),
            [Some(Learning {
                mode: LearningMode::Off,
                ..
            })]
        ));
        assert!(page.rows.iter().any(|row| {
            row == "The installed definition forbids learning. No choice changes that."
        }));
        closed.writable = false;
        let page = learning_page(LANGUAGE, "owner", &closed).ok_or("learning")?;
        assert!(choices(&page).is_empty());
        // Another answer is never read as "no rule".
        assert!(learning_page(LANGUAGE, "owner", &reply(json!({"kind":"unchanged"}))?).is_none());
        Ok(())
    }

    #[test]
    fn the_review_of_a_learning_rule_names_what_ends() -> TestResult {
        let review = |next: serde_json::Value, inherits: bool| -> serde_json::Result<Outcome> {
            serde_json::from_value(json!({
                "kind":"learning_review", "review":"cd".repeat(32), "review_until":REVIEWED,
                "previous":{"mode":"off"}, "next":next, "inherits":inherits,
            }))
        };
        let ends = "Every automatic permission given before ends with this change.";
        let rows = review_rows(
            LANGUAGE,
            &review(
                json!({"mode":"automatic", "automatic_fields":["interests"]}),
                false,
            )?,
        )
        .ok_or("review")?;
        assert_eq!(
            rows[2..],
            [
                "Before: off",
                "After: automatic for: Interests",
                ends,
                "Each automatic field still needs its own permission.",
            ]
        );
        let rows =
            review_rows(LANGUAGE, &review(json!({"mode":"proposals"}), true)?).ok_or("review")?;
        assert_eq!(
            rows[2..],
            [
                "Before: off",
                "After: proposals, every change waits for you",
                "The installed definition decides again.",
                ends,
            ]
        );
        Ok(())
    }
}
