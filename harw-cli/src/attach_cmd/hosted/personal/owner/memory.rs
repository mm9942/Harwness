//! No private text or grant decision enters chat. Each operation is
//! constrained by the exact read or change token and the current server ACL.

mod display;
mod grants;
mod settings;

use super::*;
use harw_protocol::uia::{
    AssistantInstanceId, AssistantSharedMemoryAction as Shared,
    AssistantSharedMemoryPurpose as Purpose, AssistantSharedMemoryRecord as SharedRecord,
    AssistantSharedMemoryResult as SharedView, AssistantSharedMemoryRight as SharedRight,
    AssistantSharedMemoryState as SharedState,
};
use harw_tui::hosted::personal::{FactPick, TurnChoice, View, slots::memory_profile};
use harwness_sdk::{
    AssistantMemoryGrantAction as Rights, AssistantMemoryGrantResult as RightsView,
    AssistantMemoryGrantRight as GrantRight, AssistantMemoryNarrowing as Narrowing,
    AssistantMemoryProfileAction as ProfileAction, AssistantMemoryProfileView as ProfileView,
    AssistantMemoryReply as Reply, AssistantMemoryRequest, AssistantMemoryResult as Outcome,
    AssistantMemoryRow, AssistantRecallSelection, MAX_ASSISTANT_RECALL_FACTS,
};
use std::time::Duration;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

/// More rows of new grants than this belong into the command line.
const MAX_GRANT_OFFERS: usize = 48;
/// The presence line never delays a command for longer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const INSPECT: Fact = Fact::Profile {
    action: ProfileAction::Inspect,
};

fn target_scope(action: &Fact) -> Scope<'_> {
    match action {
        // A change under the generic memory scope also names an exact
        // revision or preview proof. Rescan actions need a dedicated view.
        Fact::Overview
        | Fact::Search { .. }
        | Fact::Shared { .. }
        | Fact::Profile { .. }
        | Fact::Rights { .. }
        | Fact::Settings { .. }
        | Fact::Candidates { .. }
        | Fact::Release { .. }
        | Fact::PreviewRescan { .. }
        | Fact::Rescan { .. }
        | Fact::RescanStatus { .. }
        | Fact::PreviewBroadRescan { .. }
        | Fact::BroadRescan { .. }
        | Fact::BroadRescanStatus { .. }
        | Fact::CancelBroadRescan { .. } => Scope::Memory,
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

/// This view has no destination confirmation or single-use proof dialog.
/// A shared review scope alone cannot authorize an attached terminal to rescan.
fn attached_scope(action: &Fact) -> Option<Scope<'_>> {
    (!action.requires_rescan()).then(|| target_scope(action))
}

/// The choice of a profile change. None inside follows the device.
fn profile_change(action: &Fact) -> Option<Option<&Narrowing>> {
    match action {
        Fact::Profile {
            action: ProfileAction::Select { narrowed, .. },
        } => Some(narrowed.as_ref()),
        _ => None,
    }
}

/// Whether the pick belongs to this selection, grant and sharing revision.
fn bound(pick: &FactPick, context: &str, sharing: NonZeroU64, now: Instant) -> bool {
    pick.context == context && pick.sharing == sharing && now < pick.until
}

/// The current row of a pick, if it is still exactly the one shown.
fn current_row<'a>(
    pick: &FactPick,
    rows: &'a [AssistantMemoryRow],
) -> Option<&'a AssistantMemoryRow> {
    rows.iter()
        .find(|row| AssistantRecallSelection::unchanged(&pick.row, row))
}

/// Positions of the picks the owner has to see and choose again.
fn refused_facts(
    facts: &[FactPick],
    rows: &[AssistantMemoryRow],
    context: &str,
    sharing: NonZeroU64,
    now: Instant,
) -> Vec<usize> {
    let changed =
        |pick: &FactPick| !bound(pick, context, sharing, now) || current_row(pick, rows).is_none();
    let facts = facts.iter().enumerate();
    facts
        .filter_map(|(index, pick)| changed(pick).then_some(index))
        .collect()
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
        if token.is_none() && action == INSPECT {
            return self.open_memory_profile().await;
        }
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

    /// Reads the overview first, because it works on every host and shows
    /// whether this one knows the profile. A refusal would not tell.
    pub(in super::super) async fn open_memory_profile(&mut self) -> Result<Report, String> {
        let mut overview = self.memory(Fact::Overview, None).await?;
        let data = &overview.json["data"];
        if data["profile_review"].is_null() {
            let older = memory_profile::older(self.language);
            overview.view.rows.insert(0, older.to_owned());
            overview.json["data"]["profile_supported"] = json!(false);
            return Ok(overview);
        }
        let sharing = data["sharing_revision"].as_u64().and_then(NonZeroU64::new);
        // The token of the overview needs newer permissions than this visit
        // has. Its release is bound directly instead.
        let mut access = self.review_authority(None, Scope::Memory)?;
        access.sharing = Some(sharing.ok_or(CHANGED)?);
        self.memory_visit(INSPECT, access, None, Approval::Displayed)
            .await
    }

    /// Learns the text of the presence line, once for each selection. Without
    /// an answer the line stays as it is.
    pub(in super::super) async fn probe_memory_profile(&mut self) {
        if !self.enrolled_owner_candidate() || !self.memory_profile.first_try() {
            return;
        }
        if let Some((text, until)) = self.memory_profile_line().await {
            self.memory_profile.show(text, until);
        }
    }

    /// Unlike a displayed review it does not shorten the selection.
    async fn memory_profile_line(&self) -> Option<(String, Instant)> {
        let selected = self.require(Capability::ReadConversation).ok()?;
        let request = AssistantMemoryRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: self.permissions.as_ref()?.grant_revision,
            sharing_revision: None,
            action: INSPECT,
        };
        let start = Instant::now();
        let deadline = self.valid_until?.min(start + PROBE_TIMEOUT);
        let call = async {
            self.verify().await.ok()?;
            let call = self.client.memory_if_current(
                &self.selection,
                request.grant_revision,
                None,
                INSPECT,
                || self.store.check().is_ok() && Instant::now() < deadline,
            );
            let (reply, _) = call.await.ok()?;
            self.verify().await.ok()?;
            Some(reply)
        };
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .ok()??;
        reply.validate_for(&request).ok()?;
        self.require_grant(reply.grant_revision).ok()?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at).ok()?;
        match &reply.result {
            Outcome::Profile { profile } => Some((
                memory_profile::header(self.language, profile, reply.partial),
                until,
            )),
            _ => None,
        }
    }

    async fn memory_call(
        &mut self,
        action: Fact,
        token: Option<&str>,
        approval: Approval<'_>,
    ) -> Result<Report, String> {
        let scope = attached_scope(&action).ok_or_else(|| self.invalid_review())?;
        let access = self.review_authority(token, scope)?;
        self.memory_visit(action, access, token, approval).await
    }

    async fn memory_visit(
        &mut self,
        action: Fact,
        access: Authority,
        token: Option<&str>,
        approval: Approval<'_>,
    ) -> Result<Report, String> {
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
                    if let Fact::Rights { action } = &request.action {
                        report.view.rows.extend(self.rights_change(action));
                    }
                    if let Fact::Settings { action } = &request.action {
                        report.view.rows.extend(self.settings_change(action));
                    }
                    if let Some(narrowed) = profile_change(&request.action) {
                        let effect = memory_profile::effect(self.language, narrowed);
                        report.view.rows.extend(effect);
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
        let lost = self.review_failure(writes);
        let failure = if profile_change(&request.action).is_some() {
            self.label(
                "uia_memory_profile.uncertain",
                "The change is not confirmed. Load the profile before you change anything.",
            )
        } else {
            lost
        };
        // Before sending, so that a lost answer leaves no outdated line.
        if matches!(&request.action, Fact::Select { .. })
            || profile_change(&request.action).is_some()
        {
            self.memory_profile.forget();
        }
        let call = self.client.memory_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < limit,
        );
        let ((reply, shared_spaces), start) = self
            .review_reply(&access, request.action.writes(), call)
            .await
            .map_err(|error| if error == lost { failure.into() } else { error })?;
        reply.validate_for(&request).map_err(|_| failure)?;
        // A picked fact may wait for its message as long as the host allows.
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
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
        if matches!(&request.action, Fact::Rights { .. })
            || matches!(&reply.result, Outcome::Rights { .. })
        {
            return self.rights_report(&reply, &access.context, review);
        }
        if matches!(&request.action, Fact::Settings { .. })
            || matches!(&reply.result, Outcome::Settings { .. })
        {
            return self.settings_report(&reply, &access.context, review);
        }
        if let Outcome::Profile { profile } = &reply.result {
            let text = memory_profile::header(self.language, profile, reply.partial);
            self.memory_profile.show(text, until);
        }
        let mut report =
            self.memory_report(&request.action, &reply, &access.context, review, until)?;
        // An older host never sees or offers the profile or the shared view.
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
            report.json["data"]["profile_review"] = json!(token);
            report
                .cli_notes
                .push(format!("profile show --review {token}"));
            offer(
                &mut report,
                memory_profile::title(self.language),
                Command::Memory {
                    action: INSPECT,
                    review: Some(token.clone()),
                },
                None,
            );
            self.offer_rights(&mut report, self.rights_title(), &token);
            if reply.access.select {
                self.offer_settings(&mut report, &token);
            }
        }
        // An edit ends every right on the earlier text.
        if shared_spaces
            && matches!(&request.action, Fact::Save { .. })
            && matches!(&reply.result, Outcome::Changed { .. })
        {
            let token = review.token(&access.context, Scope::Memory)?;
            let label = self.label("uia_memory_grants.check", "Check rights");
            self.offer_rights(&mut report, label, &token);
        }
        Ok(report)
    }

    /// One message with facts the owner picked. Every fact is read again
    /// first. The message is sent at most once, and only if all of them are
    /// still exactly as shown. Otherwise the first changed one is shown again.
    pub(in super::super) async fn submit_with_facts(
        &mut self,
        text: &str,
        facts: &[FactPick],
        review: &str,
        choice: TurnChoice,
        commands: &mut mpsc::Receiver<Command>,
        views: &mpsc::Sender<super::super::Reply>,
    ) -> Result<View, String> {
        self.preview = None;
        let rows = self.refresh(None).await?;
        if self.selection.selected().is_none() {
            self.retire();
            return Ok(self.chooser(&rows)?.view);
        }
        let mut access = self.review_authority(None, Scope::Memory)?;
        let sharing = match facts.first() {
            Some(pick) if facts.len() <= MAX_ASSISTANT_RECALL_FACTS => pick.sharing,
            _ => return self.show_refused(None, Vec::new()).await,
        };
        let now = Instant::now();
        if facts
            .iter()
            .any(|pick| !bound(pick, &access.context, sharing, now))
        {
            let refused = facts
                .iter()
                .filter(|pick| !bound(pick, &access.context, sharing, now))
                .collect();
            return self.show_refused(Some(self.recall_gone()), refused).await;
        }
        access.sharing = Some(sharing);
        for pick in facts {
            access.deadline = access.deadline.min(pick.until);
        }
        let current = self.current_facts(&access, facts).await;
        let refused = refused_facts(facts, &current, &access.context, sharing, Instant::now());
        if !refused.is_empty() {
            let refused = refused.iter().filter_map(|index| facts.get(*index));
            let refused = refused.collect();
            return self.show_refused(Some(self.recall_gone()), refused).await;
        }
        let mut selection = AssistantRecallSelection::default();
        let picked = facts
            .iter()
            .filter_map(|pick| current_row(pick, &current))
            .try_for_each(|row| selection.add(row));
        let composed = picked.and_then(|()| selection.compose(text));
        let Ok(composed) = composed.map(Zeroizing::new) else {
            return self.show_refused(None, Vec::new()).await;
        };
        self.submit_shown(&composed, review, choice, commands, views)
            .await
    }

    fn recall_gone(&self) -> &'static str {
        self.label(
            "personal.recall_gone",
            "A chosen memory is no longer available. Nothing was sent.",
        )
    }

    /// Metadata of the picked facts as the host lists them now. A failed read
    /// ends the search, so the facts it would have found stay missing.
    async fn current_facts(
        &self,
        access: &Authority,
        facts: &[FactPick],
    ) -> Vec<AssistantMemoryRow> {
        let mut found: Vec<AssistantMemoryRow> = Vec::new();
        for pick in facts {
            let mut offset = 0;
            // One page often lists several picks.
            while current_row(pick, &found).is_none() {
                let query = pick.row.fact.clone();
                let action = Fact::Search { query, offset };
                let Ok((rows, next)) = self.current_page(access, action).await else {
                    return found;
                };
                found.extend(rows.into_iter().filter(|row| {
                    facts
                        .iter()
                        .any(|pick| AssistantRecallSelection::unchanged(&pick.row, row))
                }));
                match next {
                    Some(next) if next > offset => offset = next,
                    _ => break,
                }
            }
        }
        found
    }

    /// One read for a message with facts. Unlike a displayed review it does
    /// not shorten the lifetime of the selection.
    async fn current_page(
        &self,
        access: &Authority,
        action: Fact,
    ) -> Result<(Vec<AssistantMemoryRow>, Option<u16>), String> {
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
        let limit = access.deadline;
        let call = self.client.memory_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < limit,
        );
        let ((reply, _), start) = self.review_reply(access, false, call).await?;
        reply.validate_for(&request).map_err(|_| UNAVAILABLE)?;
        if Some(reply.sharing_revision) != access.sharing {
            return Err(CHANGED.into());
        }
        projection_deadline(start, reply.checked_at, reply.expires_at)?;
        match reply.result {
            Outcome::Records { rows, next_offset } => Ok((rows, next_offset)),
            _ => Err(CHANGED.into()),
        }
    }

    /// Nothing was sent. An error here would retire the selection and lose
    /// the typed text, so the refusal is an ordinary view.
    async fn show_refused(
        &mut self,
        reason: Option<&'static str>,
        refused: Vec<&FactPick>,
    ) -> Result<View, String> {
        let again = match refused.first() {
            Some(pick) => {
                let query = pick.row.fact.clone();
                self.memory(Fact::Search { query, offset: 0 }, None)
                    .await
                    .ok()
            }
            None => None,
        };
        let mut report = match again {
            Some(report) => report,
            None => self.history(None, None, None).await?,
        };
        self.decorate(&mut report);
        let names: Vec<String> = refused
            .iter()
            .map(|pick| format!("{} / {}", pick.row.space, pick.row.fact))
            .collect();
        if !names.is_empty() {
            report.view.rows.insert(0, names.join("\n"));
        }
        report.view.status = reason.unwrap_or_else(|| self.invalid_review()).into();
        report.view.recall_refused = true;
        self.verify().await?;
        Ok(report.view)
    }

    /// A sent message with its facts as sources instead of the directive.
    pub(in super::super) fn with_sources(&self, text: &str) -> String {
        let Some(prefix) = AssistantRecallSelection::parse_prefix(text) else {
            return text.to_owned();
        };
        let sources: Vec<String> = prefix
            .facts
            .iter()
            .map(|(space, fact)| format!("{space} / {fact}"))
            .collect();
        format!(
            "[{} · {}] {}",
            self.label("personal.recall_sources", "Memories used"),
            sources.join(", "),
            prefix.text
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str) -> AssistantMemoryRow {
        AssistantMemoryRow {
            space: "house".into(),
            fact: name.into(),
            project: false,
            revision: 3,
            updated: Timestamp::UNIX_EPOCH,
            can_save: true,
            read_revision: 5,
            inference_revision: Some(6),
            outreach_revision: None,
            inference: true,
            outreach: false,
        }
    }

    fn pick(name: &str, now: Instant) -> FactPick {
        FactPick {
            row: row(name),
            context: "context".into(),
            sharing: NonZeroU64::MIN,
            until: now + std::time::Duration::from_secs(60),
        }
    }

    #[test]
    fn a_general_memory_review_cannot_authorize_a_rescan() {
        let proof = harw_types::ContentDigest::of(b"review");
        for action in [
            Fact::PreviewRescan {
                space: "private".into(),
                expected: 4,
            },
            Fact::Rescan {
                space: "private".into(),
                expected: 4,
                proof,
            },
            Fact::RescanStatus { proof },
            Fact::PreviewBroadRescan {
                space: "private".into(),
                expected: 4,
            },
            Fact::BroadRescan {
                space: "private".into(),
                expected: 4,
                proof,
            },
            Fact::BroadRescanStatus { proof },
            Fact::CancelBroadRescan { proof },
        ] {
            assert!(attached_scope(&action).is_none());
        }
        assert!(matches!(
            attached_scope(&Fact::Overview),
            Some(Scope::Memory)
        ));
        assert!(matches!(attached_scope(&INSPECT), Some(Scope::Memory)));
    }

    #[test]
    fn only_facts_exactly_as_shown_travel_with_a_message() {
        let now = Instant::now();
        let facts = [pick("food", now), pick("tools", now)];
        let check = |rows: &[AssistantMemoryRow]| {
            refused_facts(&facts, rows, "context", NonZeroU64::MIN, now)
        };
        // Neither the order nor other rows matter.
        assert!(check(&[row("tools"), row("foods"), row("food")]).is_empty());
        assert_eq!(check(&[row("food")]), [1]);
        assert_eq!(check(&[]), [0, 1]);
        let changes: [fn(&mut AssistantMemoryRow); 4] = [
            |row| row.revision = 4,
            |row| (row.inference, row.inference_revision) = (false, None),
            |row| row.inference_revision = Some(7),
            // Deleted and created again with the same revision number.
            |row| (row.updated, row.read_revision) = (Timestamp::MAX, 8),
        ];
        for change in changes {
            let mut other = row("food");
            change(&mut other);
            assert_eq!(check(&[other, row("tools")]), [0]);
        }
    }

    #[test]
    fn a_pick_ends_with_its_approval() {
        let now = Instant::now();
        let facts = [pick("food", now)];
        let rows = [row("food")];
        let second = NonZeroU64::MIN.saturating_add(1);
        let end = facts[0].until;
        for (context, sharing, now, refused) in [
            ("context", NonZeroU64::MIN, now, false),
            ("other grant", NonZeroU64::MIN, now, true),
            ("context", second, now, true),
            ("context", NonZeroU64::MIN, end, true),
        ] {
            assert_eq!(
                !refused_facts(&facts, &rows, context, sharing, now).is_empty(),
                refused
            );
        }
    }
}
