//! Adding or retiring an assistant of the same owner. Every step carries its
//! own typed input, so nothing is kept here. A change is previewed, confirmed
//! and sent once. A lost answer is shown as unconfirmed and can be checked.
//! There is no text entry, so a new assistant takes the name of its
//! definition.

use std::{num::NonZeroU64, time::Instant};

use harw_config::UiLanguage;
use harw_tui::{
    hosted::personal::slots::{
        Domain,
        provisioning::{Action, Confirmed, Retirement, area, refusal, title, work},
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::SessionId;
use harwness_sdk::{
    AssistantInstalledDefinition as Definition, AssistantInstanceRef, AssistantOpenWorkDecision,
    AssistantOpenWorkRow, AssistantProvisioningAction as Call,
    AssistantProvisioningChange as Change, AssistantProvisioningPreview as Preview,
    AssistantProvisioningReply as Reply, AssistantProvisioningResult as Outcome,
    AssistantProvisioningStorage as Storage, AssistantRetirementArea as Area,
    AssistantRetirementInventory as Inventory, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError,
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

fn check(language: UiLanguage, request_id: &str) -> OptionRow {
    offer(
        tr_for(language, "uia_provisioning.check_status", "Check status"),
        Action::Status {
            request_id: request_id.to_owned(),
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
                    result => self.provisioning_outcome(&result, "", right),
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
                let call = Call::Apply {
                    change: ready.change,
                    review: ready.review,
                    review_until: ready.review_until,
                    request_id: ready.request_id.clone(),
                };
                self.provisioning_send(call, &ready.request_id, ready.right)
                    .await
            }
            Action::Resume { request_id, right } => {
                let call = Call::Resume {
                    request_id: request_id.clone(),
                };
                self.provisioning_send(call, &request_id, right).await
            }
            Action::Status { request_id } => {
                let call = Call::Status {
                    request_id: request_id.clone(),
                };
                match self.provisioning_call(None, call).await? {
                    Answer::Reply(reply, _) => self.provisioning_outcome(
                        &reply.result,
                        &request_id,
                        reply.provisioning_revision,
                    ),
                    Answer::Missing(missing) => self.provisioning_missing(missing, false).await,
                    Answer::Lost => Err(UNAVAILABLE.into()),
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
                "This device may not add or retire UIAs. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
            )
            .into(),
        )?;
        // Runs on the server only. It is shown and never executed here.
        report.view.rows.push(format!(
            "harw uia provisioning --device {} --access allow",
            self.source.enrollment.local.node_id().as_str()
        ));
        report.view.rows.push(
            self.label(
                "uia_provisioning.right_until",
                "The right lasts until you revoke it with “--access off”.",
            )
            .into(),
        );
        Ok(report)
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
                },
            ));
        }
        let (rows, options) = definition_rows(language, definitions, right);
        report.view.rows.extend(rows);
        report.view.options.extend(options);
        if let Some(offset) = *next_offset {
            report.view.options.push(offer(
                tr_for(language, "uia_provisioning.more", "More definitions"),
                Action::Page { offset, right },
            ));
        }
        // Only the first page lists the assistants.
        if offset == 0 {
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
            return self.provisioning_outcome(&reply.result, "", right);
        };
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(review_until))?;
        // Only a review shortens the page. Other pages keep the lease.
        self.valid_until = Some(self.valid_until.map_or(until, |lease| lease.min(until)));
        let rows = summary(language, &change, &preview, name.as_deref()).ok_or(CHANGED)?;
        let label = match &change {
            Change::Create { .. } => {
                tr_for(language, "uia_provisioning.confirm_create", "Add this UIA")
            }
            Change::Retire { .. } | Change::Migrate { .. } => tr_for(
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
        right: NonZeroU64,
    ) -> Result<Report, String> {
        let answer = self.provisioning_call(Some(right), call).await?;
        if let Answer::Reply(reply, _) = &answer {
            return self.provisioning_outcome(&reply.result, request_id, right);
        }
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
        report.view.options.push(check(self.language, request_id));
        Ok(report)
    }

    /// Exactly what the host reports. Only a stored result counts as done.
    fn provisioning_outcome(
        &self,
        result: &Outcome,
        request_id: &str,
        right: NonZeroU64,
    ) -> Result<Report, String> {
        let language = self.language;
        let mut report = self.report(title(language), json!({"result": result}))?;
        let (text, options) = outcome_page(language, result, request_id, right).ok_or(CHANGED)?;
        report.view.rows.push(text);
        report.view.options.extend(options);
        report.view.options.push(reload(language));
        Ok(report)
    }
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

fn definition_rows(
    language: UiLanguage,
    definitions: &[Definition],
    right: NonZeroU64,
) -> (Vec<String>, Vec<OptionRow>) {
    let mut rows = vec![no_access(language).to_owned()];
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
    let mut options = Vec::with_capacity(definitions.len());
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
            "A retirement is final. The history and notes stay stored on the server.",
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
        _ => None,
    }
}

/// None for an answer that does not fit to a request about an outcome.
fn outcome_page(
    language: UiLanguage,
    result: &Outcome,
    request_id: &str,
    right: NonZeroU64,
) -> Option<(String, Vec<OptionRow>)> {
    let again = || vec![check(language, request_id)];
    Some(match result {
        // A new assistant starts with its first configuration.
        Outcome::Applied {
            config_revision, ..
        } if *config_revision == NonZeroU64::MIN => (
            tr_for(
                language,
                "uia_provisioning.created",
                "The new UIA was added. It appears after the next start of the gateway. You approve a model and device access separately on the server.",
            )
            .to_owned(),
            Vec::new(),
        ),
        Outcome::Applied { .. } => (
            tr_for(
                language,
                "uia_provisioning.retired",
                "The UIA was retired for good.",
            )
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

    type TestResult = Result<(), Box<dyn std::error::Error>>;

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
            let (_, options) =
                outcome_page(LANGUAGE, &result, "request-1", NonZeroU64::MIN).ok_or("outcome")?;
            let offers =
                |wanted: fn(&Action) -> bool| options.iter().filter_map(action).any(wanted);
            assert_eq!(
                offers(|action| matches!(action, Action::Resume { .. })),
                resumes
            );
            assert_eq!(
                offers(|action| matches!(
                    action,
                    Action::Status { request_id } if request_id == "request-1"
                )),
                checks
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
