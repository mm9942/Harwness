//! Reminders, results and proposals. Reading and acknowledging them never
//! moves the read position of the conversation.

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::slots::{
    Domain,
    notices::{Action, title},
};
use harwness_sdk::{
    ASSISTANT_NOTICES_PAGE, AssistantNoticeKind as Kind, AssistantNoticeRow as Row,
    AssistantNoticeSource as Source, AssistantNoticesAction, AssistantNoticesReply,
    AssistantNoticesRequest, AssistantNoticesResult as Outcome,
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.notices(action))
}

/// Binds a page and its rows to the exact selection, grant and release.
fn token(
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
    sharing: NonZeroU64,
) -> Result<String, String> {
    let digest = digest(&(
        "harw.cli.personal.notices.v1",
        binding,
        selection,
        grant,
        sharing,
    ))?;
    Ok(format!("{sharing}.{digest}"))
}

/// The release of the page that this token came from.
fn reviewed(
    review: &str,
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
) -> Result<NonZeroU64, String> {
    let sharing = review
        .split_once('.')
        .and_then(|(sharing, _)| sharing.parse().ok())
        .ok_or(CHANGED)?;
    if token(binding, selection, grant, sharing)? != review {
        return Err(CHANGED.into());
    }
    Ok(sharing)
}

fn offer(report: &mut Report, label: String, action: Action) {
    report.view.options.push(OptionRow {
        label,
        command: Command::Domain(Domain::Notices(action)),
        confirmation: None,
    });
}

impl Chat {
    /// Failure after dispatch never schedules a retry. A lost acknowledgement
    /// is reported as unconfirmed.
    async fn notices(&mut self, action: Action) -> Result<Report, String> {
        let selected = self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let page = |after, unread_only| AssistantNoticesAction::Page {
            after,
            limit: ASSISTANT_NOTICES_PAGE,
            unread_only,
        };
        let (action, review) = match action {
            Action::Open => (page(None, false), None),
            Action::Page {
                after,
                unread_only,
                review,
            } => (page(after, unread_only), review),
            Action::Acknowledge {
                id,
                revision,
                review,
            } => (
                AssistantNoticesAction::Acknowledge { id, revision },
                Some(review),
            ),
        };
        let selection = selection_review(selected)?;
        let grant = self
            .permissions
            .as_ref()
            .ok_or(UNAVAILABLE)?
            .grant_revision;
        let sharing_revision = review
            .map(|review| reviewed(&review, self.store.binding(), &selection, grant))
            .transpose()?;
        let request = AssistantNoticesRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action,
        };
        // A further page or an acknowledgement without a token ends here.
        request.validate().map_err(|_| CHANGED)?;
        let failure = if request.action.writes() {
            self.label(
                "uia_notices.unconfirmed",
                "Not confirmed. Open the list again.",
            )
        } else {
            UNAVAILABLE
        };
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self.client.notices_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(reply.grant_revision)
            .map_err(|_| failure)?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
        self.valid_until = Some(deadline.min(until));
        let review = token(
            self.store.binding(),
            &selection,
            grant,
            reply.sharing_revision,
        )
        .map_err(|_| failure)?;
        self.notice_report(&request.action, &reply, &review)
            .map_err(|_| failure.to_owned())
    }

    fn notice_report(
        &self,
        action: &AssistantNoticesAction,
        reply: &AssistantNoticesReply,
        review: &str,
    ) -> Result<Report, String> {
        let mut report = self.report(
            title(self.language),
            json!({
                "sharing_revision": reply.sharing_revision,
                "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
                "expires_at": reply.expires_at, "review": review,
            }),
        )?;
        let text = match &reply.result {
            Outcome::Page { rows, next, unread } => {
                let AssistantNoticesAction::Page { unread_only, .. } = action else {
                    return Err(CHANGED.into());
                };
                report.json["data"]["rows"] = json!(rows);
                report.json["data"]["next"] = json!(next);
                // Null means unknown, which is not zero.
                report.json["data"]["unread"] = json!(unread);
                self.notice_page(
                    &mut report,
                    rows,
                    next.as_deref(),
                    *unread,
                    *unread_only,
                    reply.checked_at,
                    review,
                );
                return Ok(report);
            }
            Outcome::Acknowledged { replay: false, .. } => self.label(
                "uia_notices.acknowledged",
                "Marked as read on all your devices.",
            ),
            Outcome::Acknowledged { replay: true, .. } => self.label(
                "uia_notices.already_acknowledged",
                "Already marked as read.",
            ),
            Outcome::Conflict {
                current_revision: None,
                ..
            } => self.label("uia_notices.gone", "This notice no longer exists."),
            Outcome::Conflict { .. } => self.label(
                "uia_notices.conflict",
                "The notice changed. Open the list again.",
            ),
            Outcome::Protected { .. } => self.protected_notice(),
        };
        report.json["data"]["result"] = json!(reply.result);
        report.view.rows.push(text.into());
        let back = self.label("uia_notices.back", "Back to the list");
        offer(&mut report, back.into(), Action::Open);
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn notice_page(
        &self,
        report: &mut Report,
        rows: &[Row],
        next: Option<&str>,
        unread: Option<u32>,
        unread_only: bool,
        checked_at: Timestamp,
        review: &str,
    ) {
        report.view.rows.push(unread.map_or_else(
            || {
                self.label(
                    "uia_notices.unread_unknown",
                    "Number of unread notices unknown",
                )
                .to_owned()
            },
            |count| {
                self.translated(
                    "personal.unread",
                    "{count} unread",
                    &[("count", &count.to_string())],
                )
            },
        ));
        if rows.is_empty() {
            report
                .view
                .rows
                .push(self.label("uia_notices.empty", "No notices.").into());
        }
        let read = self.label("uia_notices.acknowledge", "Mark as read");
        for (index, row) in rows.iter().enumerate() {
            let number = index + 1;
            report.view.rows.push(self.notice_row(number, row, checked_at));
            if row.protected || row.acknowledged_at.is_some() {
                continue;
            }
            offer(
                report,
                format!("{number} · {read}"),
                Action::Acknowledge {
                    id: row.id.clone(),
                    revision: row.revision,
                    review: review.to_owned(),
                },
            );
            report.cli_notes.push(format!(
                "notice-ack --id {} --revision {} --review {review}",
                row.id, row.revision
            ));
        }
        if let Some(next) = next {
            offer(
                report,
                self.label("uia_notices.older", "Older").into(),
                Action::Page {
                    after: Some(next.to_owned()),
                    unread_only,
                    review: Some(review.to_owned()),
                },
            );
            let filter = if unread_only { " --unread" } else { "" };
            report.cli_notes.push(format!(
                "notices --after {next} --review {review}{filter}"
            ));
        }
        let switch = if unread_only {
            self.label("uia_notices.show_all", "Show all")
        } else {
            self.label("uia_notices.only_unread", "Only unread")
        };
        offer(
            report,
            switch.into(),
            Action::Page {
                after: None,
                unread_only: !unread_only,
                review: None,
            },
        );
    }

    /// The expiry is compared with the clock of the host, not of this device.
    fn notice_row(&self, number: usize, row: &Row, checked_at: Timestamp) -> String {
        let at = |key: &str, english: &str, time: Timestamp| {
            self.translated(key, english, &[("time", &time.to_string())])
        };
        let mut line = format!(
            "{number} · {} · {}",
            self.notice_kind(row.kind),
            row.created_at
        );
        let Some(text) = row.text.as_deref().filter(|_| !row.protected) else {
            return format!("{line}\n{}", self.protected_notice());
        };
        let mut add = |part: &str| {
            line.push_str(" · ");
            line.push_str(part);
        };
        if let Some(due) = row.due_at {
            add(&at("uia_notices.due", "Due {time}", due));
        }
        match row.acknowledged_at {
            Some(time) => add(&at("uia_notices.read_at", "Read {time}", time)),
            None => add(self.label("uia_notices.new", "New")),
        }
        match row.expires_at {
            Some(until) if until <= checked_at => add(self.label("uia_notices.expired", "Expired")),
            Some(until) => add(&at("uia_notices.valid_until", "Valid until {time}", until)),
            None => {}
        }
        if let Some(source) = &row.source {
            add(&self.notice_source(source));
        }
        line.push('\n');
        if let Some(title) = &row.title {
            line.push_str(title);
            line.push('\n');
        }
        line.push_str(text);
        line
    }

    fn protected_notice(&self) -> &'static str {
        self.label(
            "uia_notices.protected",
            "Protected · The release of the source no longer applies.",
        )
    }

    fn notice_kind(&self, kind: Kind) -> &'static str {
        let (key, english) = match kind {
            Kind::Reminder => ("uia_notices.kind_reminder", "Reminder"),
            Kind::Research => ("uia_notices.kind_research", "Research"),
            Kind::Outreach => ("uia_notices.kind_outreach", "Message"),
            Kind::Watch => ("uia_notices.kind_watch", "Watch"),
            Kind::Briefing => ("uia_notices.kind_briefing", "Briefing"),
            Kind::Proposal => ("uia_notices.kind_proposal", "Proposal"),
            Kind::Work => ("uia_notices.kind_work", "Work"),
            Kind::Approval => ("uia_notices.kind_approval", "Approval"),
            Kind::Security => ("uia_notices.kind_security", "Security"),
        };
        self.label(key, english)
    }

    fn notice_source(&self, source: &Source) -> String {
        let (key, english, reference) = match source {
            Source::Schedule { id } => ("uia_notices.source_schedule", "Schedule", id.clone()),
            Source::Watch { id } => ("uia_notices.source_watch", "Watch", id.clone()),
            Source::Proposal { id } => ("uia_notices.source_proposal", "Proposal", id.clone()),
            Source::Incident { id } => ("uia_notices.source_incident", "Incident", id.clone()),
            Source::Work { work, attempt } => (
                "uia_notices.source_work",
                "Work",
                attempt.map_or_else(|| work.clone(), |attempt| format!("{work} #{attempt}")),
            ),
            Source::Approval { approval_id } => (
                "uia_notices.source_approval",
                "Approval",
                approval_id.clone(),
            ),
            Source::Message { item } => (
                "uia_notices.source_message",
                "Message",
                item.as_str().to_owned(),
            ),
            Source::Web { name, url } => {
                ("uia_notices.source_web", "Web", format!("{name} · {url}"))
            }
        };
        format!("{}: {reference}", self.label(key, english))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_of_another_grant_release_or_selection_is_refused() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let review = token("binding", "selection", first, first)?;
        assert_eq!(reviewed(&review, "binding", "selection", first)?, first);
        assert!(reviewed(&review, "binding", "selection", second).is_err());
        assert!(reviewed(&review, "binding", "other", first).is_err());
        assert!(reviewed(&review, "other", "selection", first).is_err());
        let digest = review.split_once('.').ok_or("no digest")?.1;
        for changed in [format!("2.{digest}"), format!("+1.{digest}"), digest.into()] {
            assert!(reviewed(&changed, "binding", "selection", first).is_err());
        }
        Ok(())
    }
}
