//! Adding, updating or retiring an assistant of the same owner. Every step
//! carries its own typed input, so nothing is kept here. A change is
//! previewed, confirmed and sent once. A lost answer is shown as unconfirmed
//! and can be checked. The kind of the change travels with its request ID,
//! because a later answer does not name it.

use std::{num::NonZeroU64, time::Instant};

use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            persona_editor::{field, origin, value_text},
            provisioning::{
                Action, Confirmed, Input, Kind, Retirement, area, policy, refusal, title, work,
            },
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::SessionId;
use harwness_sdk::{
    AssistantInstalledDefinition as Definition, AssistantInstanceRef, AssistantOpenWorkDecision,
    AssistantOpenWorkRow, AssistantPersonaDifference as PersonaDifference,
    AssistantPersonaOrigin as Origin, AssistantPersonaValue as PersonaValue,
    AssistantPolicyDifference as PolicyDifference, AssistantProvisioningAction as Call,
    AssistantProvisioningChange as Change, AssistantProvisioningPreview as Preview,
    AssistantProvisioningReply as Reply, AssistantProvisioningResult as Outcome,
    AssistantProvisioningStorage as Storage, AssistantProvisioningSubject as Subject,
    AssistantRetirementArea as Area, AssistantRetirementInventory as Inventory,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, projection_deadline,
};
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the right.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.provisioning(action))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed on the host.
    Function,
    /// The owner has not given this device the local right.
    Right,
}

enum Answer {
    Reply(Box<Reply>, Instant),
    Missing(Missing),
    /// The request may have arrived.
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

fn offer(label: impl Into<String>, action: Action) -> OptionRow {
    OptionRow {
        label: label.into(),
        command: Command::Domain(Domain::Provisioning(action)),
        confirmation: None,
    }
}

fn reload(language: UiLanguage) -> OptionRow {
    offer(
        tr_for(language, "uia_provisioning.reload", "Reload"),
        Action::Open,
    )
}

fn check(language: UiLanguage, request_id: &str, kind: Option<Kind>) -> OptionRow {
    offer(
        tr_for(language, "uia_provisioning.check_status", "Check status"),
        Action::Status {
            request_id: request_id.to_owned(),
            kind,
        },
    )
}

impl Chat {
    async fn provisioning(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        match action {
            Action::Open => self.provisioning_open(0, None).await,
            Action::Page { offset, right } => self.provisioning_open(offset, Some(right)).await,
            Action::Create {
                definition,
                name,
                right,
            } => {
                let coordinator = self.selected()?.instance.coordinator.clone();
                let change = Change::Create {
                    definition,
                    name: name.clone(),
                    model: None,
                    coordinator,
                };
                self.provisioning_preview(change, Some(name), right).await
            }
            Action::Update {
                subject,
                target,
                name,
                right,
            } => {
                let change = Change::Migrate {
                    subject: *subject,
                    target,
                };
                self.provisioning_preview(change, name, right).await
            }
            Action::Inventory {
                subject,
                name,
                right,
            } => {
                let call = Call::Inventory {
                    subject: (*subject).clone(),
                };
                let reply = match self.provisioning_call(Some(right), call).await? {
                    Answer::Reply(reply, _) => *reply,
                    Answer::Missing(missing) => {
                        return self.provisioning_missing(missing, true).await;
                    }
                    Answer::Lost => return Err(UNAVAILABLE.into()),
                };
                match reply.result {
                    Outcome::Inventory { inventory } => self.provisioning_loss(&Retirement {
                        subject: *subject,
                        name,
                        inventory,
                        end: Vec::new(),
                        right,
                    }),
                    result => self.provisioning_outcome(&result, "", Some(Kind::Retire), right),
                }
            }
            Action::Decide(draft) => self.provisioning_loss(&draft),
            Action::Retire(draft) => {
                let change = Change::Retire {
                    subject: draft.subject.clone(),
                    open_work: decisions(&draft),
                };
                self.provisioning_preview(change, draft.name, draft.right)
                    .await
            }
            Action::Apply(ready) => {
                self.require_grant(ready.grant)?;
                let kind = Some(Kind::of(&ready.change));
                let call = Call::Apply {
                    change: ready.change,
                    review: ready.review,
                    review_until: ready.review_until,
                    request_id: ready.request_id.clone(),
                };
                self.provisioning_send(call, &ready.request_id, kind, ready.right)
                    .await
            }
            Action::Resume {
                request_id,
                kind,
                right,
            } => {
                let call = Call::Resume {
                    request_id: request_id.clone(),
                };
                self.provisioning_send(call, &request_id, kind, right).await
            }
            Action::Status { request_id, kind } => {
                let call = Call::Status {
                    request_id: request_id.clone(),
                };
                match self.provisioning_call(None, call).await {
                    Ok(Answer::Reply(reply, _)) => self.provisioning_outcome(
                        &reply.result,
                        &request_id,
                        kind,
                        reply.provisioning_revision,
                    ),
                    // The running gateway refuses an updated assistant until
                    // its next start. That says nothing about the change.
                    _ if kind == Some(Kind::Update) => {
                        self.provisioning_unconfirmed(&request_id, kind)
                    }
                    Ok(Answer::Missing(missing)) => self.provisioning_missing(missing, false).await,
                    Ok(Answer::Lost) => Err(UNAVAILABLE.into()),
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// One exchange. It is never repeated here.
    async fn provisioning_call(
        &self,
        right: Option<NonZeroU64>,
        action: Call,
    ) -> Result<Answer, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let writes = action.writes();
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call =
            self.client
                .provisioning_if_current(&self.selection, grant, right, action, || {
                    self.store.check().is_ok() && Instant::now() < deadline
                });
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            _ if writes => return Ok(Answer::Lost),
            Ok(Err(error)) => {
                return missing(&error)
                    .map(Answer::Missing)
                    .ok_or_else(|| UNAVAILABLE.into());
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        let current = self.verify().await.is_ok()
            && self.require_grant(reply.grant_revision).is_ok()
            && right.is_none_or(|right| right == reply.provisioning_revision)
            && projection_deadline(start, reply.checked_at, reply.expires_at).is_ok();
        if current {
            Ok(Answer::Reply(Box::new(reply), start))
        } else if writes {
            Ok(Answer::Lost)
        } else {
            Err(CHANGED.into())
        }
    }

    /// `bound` names a request under a known revision of the right. The owner
    /// may have given it again since, so only a new view can tell. A withdrawn
    /// device grant looks the same, so the permissions are read first.
    async fn provisioning_missing(
        &mut self,
        missing: Missing,
        bound: bool,
    ) -> Result<Report, String> {
        let language = self.language;
        self.refresh(None).await?;
        self.require(Capability::ReadConversation)?;
        if missing == Missing::Function {
            let mut report = self.report(title(language), json!({"status": "not_offered"}))?;
            report.view.rows.push(
                self.label(
                    "uia_provisioning.not_offered",
                    "This server does not offer this function. It needs a newer harw version and a running gateway.",
                )
                .into(),
            );
            return Ok(report);
        }
        if bound {
            return self.provisioning_notice("changed", changed(language).into());
        }
        let mut report = self.provisioning_notice(
            "no_right",
            self.label(
                "uia_provisioning.no_right",
                "This device may not add, update or retire UIAs. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
            )
            .into(),
        )?;
        // Runs on the server only. It is shown and never executed here.
        report.view.rows.push(self.provisioning_command());
        report.view.rows.push(
            self.label(
                "uia_provisioning.right_until",
                "The right lasts until you revoke it with “--access off”.",
            )
            .into(),
        );
        Ok(report)
    }

    fn provisioning_command(&self) -> String {
        format!(
            "harw uia provisioning --device {} --access allow",
            self.source.enrollment.local.node_id().as_str()
        )
    }

    /// One sentence and the way back to a fresh read.
    fn provisioning_notice(&self, status: &str, text: String) -> Result<Report, String> {
        let mut report = self.report(title(self.language), json!({ "status": status }))?;
        report.view.rows.push(text);
        report.view.options.push(reload(self.language));
        Ok(report)
    }

    async fn provisioning_open(
        &mut self,
        offset: u16,
        right: Option<NonZeroU64>,
    ) -> Result<Report, String> {
        let reply = match self
            .provisioning_call(right, Call::Inspect { offset })
            .await?
        {
            Answer::Reply(reply, _) => *reply,
            Answer::Missing(missing) => {
                return self.provisioning_missing(missing, right.is_some()).await;
            }
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let language = self.language;
        let right = reply.provisioning_revision;
        let mut report = self.report(title(language), json!({"result": reply.result}))?;
        let Outcome::View {
            definitions,
            next_offset,
            assistants,
            last_request,
            ..
        } = &reply.result
        else {
            return Err(CHANGED.into());
        };
        if let Some(request_id) = last_request {
            report.view.options.push(offer(
                tr_for(
                    language,
                    "uia_provisioning.check_last",
                    "Check the last change",
                ),
                Action::Status {
                    request_id: request_id.clone(),
                    kind: None,
                },
            ));
        }
        let (rows, options) = definition_rows(language, definitions, right);
        report.view.rows.extend(rows);
        report.view.options.extend(options);
        // The host never lists the speaking assistant, which can update too.
        let speaking = self.selected()?;
        let own = Subject {
            instance: speaking.instance.clone(),
            definition: speaking.definition.clone(),
            config_revision: speaking.config_revision,
        };
        report.view.options.extend(update_row(
            language,
            definitions,
            &own,
            Some(&speaking.display_name),
            right,
        ));
        if let Some(offset) = *next_offset {
            report.view.options.push(offer(
                tr_for(language, "uia_provisioning.more", "More definitions"),
                Action::Page { offset, right },
            ));
        }
        // Only the first page lists the assistants.
        if offset == 0 {
            report.view.rows.push(
                tr_for(
                    language,
                    "uia_provisioning.manage_hint",
                    "To rename or pause a UIA, open it. The name is in its personality, pausing is in its details.",
                )
                .into(),
            );
            report
                .view
                .rows
                .push(tr_for(language, "uia_provisioning.others", "Your other UIAs").into());
            if assistants.is_empty() {
                report.view.rows.push(
                    tr_for(
                        language,
                        "uia_provisioning.no_others",
                        "You have no other UIA.",
                    )
                    .into(),
                );
            }
        }
        for row in assistants {
            let name = named(language, row.name.as_deref(), &row.subject.instance);
            let state = if row.paused {
                tr_for(language, "uia_provisioning.paused", "Paused")
            } else {
                tr_for(
                    language,
                    "uia_provisioning.active",
                    "Active. Pause it first to retire it.",
                )
            };
            report.view.rows.push(format!("{name}\n{state}"));
            report.view.options.extend(update_row(
                language,
                definitions,
                &row.subject,
                row.name.as_deref(),
                right,
            ));
            if row.paused {
                report.view.options.push(offer(
                    tr_args_for(
                        language,
                        "uia_provisioning.retire",
                        "Retire: {name}",
                        &[("name", &name)],
                    ),
                    Action::Inventory {
                        subject: Box::new(row.subject.clone()),
                        name: row.name.clone(),
                        right,
                    },
                ));
            }
        }
        report.view.options.push(reload(language));
        Ok(report)
    }

    fn provisioning_loss(&self, draft: &Retirement) -> Result<Report, String> {
        let language = self.language;
        let mut report = self.report(
            title(language),
            json!({"inventory": draft.inventory, "end": draft.end}),
        )?;
        let (rows, options) = loss_page(language, draft);
        report.view.rows.extend(rows);
        report.view.options.extend(options);
        report.view.options.push(reload(language));
        Ok(report)
    }

    async fn provisioning_preview(
        &mut self,
        change: Change,
        name: Option<String>,
        right: NonZeroU64,
    ) -> Result<Report, String> {
        let language = self.language;
        let kind = Kind::of(&change);
        let call = Call::Preview {
            change: change.clone(),
        };
        let (reply, start) = match self.provisioning_call(Some(right), call).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Missing(missing) => return self.provisioning_missing(missing, true).await,
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let Outcome::Review {
            review,
            review_until,
            preview,
        } = reply.result
        else {
            return self.provisioning_outcome(&reply.result, "", Some(kind), right);
        };
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(review_until))?;
        // Only a review shortens the page. Other pages keep the lease.
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let rows = summary(language, &change, &preview, name.as_deref()).ok_or(CHANGED)?;
        let label = match kind {
            Kind::Create => tr_for(language, "uia_provisioning.confirm_create", "Add this UIA"),
            Kind::Update => tr_for(
                language,
                "uia_provisioning.confirm_update",
                "Update this UIA",
            ),
            Kind::Retire => tr_for(
                language,
                "uia_provisioning.confirm_retire",
                "Retire this UIA for good",
            ),
        };
        let mut report = self.report(
            title(language),
            json!({"status": "review", "review_until": review_until, "preview": preview}),
        )?;
        // The confirmation repeats everything that the host has previewed.
        report.view.options.push(OptionRow {
            confirmation: Some(rows.join("\n")),
            ..offer(
                label,
                Action::Apply(Box::new(Confirmed {
                    change,
                    review,
                    review_until,
                    // Made once for this preview and never again.
                    request_id: SessionId::new().as_str().to_owned(),
                    grant: reply.grant_revision,
                    right,
                })),
            )
        });
        report.view.options.push(reload(language));
        report.view.rows.extend(rows);
        Ok(report)
    }

    async fn provisioning_send(
        &mut self,
        call: Call,
        request_id: &str,
        kind: Option<Kind>,
        right: NonZeroU64,
    ) -> Result<Report, String> {
        let answer = self.provisioning_call(Some(right), call).await?;
        if let Answer::Reply(reply, _) = &answer {
            return self.provisioning_outcome(&reply.result, request_id, kind, right);
        }
        self.provisioning_unconfirmed(request_id, kind)
    }

    /// Nothing is known about the change. It is only checked, never repeated.
    fn provisioning_unconfirmed(
        &self,
        request_id: &str,
        kind: Option<Kind>,
    ) -> Result<Report, String> {
        let failure = self.label(
            "personal.review_lost",
            "Change unconfirmed. Reopen the current status before any retry.",
        );
        // An ended selection cannot show the page. A later first page then
        // offers the same check again.
        let mut report = self
            .report(title(self.language), json!({"status": "unconfirmed"}))
            .map_err(|_| failure)?;
        report.view.rows.push(failure.into());
        report
            .view
            .options
            .push(check(self.language, request_id, kind));
        Ok(report)
    }

    /// Exactly what the host reports. Only a stored result counts as done.
    fn provisioning_outcome(
        &self,
        result: &Outcome,
        request_id: &str,
        kind: Option<Kind>,
        right: NonZeroU64,
    ) -> Result<Report, String> {
        let language = self.language;
        let mut report = self.report(title(language), json!({"result": result}))?;
        let (text, options) =
            outcome_page(language, result, request_id, kind, right).ok_or(CHANGED)?;
        report.view.rows.push(text);
        // Runs on the server only. It is shown and never executed here.
        if needs_new_right(result, kind) {
            report.view.rows.push(self.provisioning_command());
        }
        report.view.options.extend(options);
        report.view.options.push(reload(language));
        Ok(report)
    }
}

/// The right of this device is older than updates and does not cover them.
fn needs_new_right(result: &Outcome, kind: Option<Kind>) -> bool {
    matches!(result, Outcome::Protected {}) && kind == Some(Kind::Update)
}

fn changed(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_provisioning.changed",
        "The state on the server has changed. This change was not carried out. Reload the view.",
    )
}

/// Two assistants can have the same name, so the exact ID stays visible.
fn named(language: UiLanguage, name: Option<&str>, instance: &AssistantInstanceRef) -> String {
    format!(
        "{} ({})",
        name.unwrap_or_else(|| tr_for(language, "uia_provisioning.unnamed", "No name")),
        instance.key.instance_id.as_str()
    )
}

fn no_access(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_provisioning.no_access",
        "A new UIA has no model yet, and no device may chat with it. You approve both separately on the server.",
    )
}

fn after_restart(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_provisioning.after_restart",
        "The new UIA appears only after the next start of the gateway.",
    )
}

/// Offered only if this page shows another content of the same definition.
fn update_row(
    language: UiLanguage,
    definitions: &[Definition],
    subject: &Subject,
    name: Option<&str>,
    right: NonZeroU64,
) -> Option<OptionRow> {
    let target = definitions
        .iter()
        .map(|row| &row.definition)
        .find(|row| row.id == subject.definition.id && row.digest != subject.definition.digest)?;
    Some(offer(
        tr_args_for(
            language,
            "uia_provisioning.update",
            "Update: {name}",
            &[("name", &named(language, name, &subject.instance))],
        ),
        Action::Update {
            subject: Box::new(subject.clone()),
            target: target.clone(),
            name: name.map(str::to_owned),
            right,
        },
    ))
}

fn definition_rows(
    language: UiLanguage,
    definitions: &[Definition],
    right: NonZeroU64,
) -> (Vec<String>, Vec<OptionRow>) {
    let mut rows = vec![
        no_access(language).to_owned(),
        after_restart(language).to_owned(),
    ];
    if definitions.is_empty() {
        rows.push(
            tr_for(
                language,
                "uia_provisioning.no_definitions",
                "No definition for a personal UIA is installed on the server.",
            )
            .to_owned(),
        );
    }
    let mut options = Vec::with_capacity(2 * definitions.len());
    for row in definitions {
        let mut line = format!("{} ({})", row.name, row.definition.id);
        if let Some(description) = &row.description {
            line.push('\n');
            line.push_str(description);
        }
        rows.push(line);
        options.push(offer(
            tr_args_for(
                language,
                "uia_provisioning.add",
                "Add: {name}",
                &[("name", &row.name)],
            ),
            Action::Create {
                definition: row.definition.clone(),
                name: row.name.clone(),
                right,
            },
        ));
        // Opens a local editor, which only leads to the preview.
        options.push(OptionRow {
            label: tr_args_for(
                language,
                "uia_provisioning.add_named",
                "Add with another name: {name}",
                &[("name", &row.name)],
            ),
            command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Provisioning(Input::new(
                row.definition.clone(),
                row.name.clone(),
                right,
            )))),
            confirmation: None,
        });
    }
    (rows, options)
}

fn number(language: UiLanguage, count: Option<u32>) -> String {
    count.map_or_else(
        || tr_for(language, "uia_provisioning.count_unknown", "unknown").to_owned(),
        |count| count.to_string(),
    )
}

/// Every area with its count. An area without one is unknown, never zero.
fn loss(language: UiLanguage, inventory: &Inventory) -> Vec<String> {
    let mut rows: Vec<_> = Area::ALL
        .into_iter()
        .map(|kind| {
            let count = inventory
                .counts
                .iter()
                .find(|row| row.area == kind)
                .and_then(|row| row.count);
            format!("{}: {}", area(language, kind), number(language, count))
        })
        .collect();
    rows.push(format!(
        "{}: {}",
        tr_for(language, "uia_provisioning.open_work", "Open work"),
        number(language, inventory.open_work_total)
    ));
    rows
}

fn work_row(language: UiLanguage, at: usize, row: &AssistantOpenWorkRow, ends: bool) -> String {
    let decision = if row.keep_only {
        tr_for(
            language,
            "uia_provisioning.keep_only",
            "stays open, because this server cannot end it",
        )
    } else if ends {
        tr_for(language, "uia_provisioning.end", "will be ended")
    } else {
        tr_for(language, "uia_provisioning.keep", "stays open")
    };
    let line = tr_args_for(
        language,
        "uia_provisioning.work_item",
        "Open work {number}: {state}",
        &[
            ("number", &(at + 1).to_string()),
            ("state", work(language, row.state)),
        ],
    );
    format!("{line} · {decision}")
}

/// The rules of every retirement, next to the numbers.
fn rules(language: UiLanguage, inventory: &Inventory) -> Vec<String> {
    let mut rows = Vec::new();
    if !inventory.open_work.is_empty() {
        rows.push(
            tr_for(
                language,
                "uia_provisioning.keep_effect",
                "Work that stays open is not changed. A running process is not stopped.",
            )
            .to_owned(),
        );
    }
    rows.push(
        tr_for(
            language,
            "uia_provisioning.final",
            "A retirement is final. Its device access, permissions, schedules and duties end. The conversation, notes, personality, learned values, stored memories and receipts stay stored on the server. Nothing is deleted.",
        )
        .to_owned(),
    );
    rows
}

fn loss_page(language: UiLanguage, draft: &Retirement) -> (Vec<String>, Vec<OptionRow>) {
    let inventory = &draft.inventory;
    let mut rows = vec![named(
        language,
        draft.name.as_deref(),
        &draft.subject.instance,
    )];
    rows.extend(loss(language, inventory));
    let mut options = Vec::new();
    for (at, row) in inventory.open_work.iter().enumerate() {
        let ends = draft.end.contains(&row.work);
        rows.push(work_row(language, at, row, ends));
        if row.keep_only {
            continue;
        }
        let mut next = draft.clone();
        let (key, english) = if ends {
            next.end.retain(|work| *work != row.work);
            (
                "uia_provisioning.choose_keep",
                "Open work {number}: leave it open",
            )
        } else {
            next.end.push(row.work.clone());
            ("uia_provisioning.choose_end", "Open work {number}: end it")
        };
        options.push(offer(
            tr_args_for(language, key, english, &[("number", &(at + 1).to_string())]),
            Action::Decide(Box::new(next)),
        ));
    }
    let hidden = inventory
        .open_work_total
        .is_some_and(|total| usize::try_from(total).is_ok_and(|n| n > inventory.open_work.len()));
    if hidden {
        rows.push(
            tr_for(
                language,
                "uia_provisioning.partial",
                "Not all open work can be shown here.",
            )
            .to_owned(),
        );
    }
    rows.extend(rules(language, inventory));
    if inventory.complete() {
        options.push(offer(
            tr_for(
                language,
                "uia_provisioning.check",
                "Check the retirement on the server",
            ),
            Action::Retire(Box::new(draft.clone())),
        ));
    } else {
        rows.push(
            tr_for(
                language,
                "uia_provisioning.incomplete",
                "The server could not read everything. Unknown does not mean empty, so the retirement is blocked.",
            )
            .to_owned(),
        );
    }
    (rows, options)
}

/// One decision for each open work. Without a choice it stays open.
fn decisions(draft: &Retirement) -> Vec<AssistantOpenWorkDecision> {
    draft
        .inventory
        .open_work
        .iter()
        .map(|row| AssistantOpenWorkDecision {
            work: row.work.clone(),
            keep: row.keep_only || !draft.end.contains(&row.work),
        })
        .collect()
}

/// None means that the definition does not state the value.
fn persona_line(language: UiLanguage, row: &PersonaDifference) -> String {
    let side = |value: Option<&PersonaValue>| {
        value.map_or_else(
            || origin(language, Origin::Unset).to_owned(),
            |value| value_text(language, value),
        )
    };
    let name = field(language, row.field);
    let name = row
        .language
        .as_deref()
        .map_or_else(|| name.to_owned(), |tag| format!("{name} ({tag})"));
    format!(
        "{name}: {} → {}",
        side(row.previous.as_ref()),
        side(row.current.as_ref())
    )
}

fn policy_line(language: UiLanguage, row: &PolicyDifference) -> String {
    let side = |value: Option<&str>| match value {
        None => origin(language, Origin::Unset).to_owned(),
        // The host uses this word for a value that it no longer has.
        Some("unknown") => number(language, None),
        Some(value) => value.to_owned(),
    };
    let name = policy(language, &row.name).unwrap_or(&row.name);
    let current = side(row.current.as_deref());
    match row.name.as_str() {
        "previous_definition" => tr_for(
            language,
            "uia_provisioning.previous_unknown",
            "The server no longer has the earlier content of this definition. It cannot show what changes, and unknown does not mean unchanged.",
        )
        .to_owned(),
        "tools_not_listed" | "persona_not_listed" => format!("{name}: {current}"),
        _ => format!("{name}: {} → {current}", side(row.previous.as_deref())),
    }
}

/// The whole effect as the host has previewed it.
fn summary(
    language: UiLanguage,
    change: &Change,
    preview: &Preview,
    name: Option<&str>,
) -> Option<Vec<String>> {
    match (change, preview) {
        (
            Change::Create { .. },
            Preview::Create {
                definition,
                name,
                storage,
                ..
            },
        ) => Some(vec![
            tr_args_for(
                language,
                "uia_provisioning.new",
                "New UIA: {name}",
                &[("name", name)],
            ),
            tr_args_for(
                language,
                "uia_provisioning.definition",
                "Definition: {id}",
                &[("id", &definition.id)],
            ),
            match storage {
                Storage::Primary => tr_for(
                    language,
                    "uia_provisioning.storage_primary",
                    "It uses the first storage of this profile.",
                ),
                Storage::Independent => tr_for(
                    language,
                    "uia_provisioning.storage_independent",
                    "It gets its own storage.",
                ),
            }
            .to_owned(),
            no_access(language).to_owned(),
            after_restart(language).to_owned(),
        ]),
        (Change::Retire { subject, open_work }, Preview::Retire { inventory }) => {
            let mut rows = vec![named(language, name, &subject.instance)];
            rows.extend(loss(language, inventory));
            rows.extend(inventory.open_work.iter().enumerate().map(|(at, row)| {
                let ends = open_work
                    .iter()
                    .any(|decision| decision.work == row.work && !decision.keep);
                work_row(language, at, row, ends)
            }));
            rows.extend(rules(language, inventory));
            Some(rows)
        }
        (
            Change::Migrate { subject, .. },
            Preview::Migrate {
                from,
                to,
                persona,
                policy,
                tools_added,
                tools_removed,
                disclosures_ended,
                grants_ended,
            },
        ) => {
            let mut rows = vec![
                named(language, name, &subject.instance),
                tr_args_for(
                    language,
                    "uia_provisioning.update_from_to",
                    "Definition {id}: revision {from} → {to}",
                    &[
                        ("id", &to.id),
                        ("from", &from.revision.to_string()),
                        ("to", &to.revision.to_string()),
                    ],
                ),
            ];
            if !persona.is_empty() {
                rows.push(
                    tr_for(
                        language,
                        "uia_provisioning.persona_changes",
                        "Personality in the definition:",
                    )
                    .to_owned(),
                );
                rows.extend(persona.iter().map(|row| persona_line(language, row)));
            }
            if !policy.is_empty() {
                rows.push(
                    tr_for(
                        language,
                        "uia_provisioning.policy_changes",
                        "Settings in the definition:",
                    )
                    .to_owned(),
                );
                rows.extend(policy.iter().map(|row| policy_line(language, row)));
            }
            for (key, english, tools) in [
                (
                    "uia_provisioning.tools_added",
                    "Added tools: {tools}",
                    tools_added,
                ),
                (
                    "uia_provisioning.tools_removed",
                    "Removed tools: {tools}",
                    tools_removed,
                ),
            ] {
                if !tools.is_empty() {
                    rows.push(tr_args_for(
                        language,
                        key,
                        english,
                        &[("tools", &tools.join(", "))],
                    ));
                }
            }
            rows.push(tr_args_for(
                language,
                "uia_provisioning.approvals_ended",
                "At least {memories} memory approvals and {grants} other approvals end. You have to give them again.",
                &[
                    ("memories", &disclosures_ended.to_string()),
                    ("grants", &grants_ended.to_string()),
                ],
            ));
            rows.push(
                tr_for(
                    language,
                    "uia_provisioning.update_keeps",
                    "The conversation, history, notes, your personality changes and learned values stay.",
                )
                .to_owned(),
            );
            rows.push(
                tr_for(
                    language,
                    "uia_provisioning.update_effect",
                    "The UIA is not available from then on until the next start of the gateway. An answer that is being written can stop.",
                )
                .to_owned(),
            );
            Some(rows)
        }
        _ => None,
    }
}

/// None for an answer that does not fit to a request about an outcome.
fn outcome_page(
    language: UiLanguage,
    result: &Outcome,
    request_id: &str,
    kind: Option<Kind>,
    right: NonZeroU64,
) -> Option<(String, Vec<OptionRow>)> {
    let again = || vec![check(language, request_id, kind)];
    Some(match result {
        // Only a new assistant has its first configuration.
        Outcome::Applied {
            config_revision, ..
        } if *config_revision == NonZeroU64::MIN || kind == Some(Kind::Create) => (
            tr_for(
                language,
                "uia_provisioning.created",
                "The new UIA was added. It appears after the next start of the gateway. You approve a model and device access separately on the server.",
            )
            .to_owned(),
            Vec::new(),
        ),
        Outcome::Applied { .. } => (
            match kind {
                Some(Kind::Update) => tr_for(
                    language,
                    "uia_provisioning.updated",
                    "The UIA was updated. It is available again after the next start of the gateway.",
                ),
                Some(Kind::Retire) => tr_for(
                    language,
                    "uia_provisioning.retired",
                    "The UIA was retired for good.",
                ),
                // The answer does not name what an earlier change did.
                _ => tr_for(
                    language,
                    "uia_provisioning.done",
                    "The confirmed change is done.",
                ),
            }
            .to_owned(),
            Vec::new(),
        ),
        Outcome::InProgress { interrupted: false } => (
            tr_for(
                language,
                "uia_provisioning.progress",
                "The server is still working on it.",
            )
            .to_owned(),
            again(),
        ),
        Outcome::InProgress { interrupted: true } => {
            let question = tr_for(
                language,
                "uia_provisioning.resume_confirm",
                "Continue exactly the change that you already confirmed?",
            );
            let resume = OptionRow {
                confirmation: Some(question.to_owned()),
                ..offer(
                    tr_for(language, "uia_provisioning.resume", "Continue"),
                    Action::Resume {
                        request_id: request_id.to_owned(),
                        kind,
                        right,
                    },
                )
            };
            let mut options = vec![resume];
            options.extend(again());
            (
                tr_for(
                    language,
                    "uia_provisioning.interrupted",
                    "The change was interrupted and is not finished. It only goes on if you confirm it.",
                )
                .to_owned(),
                options,
            )
        }
        Outcome::Unknown {} => (
            tr_for(
                language,
                "uia_provisioning.unknown",
                "The server does not know this change. It can still arrive. Check again later.",
            )
            .to_owned(),
            again(),
        ),
        Outcome::Refused { reason } => (refusal(language, *reason).to_owned(), Vec::new()),
        Outcome::Conflict {} => (changed(language).to_owned(), Vec::new()),
        Outcome::Protected {} if needs_new_right(result, kind) => (
            tr_for(
                language,
                "uia_provisioning.update_right",
                "The right of this device does not cover updates yet. Give it again: run this on the server, check the preview, then repeat it with the --confirm value shown.",
            )
            .to_owned(),
            Vec::new(),
        ),
        Outcome::Protected {} => (
            tr_for(
                language,
                "uia_provisioning.protected",
                "The server does not allow this right now. Nothing was changed.",
            )
            .to_owned(),
            Vec::new(),
        ),
        Outcome::View { .. } | Outcome::Inventory { .. } | Outcome::Review { .. } => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;

    fn draft(counts: serde_json::Value) -> serde_json::Result<Retirement> {
        Ok(Retirement {
            subject: serde_json::from_value(json!({
                "instance": {
                    "key": {
                        "scope": {
                            "issuer": "host", "issuer_key_fingerprint": vec![1u8; 32],
                            "tenant": "tenant", "user_id": "owner",
                        },
                        "instance_id": "old-1",
                    },
                    "coordinator": {
                        "node": "host", "key_fingerprint": vec![1u8; 32], "epoch": 1,
                    },
                },
                "definition": {"id": "personal", "revision": 1, "digest": "ab".repeat(32)},
                "config_revision": 2,
            }))?,
            name: Some("Mira".into()),
            inventory: serde_json::from_value(json!({
                "open_work": [
                    {"work": "work-1", "state": "running"},
                    {"work": "work-2", "state": "uncertain", "keep_only": true},
                ],
                "open_work_total": 2,
                "counts": counts,
            }))?,
            end: Vec::new(),
            right: NonZeroU64::MIN,
        })
    }

    fn counts() -> serde_json::Value {
        Area::ALL
            .into_iter()
            .map(|area| json!({"area": area, "count": 0}))
            .collect()
    }

    fn action(option: &OptionRow) -> Option<&Action> {
        match &option.command {
            Command::Domain(Domain::Provisioning(action)) => Some(action),
            _ => None,
        }
    }

    #[test]
    fn work_stays_open_until_exactly_it_is_chosen() -> TestResult {
        let draft = draft(counts())?;
        let (_, options) = loss_page(LANGUAGE, &draft);
        // Work which only stays open offers no choice.
        assert_eq!(options.len(), 2);
        assert!(decisions(&draft).iter().all(|row| row.keep));
        let Some(Action::Decide(next)) = action(&options[0]) else {
            return Err("no choice".into());
        };
        let chosen: Vec<_> = decisions(next).iter().map(|row| row.keep).collect();
        assert_eq!(chosen, [false, true]);
        let (_, options) = loss_page(LANGUAGE, next);
        let Some(Action::Decide(back)) = action(&options[0]) else {
            return Err("no way back".into());
        };
        assert!(back.end.is_empty());
        Ok(())
    }

    #[test]
    fn an_unknown_area_is_not_zero_and_blocks_the_retirement() -> TestResult {
        let (rows, options) = loss_page(LANGUAGE, &draft(json!([{"area": "groups", "count": 0}]))?);
        assert!(rows.iter().any(|row| row == "Groups: 0"));
        assert!(rows.iter().any(|row| row == "Shared memories: unknown"));
        assert!(rows.iter().any(|row| row.contains("is blocked")));
        assert!(
            !options
                .iter()
                .any(|option| matches!(action(option), Some(Action::Retire(_))))
        );
        Ok(())
    }

    #[test]
    fn the_confirmation_names_every_effect_of_a_retirement() -> TestResult {
        let draft = draft(counts())?;
        let change = Change::Retire {
            subject: draft.subject.clone(),
            open_work: decisions(&draft),
        };
        let preview = Preview::Retire {
            inventory: draft.inventory.clone(),
        };
        let text = summary(LANGUAGE, &change, &preview, draft.name.as_deref())
            .ok_or("summary")?
            .join("\n");
        for part in [
            "Mira (old-1)",
            "Recovery",
            "Open work: 2",
            "cannot end it",
            "is not stopped",
            "is final",
            "Nothing is deleted",
        ] {
            assert!(text.to_lowercase().contains(&part.to_lowercase()), "{part}");
        }
        for kind in Area::ALL {
            assert!(text.contains(area(LANGUAGE, kind)), "{kind:?}");
        }
        Ok(())
    }

    #[test]
    fn an_open_outcome_offers_the_check_and_only_an_interrupted_one_continues() -> TestResult {
        for (result, resumes, checks) in [
            (Outcome::InProgress { interrupted: false }, false, true),
            (Outcome::InProgress { interrupted: true }, true, true),
            (Outcome::Unknown {}, false, true),
            (Outcome::Conflict {}, false, false),
        ] {
            let kind = Some(Kind::Update);
            let (_, options) = outcome_page(LANGUAGE, &result, "request-1", kind, NonZeroU64::MIN)
                .ok_or("outcome")?;
            let offers =
                |wanted: fn(&Action) -> bool| options.iter().filter_map(action).any(wanted);
            assert_eq!(
                offers(|action| matches!(
                    action,
                    Action::Resume {
                        kind: Some(Kind::Update),
                        ..
                    }
                )),
                resumes
            );
            assert_eq!(
                offers(|action| matches!(
                    action,
                    Action::Status {
                        request_id,
                        kind: Some(Kind::Update),
                    } if request_id == "request-1"
                )),
                checks
            );
        }
        Ok(())
    }

    fn definitions(digest: &str) -> serde_json::Result<Vec<Definition>> {
        serde_json::from_value(json!([
            {"definition": {"id": "other", "digest": "ef".repeat(32)}, "name": "Other"},
            {"definition": {"id": "personal", "digest": digest.repeat(32)}, "name": "Personal"},
        ]))
    }

    fn applied(revision: u64) -> TestResult<Outcome> {
        let subject = draft(counts())?.subject;
        Ok(serde_json::from_value(json!({
            "kind": "applied", "instance": subject.instance, "definition": subject.definition,
            "config_revision": revision, "receipt": "cd".repeat(32), "replayed": true,
        }))?)
    }

    #[test]
    fn an_update_is_offered_only_for_other_content_of_the_same_definition() -> TestResult {
        let subject = draft(counts())?.subject;
        let row = |rows: &[Definition]| {
            update_row(LANGUAGE, rows, &subject, Some("Mira"), NonZeroU64::MIN)
        };
        assert!(row(&definitions("ab")?).is_none());
        assert!(row(&definitions("cd")?[..1]).is_none());
        let offered = definitions("cd")?;
        let option = row(&offered).ok_or("no update")?;
        assert_eq!(option.label, "Update: Mira (old-1)");
        assert!(matches!(
            action(&option),
            Some(Action::Update { target, .. }) if *target == offered[1].definition
        ));
        Ok(())
    }

    #[test]
    fn a_new_assistant_can_take_another_name_and_appears_later() -> TestResult {
        let (rows, options) = definition_rows(LANGUAGE, &definitions("ab")?, NonZeroU64::MIN);
        assert!(
            rows.iter()
                .any(|row| row.contains("next start of the gateway"))
        );
        assert_eq!(options.len(), 4);
        assert!(matches!(action(&options[2]), Some(Action::Create { .. })));
        assert!(matches!(
            options[3].command,
            Command::EditNote(NoteEditor::Owner(OwnerEditor::Provisioning(_)))
        ));
        Ok(())
    }

    #[test]
    fn the_confirmation_names_every_effect_of_an_update() -> TestResult {
        let subject = draft(counts())?.subject;
        let target = definitions("cd")?.swap_remove(1).definition;
        let change = Change::Migrate { subject, target };
        let preview: Preview = serde_json::from_value(json!({
            "kind": "migrate",
            "from": {"id": "personal", "revision": 1, "digest": "ab".repeat(32)},
            "to": {"id": "personal", "revision": 2, "digest": "cd".repeat(32)},
            "persona": [{"field": "humor", "current": {"kind": "text", "text": "dry"}}],
            "policy": [
                {"name": "max_tokens", "previous": "100", "current": "200"},
                {"name": "tools_not_listed", "current": "7"},
                {"name": "added_later", "previous": "one"},
            ],
            "tools_added": ["send"],
            "tools_removed": ["read", "write"],
            "disclosures_ended": 3,
            "grants_ended": 4,
        }))?;
        let text = summary(LANGUAGE, &change, &preview, Some("Mira"))
            .ok_or("summary")?
            .join("\n");
        for part in [
            "Mira (old-1)",
            "revision 1 → 2",
            "Not set → dry",
            "Token limit: 100 → 200",
            "not listed: 7",
            "added_later: one → Not set",
            "Added tools: send",
            "Removed tools: read, write",
            "At least 3 memory approvals and 4 other approvals",
            "learned values stay",
            "until the next start of the gateway",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }

        let unknown: PolicyDifference =
            serde_json::from_value(json!({"name": "previous_definition", "current": "unknown"}))?;
        assert!(policy_line(LANGUAGE, &unknown).contains("does not mean unchanged"));
        let unknown: PolicyDifference = serde_json::from_value(
            json!({"name": "skills", "previous": "unknown", "current": "plan"}),
        )?;
        assert_eq!(policy_line(LANGUAGE, &unknown), "Skills: unknown → plan");
        Ok(())
    }

    #[test]
    fn a_result_names_only_a_known_kind() -> TestResult {
        let text = |revision, kind| -> TestResult<String> {
            let result = applied(revision)?;
            let (text, options) =
                outcome_page(LANGUAGE, &result, "request-1", kind, NonZeroU64::MIN)
                    .ok_or("outcome")?;
            assert!(options.is_empty());
            Ok(text)
        };
        assert!(text(1, None)?.contains("was added"));
        assert!(text(3, Some(Kind::Update))?.contains("was updated"));
        assert!(text(3, Some(Kind::Retire))?.contains("was retired"));
        assert_eq!(text(3, None)?, "The confirmed change is done.");
        Ok(())
    }

    #[test]
    fn only_a_protected_update_asks_for_the_right_again() -> TestResult {
        let page = |kind| {
            outcome_page(LANGUAGE, &Outcome::Protected {}, "", kind, NonZeroU64::MIN)
                .map(|(text, _)| text)
        };
        assert!(
            page(Some(Kind::Update))
                .ok_or("outcome")?
                .contains("does not cover updates yet")
        );
        assert!(needs_new_right(&Outcome::Protected {}, Some(Kind::Update)));
        for other in [None, Some(Kind::Create), Some(Kind::Retire)] {
            assert!(!needs_new_right(&Outcome::Protected {}, other));
            assert!(
                page(other)
                    .ok_or("outcome")?
                    .contains("Nothing was changed")
            );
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
