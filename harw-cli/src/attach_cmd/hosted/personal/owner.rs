//! Typed one-shot reviews for independently opted-in owner actions.
//! The operator controls never enter chat history or the model context.

mod arguments;
mod endpoints;
mod learning;
mod memory;
mod outreach;
mod planning;
mod scheduling;
mod timing;
pub(super) use arguments::{Learning, Memory, Planning};
use harw_tui::hosted::personal::{ReminderSource, TimingEditor};
use harwness_sdk::{
    AssistantOutreachAction as Contact, AssistantOutreachChange as Preference,
    AssistantScheduleChange as DateChange, AssistantSchedulingAction as Schedule,
};
pub(super) use scheduling::Automation;
pub(super) use timing::{Outreach, Scheduling};

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::{NoteEditor, OwnerEditor};
use harwness_sdk::{
    AssistantLearningAction as Learn, AssistantMemoryAction as Fact, AssistantMemoryRight as Right,
    AssistantPlanningAction as Plan, AssistantPlanningChange as Change,
};
use jiff::Timestamp;
use serde_json::json;

use super::notebook::review::{self, Review, Scope};
use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};

struct Authority {
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    context: String,
    deadline: Instant,
}

impl Chat {
    fn review_authority(&self, token: Option<&str>, scope: Scope<'_>) -> Result<Authority, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let permission = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        let context = review::context(self, permission)?;
        let previous = token
            .map(|token| {
                Review::verify(
                    token,
                    &context,
                    scope,
                    permission.checked_at,
                    self.permission_start.ok_or(CHANGED)?,
                )
            })
            .transpose()?;
        let limit = self.valid_until.ok_or(CHANGED)?;
        let deadline = previous.map_or(limit, |(_, until)| until.min(limit));
        if Instant::now() >= deadline {
            return Err(CHANGED.into());
        }
        Ok(Authority {
            grant: permission.grant_revision,
            sharing: previous.map(|item| item.0),
            context,
            deadline,
        })
    }

    /// Every read/change uses the remaining original review deadline, including
    /// identity refresh and carrier negotiation. Failure after dispatch never
    /// schedules a retry, even if a transport fails before returning a result.
    async fn review_reply<T>(
        &self,
        access: &Authority,
        writes: bool,
        call: impl std::future::Future<Output = harwness_sdk::Result<T>>,
    ) -> Result<(T, Instant), String> {
        let failure = self.review_failure(writes);
        self.verify().await?;
        let start = Instant::now();
        if start >= access.deadline {
            return Err(CHANGED.into());
        }
        let reply = tokio::time::timeout_at(access.deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(access.grant).map_err(|_| failure)?;
        if Instant::now() >= access.deadline {
            return Err(failure.into());
        }
        Ok((reply, start))
    }

    fn reviewed_until(
        &mut self,
        sharing: NonZeroU64,
        start: Instant,
        checked: Timestamp,
        expires: Timestamp,
    ) -> Result<Review, String> {
        let review = Review::at(sharing, checked, expires)?;
        self.valid_until = Some(
            self.valid_until
                .ok_or(CHANGED)?
                .min(review.deadline(start)?),
        );
        Ok(review)
    }

    fn review_failure(&self, writes: bool) -> &'static str {
        if writes {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        }
    }

    fn limit_review(
        &mut self,
        start: Instant,
        checked: Timestamp,
        expires: Timestamp,
    ) -> Result<Instant, String> {
        let until = projection_deadline(start, checked, expires)?;
        let limit = self.valid_until.ok_or(CHANGED)?.min(until);
        self.valid_until = Some(limit);
        Ok(limit)
    }

    fn invalid_review(&self) -> &'static str {
        self.label(
            "personal.review_invalid",
            "Check the current selection, length and format.",
        )
    }
}

fn offer(
    report: &mut Report,
    label: impl Into<String>,
    command: Command,
    confirmation: Option<String>,
) {
    report.view.options.push(OptionRow {
        label: label.into(),
        command,
        confirmation,
    });
}

fn edit(input: OwnerEditor) -> Command {
    Command::EditNote(NoteEditor::Owner(input))
}

/// Preserve closed protocol terms for exact CLI and owner-policy comparisons.
fn slug(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(|| CHANGED.into())
}
