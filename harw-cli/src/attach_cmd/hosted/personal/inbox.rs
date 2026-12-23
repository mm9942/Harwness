//! A local navigation anchor never changes the shared read position.
//! Reading a page and marking it read have independent SDK calls. The
//! latter requires the reviewed page, prior shared cursor and live grant.

use harwness_sdk::AssistantInboxReply;
use serde_json::json;

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, selection_review,
};

impl Chat {
    pub(super) async fn unread(&mut self) -> Result<Option<AssistantInboxReply>, String> {
        self.require(Capability::ReadConversation)?;
        self.verify().await?;
        let start = std::time::Instant::now();
        let reply = self.client.inbox(&self.selection).await;
        self.verify().await?;
        match super::optional(reply)? {
            Some(reply) => {
                self.require_grant(reply.grant_revision)?;
                let current = self.selected()?;
                if current.instance != reply.instance
                    || current.definition != reply.definition
                    || current.config_revision != reply.config_revision
                {
                    return Err(CHANGED.into());
                }
                let expiry = super::projection_deadline(start, reply.checked_at, reply.expires_at)?;
                self.valid_until = Some(self.valid_until.map_or(expiry, |other| other.min(expiry)));
                Ok(Some(reply))
            }
            None => Ok(None),
        }
    }

    pub(super) fn badge(
        &self,
        report: &mut Report,
        reply: &AssistantInboxReply,
    ) -> Result<(), String> {
        let unread = self.translated(
            "personal.unread",
            "{count} unread",
            &[("count", &reply.unread_count.to_string())],
        );
        report.view.title = format!("{} · {unread}", report.view.title);
        let row = self.selected()?;
        report.view.subtitle = format!(
            "{} · {} · {} · {} · v{}",
            reply.initials,
            row.instance.key.instance_id.as_str(),
            self.source.alias,
            self.availability(row.availability),
            row.config_revision
        );
        report.json["checked_at"] = json!(reply.checked_at);
        let until_revoked = reply.expires_at == jiff::Timestamp::MAX;
        report.json["until_revoked"] = json!(until_revoked);
        report.json["expires_at"] = json!((!until_revoked).then_some(reply.expires_at));
        report.json["unread_count"] = json!(reply.unread_count);
        report.json["initials"] = json!(reply.initials);
        report.json["has_avatar"] = json!(reply.avatar_png.is_some());
        Ok(())
    }

    pub(super) async fn inbox(&mut self, mark: Option<&str>) -> Result<Report, String> {
        let mut report = self.history(None, None, None).await?;
        let before = self.inbox_snapshot.take().ok_or(UNAVAILABLE)?;
        let latest = self.history.as_ref().ok_or(CHANGED)?.latest();
        let review = if before.unread_count > 0
            && let Some(last) = latest.last()
        {
            Some(digest(&(
                "harw.cli.personal.mark-read.v1",
                self.store.binding(),
                selection_review(self.selected()?)?,
                before.grant_revision,
                &before.latest_unread,
                &before.through,
                before.unread_count,
                self.page_review(latest)?,
                &last.id,
            ))?)
        } else {
            None
        };
        let latest = latest.last().map(|message| message.id.clone());
        if let Some(token) = mark {
            if Some(token) != review.as_deref() {
                return Err(CHANGED.into());
            }
            let target = latest.as_ref().ok_or(CHANGED)?;
            self.verify().await?;
            self.require_grant(before.grant_revision)?;
            let start = std::time::Instant::now();
            let reply = self
                .client
                .mark_conversation_read(&self.selection, &before, target)
                .await
                .map_err(|_| {
                    self.label(
                        "personal.read_unknown",
                        "Read position unconfirmed. Reopen the inbox.",
                    )
                })?;
            self.verify().await?;
            self.require_grant(reply.grant_revision)?;
            if reply.through.as_ref() != Some(target)
                || reply.instance != before.instance
                || reply.definition != before.definition
                || reply.config_revision != before.config_revision
                || reply.grant_revision != before.grant_revision
            {
                return Err(CHANGED.into());
            }
            let expiry = super::projection_deadline(start, reply.checked_at, reply.expires_at)?;
            self.valid_until = Some(self.valid_until.map_or(expiry, |other| other.min(expiry)));
            let mut receipt = self.report(
                self.label("personal.inbox", "Inbox"),
                json!({
                    "through":reply.through,"applied":true,
                }),
            )?;
            self.badge(&mut receipt, &reply)?;
            receipt.view.rows.push(
                self.label("personal.marked", "Read position saved for your devices.")
                    .into(),
            );
            return Ok(receipt);
        }
        report.view.latest = false;
        report.view.submit_review = None;
        report.json["data"]["review"] = json!(null);
        report.cli_notes.clear();
        report.json["data"]["through"] = json!(before.through);
        report.json["data"]["read_review"] = json!(review);
        if let (Some(review), Some(_)) = (review, latest) {
            report.view.options.insert(
                0,
                OptionRow {
                    label: self
                        .label(
                            "personal.mark_read",
                            "Mark through the latest message as read",
                        )
                        .into(),
                    command: Command::MarkRead {
                        review: review.clone(),
                    },
                    confirmation: Some(self.translated("personal.mark_confirm","Mark all {count} unread messages in this conversation as read on your devices?", &[("count",&before.unread_count.to_string())])),
                },
            );
            report
                .cli_notes
                .push(format!("mark-read --review {review}"));
        } else {
            report.view.rows.push(
                self.label("personal.caught_up", "No unread messages.")
                    .into(),
            );
        }
        Ok(report)
    }
}
