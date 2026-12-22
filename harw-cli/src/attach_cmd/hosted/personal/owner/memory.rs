//! No private text or grant decision enters chat. Each operation is
//! constrained by the exact read or change token and the current server ACL.

mod display;

use super::*;
use harw_protocol::uia::{
    AssistantInstanceId, AssistantSharedMemoryAction as Shared,
    AssistantSharedMemoryPurpose as Purpose, AssistantSharedMemoryRecord as SharedRecord,
    AssistantSharedMemoryResult as SharedView, AssistantSharedMemoryRight as SharedRight,
    AssistantSharedMemoryState as SharedState,
};
use harwness_sdk::{
    AssistantMemoryReply as Reply, AssistantMemoryRequest, AssistantMemoryResult as Outcome,
};

/// More rows of new grants than this belong into the command line.
const MAX_GRANT_OFFERS: usize = 48;

fn target_scope(action: &Fact) -> Scope<'_> {
    match action {
        // Every shared change also names an exact revision or preview proof.
        Fact::Overview | Fact::Search { .. } | Fact::Shared { .. } => Scope::Memory,
        Fact::Get { space, fact } => Scope::MemoryGet(space, fact),
        Fact::Save {
            space, expected: 0, ..
        } => Scope::MemoryCreate(space),
        Fact::Save {
            space,
            fact,
            expected,
            ..
        }
        | Fact::Forget {
            space,
            fact,
            expected,
        } => Scope::MemoryRecord(space, fact, *expected),
        Fact::Select { expected, .. } => Scope::MemorySelection(*expected),
        Fact::Revoke {
            space,
            fact,
            expected,
            right,
        } => Scope::MemoryRight(space, fact, *expected, *right),
    }
}

enum Approval<'a> {
    Displayed,
    Cli(Option<&'a str>),
}

impl Chat {
    pub(in super::super) async fn memory_cli(
        &mut self,
        arguments: Memory,
    ) -> Result<Report, String> {
        let (action, token, confirm) = arguments.command()?;
        self.memory_call(action, token.as_deref(), Approval::Cli(confirm.as_deref()))
            .await
    }

    pub(in super::super) async fn memory(
        &mut self,
        action: Fact,
        token: Option<&str>,
    ) -> Result<Report, String> {
        self.memory_call(action, token, Approval::Displayed).await
    }

    async fn memory_call(
        &mut self,
        action: Fact,
        token: Option<&str>,
        approval: Approval<'_>,
    ) -> Result<Report, String> {
        let access = self.review_authority(token, target_scope(&action))?;
        let selected = self.selected()?;
        let request = AssistantMemoryRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let writes = request.action.writes();
        let limit = access.deadline;
        if writes && let Approval::Cli(confirm) = approval {
            let checksum = digest(&(
                "harw.cli.memory.confirm.v1",
                &access.context,
                token,
                &request,
            ))?;
            match confirm {
                None => {
                    let mut report = self.report(
                        self.label("personal.review_change", "Review this change"),
                        json!({
                            "state":"preview","action":request.action,"grant_revision":access.grant,
                            "sharing_revision":access.sharing,"confirmation":checksum,
                        }),
                    )?;
                    report
                        .view
                        .rows
                        .push(serde_json::to_string(&request.action).map_err(|_| CHANGED)?);
                    if let Fact::Shared { action } = &request.action {
                        report.view.rows.extend(self.shared_change(action));
                        if let Shared::Grant { expires_at, .. } = action {
                            report.json["data"]["until_revoked"] = json!(expires_at.is_none());
                        }
                    }
                    report.cli_notes.push(format!(
                        "Nach Prüfung mit --confirm {checksum} und denselben Daten bestätigen."
                    ));
                    report.view.valid_until = Some(limit);
                    return Ok(report);
                }
                Some(token) if token != checksum => return Err(CHANGED.into()),
                Some(_) => {}
            }
        }
        let failure = self.review_failure(writes);
        let call = self.client.memory_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < limit,
        );
        let ((reply, shared_spaces), start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let review = self
            .reviewed_until(
                reply.sharing_revision,
                start,
                reply.checked_at,
                reply.expires_at,
            )
            .map_err(|_| failure)?;
        if matches!(&request.action, Fact::Shared { .. })
            || matches!(&reply.result, Outcome::Shared { .. })
        {
            return self.shared_report(&reply, &access.context, review);
        }
        let mut report = self.memory_report(&request.action, &reply, &access.context, review)?;
        // An older host never sees or offers the shared view.
        if shared_spaces && matches!(&request.action, Fact::Overview) {
            let token = review.token(&access.context, Scope::Memory)?;
            report.json["data"]["shared_review"] = json!(token);
            report
                .cli_notes
                .push(format!("shared spaces --review {token}"));
            offer(
                &mut report,
                self.label("personal.shared_memories", "Shared by assistants"),
                shared(Shared::Spaces, &token),
                None,
            );
        }
        Ok(report)
    }

    fn shared_term(&self, expires_at: Option<Timestamp>) -> String {
        match expires_at {
            None => self
                .label("personal.shared_until_revoked", "Until revoked")
                .to_owned(),
            Some(end) => self.translated(
                "personal.shared_until",
                "Until {expiry}",
                &[("expiry", &end.to_string())],
            ),
        }
    }

    fn shared_right(&self, right: SharedRight, purpose: Purpose) -> String {
        let right = match right {
            SharedRight::Read => self.label("personal.fact_read", "Read"),
            SharedRight::Write => self.label("personal.fact_write", "Write"),
        };
        let purpose = match purpose {
            Purpose::Conversation => self.label("personal.shared_conversation", "Conversations"),
            Purpose::Lessons => self.label("personal.shared_lessons", "Lessons"),
        };
        format!("{right} · {purpose}")
    }

    fn shared_state(&self, state: SharedState) -> &'static str {
        match state {
            SharedState::Active => self.label("personal.shared_active", "Active"),
            SharedState::Expired => self.label("personal.shared_expired", "Expired"),
            SharedState::Paused => self.label("personal.shared_paused", "Assistant paused"),
            SharedState::Unavailable => {
                self.label("personal.shared_unavailable", "Assistant not available")
            }
            SharedState::ModelChanged => self.label(
                "personal.shared_model_changed",
                "Model changed. Grant again to continue.",
            ),
        }
    }

    fn shared_model(&self, provider: Option<&String>, model: Option<&String>) -> String {
        match (provider, model) {
            (Some(provider), Some(model)) => format!("{provider} / {model}"),
            _ => self
                .label("personal.shared_no_model", "No confirmed model")
                .to_owned(),
        }
    }

    fn shared_record(&self, record: &SharedRecord) -> String {
        format!(
            "{} · v{} · {} · {}",
            record.fact,
            record.revision,
            record.author.as_str(),
            record.updated
        )
    }

    /// Recipient, right, purpose and end of a change in plain words.
    fn shared_change(&self, action: &Shared) -> Option<String> {
        let (space, instance, right, end) = match action {
            Shared::Grant {
                space,
                instance,
                right,
                purpose,
                expires_at,
                ..
            } => (
                space,
                instance,
                self.shared_right(*right, *purpose),
                self.shared_term(*expires_at),
            ),
            Shared::Revoke {
                space,
                instance,
                right,
                purpose,
                ..
            } => (
                space,
                instance,
                self.shared_right(*right, *purpose),
                self.label("personal.fact_revoke", "Revoke").to_owned(),
            ),
            _ => return None,
        };
        Some(format!("{space} · {} · {right} · {end}", instance.as_str()))
    }

    fn shared_report(
        &self,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let token = review.token(context, Scope::Memory)?;
        let title = self.label("personal.shared_memories", "Shared by assistants");
        let mut report = self.report(
            title,
            json!({
                "result":reply.result,"grant_revision":reply.grant_revision,
                "sharing_revision":reply.sharing_revision,"checked_at":reply.checked_at,
                "expires_at":reply.expires_at,"access":reply.access,"shared_review":token,
            }),
        )?;
        report.view.rows.push(format!(
            "v{} · {}",
            reply.sharing_revision, reply.expires_at
        ));
        report.cli_notes.push(format!("shared --review {token}"));
        match &reply.result {
            Outcome::Shared { result } => {
                self.shared_view(&mut report, result, reply.access.view, &token);
            }
            Outcome::Changed { revision, replay } => {
                let state = if *replay {
                    self.label("personal.notes_replayed", "Earlier change already recorded")
                } else {
                    self.label("personal.review_done", "Change saved")
                };
                report.view.rows.push(format!("{state} · v{revision}"));
            }
            Outcome::Conflict { .. } => report.view.rows.push(
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
            _ => return Err(CHANGED.into()),
        }
        if !matches!(
            &reply.result,
            Outcome::Shared {
                result: SharedView::Spaces { .. }
            }
        ) {
            offer(&mut report, title, shared(Shared::Spaces, &token), None);
        }
        offer(
            &mut report,
            self.label("personal.memories", "Memories"),
            Command::memory(),
            None,
        );
        Ok(report)
    }

    fn shared_view(&self, report: &mut Report, result: &SharedView, view: bool, token: &str) {
        let read = self.label("personal.fact_read", "Read");
        match result {
            SharedView::Spaces {
                rows, assistants, ..
            } => {
                if rows.is_empty() {
                    report.view.rows.push(
                        self.label("personal.shared_none", "No shared memory yet")
                            .to_owned(),
                    );
                }
                for row in rows {
                    let counts = self.translated(
                        "personal.shared_counts",
                        "{records} entries · {readers} can read · {writers} can write",
                        &[
                            ("records", &row.records.to_string()),
                            ("readers", &row.readers.to_string()),
                            ("writers", &row.writers.to_string()),
                        ],
                    );
                    report.view.rows.push(format!("{} · {counts}", row.space));
                    offer(
                        report,
                        format!(
                            "{} · {}",
                            self.label("personal.shared_open", "Open"),
                            row.space
                        ),
                        shared(
                            Shared::Space {
                                space: row.space.clone(),
                            },
                            token,
                        ),
                        None,
                    );
                }
                for assistant in assistants {
                    let state = if assistant.active {
                        self.shared_state(SharedState::Active)
                    } else {
                        self.shared_state(SharedState::Paused)
                    };
                    report.view.rows.push(format!(
                        "{} · {state} · {}",
                        assistant.instance.as_str(),
                        self.shared_model(assistant.provider.as_ref(), assistant.model.as_ref())
                    ));
                }
                let mut choices = Vec::new();
                for row in rows {
                    for assistant in assistants.iter().filter(|assistant| assistant.active) {
                        if assistant.provider.is_some() {
                            choices.push((&row.space, &assistant.instance, SharedRight::Read));
                        }
                        choices.push((&row.space, &assistant.instance, SharedRight::Write));
                    }
                }
                for (space, instance, right) in choices.iter().take(MAX_GRANT_OFFERS) {
                    self.shared_preview(report, space, instance, *right, token);
                }
                if choices.len() > MAX_GRANT_OFFERS {
                    report.view.rows.push(
                        self.label(
                            "personal.shared_more",
                            "More grants are available in the command line.",
                        )
                        .to_owned(),
                    );
                }
            }
            SharedView::Space {
                space,
                grants,
                records,
            } => {
                let space = &space.space;
                for grant in grants {
                    let mut line = format!(
                        "{} · {} · {} · {}",
                        grant.instance.as_str(),
                        self.shared_right(grant.right, grant.purpose),
                        self.shared_term(grant.expires_at),
                        self.shared_state(grant.state)
                    );
                    if grant.right == SharedRight::Read {
                        line = format!(
                            "{line} · {}",
                            self.shared_model(grant.provider.as_ref(), grant.model.as_ref())
                        );
                    }
                    report
                        .view
                        .rows
                        .push(format!("{space} · {line} · v{}", grant.revision));
                    let action = Shared::Revoke {
                        space: space.clone(),
                        instance: grant.instance.clone(),
                        right: grant.right,
                        purpose: grant.purpose,
                        expected: grant.revision,
                    };
                    let label = format!(
                        "{} · {space} · {} · {} · v{}",
                        self.label("personal.fact_revoke", "Revoke"),
                        grant.instance.as_str(),
                        self.shared_right(grant.right, grant.purpose),
                        grant.revision
                    );
                    offer(
                        report,
                        label.clone(),
                        shared(action, token),
                        Some(format!("{label}?")),
                    );
                    if grant.state == SharedState::ModelChanged {
                        self.shared_preview(
                            report,
                            space,
                            &grant.instance,
                            SharedRight::Read,
                            token,
                        );
                    }
                }
                if records.is_empty() {
                    report.view.rows.push(
                        self.label("personal.review_empty", "No eligible entries")
                            .to_owned(),
                    );
                }
                for record in records {
                    let row = format!("{space} / {}", self.shared_record(record));
                    if view {
                        offer(
                            report,
                            format!("{read} · {space} / {}", record.fact),
                            shared(
                                Shared::Get {
                                    space: space.clone(),
                                    fact: record.fact.clone(),
                                },
                                token,
                            ),
                            None,
                        );
                    }
                    self.shared_forget(report, space, record, token);
                    report.view.rows.push(row);
                }
            }
            SharedView::Record {
                space,
                record,
                text,
            } => {
                report
                    .view
                    .rows
                    .push(format!("{space} / {}", self.shared_record(record)));
                report.view.rows.push(text.clone());
                self.shared_forget(report, space, record, token);
            }
            SharedView::Preview {
                space,
                instance,
                right,
                purpose,
                expires_at,
                provider,
                model,
                records,
                proof,
                ..
            } => {
                let grant = Shared::Grant {
                    space: space.clone(),
                    instance: instance.clone(),
                    right: *right,
                    purpose: *purpose,
                    expires_at: *expires_at,
                    proof: *proof,
                };
                let mut lines: Vec<String> = self.shared_change(&grant).into_iter().collect();
                if *right == SharedRight::Read {
                    lines.push(self.shared_model(provider.as_ref(), model.as_ref()));
                    lines.push(
                        self.label(
                            "personal.shared_later",
                            "Includes entries that you approve later.",
                        )
                        .to_owned(),
                    );
                }
                let prompt = format!(
                    "{}\n{}",
                    self.label("personal.shared_grant", "Grant this access"),
                    lines.join("\n")
                );
                report.view.rows.append(&mut lines);
                report.view.rows.extend(
                    records
                        .iter()
                        .map(|record| format!("{space} / {}", self.shared_record(record))),
                );
                report.cli_notes.push(format!("grant --proof {proof}"));
                offer(
                    report,
                    self.label("personal.shared_grant", "Grant this access"),
                    shared(grant, token),
                    Some(prompt),
                );
            }
        }
    }

    /// Opens the exact preview. Only its own proof can make the grant.
    fn shared_preview(
        &self,
        report: &mut Report,
        space: &str,
        instance: &AssistantInstanceId,
        right: SharedRight,
        token: &str,
    ) {
        let purpose = Purpose::Conversation;
        offer(
            report,
            format!(
                "+ {} · {space} · {}",
                self.shared_right(right, purpose),
                instance.as_str()
            ),
            shared(
                Shared::Preview {
                    space: space.to_owned(),
                    instance: instance.clone(),
                    right,
                    purpose,
                    expires_at: None,
                },
                token,
            ),
            None,
        );
    }

    fn shared_forget(&self, report: &mut Report, space: &str, record: &SharedRecord, token: &str) {
        let label = format!(
            "{} · {space} / {} · v{}",
            self.label("personal.fact_forget", "Forget memory"),
            record.fact,
            record.revision
        );
        offer(
            report,
            label.clone(),
            shared(
                Shared::Forget {
                    space: space.to_owned(),
                    fact: record.fact.clone(),
                    expected: record.revision,
                },
                token,
            ),
            Some(format!("{label}?")),
        );
    }
}

fn shared(action: Shared, token: &str) -> Command {
    Command::Memory {
        action: Fact::Shared { action },
        review: Some(token.to_owned()),
    }
}
