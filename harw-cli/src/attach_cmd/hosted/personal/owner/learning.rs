//! A proposed field change has a one-use, short-lived selection token.
//! Approval or rejection always requires an explicit human action.

use harwness_sdk::{
    AssistantLearningField as Field, AssistantLearningProposal as Proposal,
    AssistantLearningRequest, AssistantLearningResult as Outcome,
};

use super::*;

impl Chat {
    pub(in super::super) async fn learning(
        &mut self,
        action: Learn,
        previous: Option<Instant>,
    ) -> Result<Report, String> {
        let mut access = self.review_authority(None, Scope::Learning)?;
        let selected = self.selected()?;
        let request = AssistantLearningRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let writes = !matches!(&request.action, Learn::List);
        let failure = self.review_failure(writes);
        let limit = previous.map_or(access.deadline, |prior| prior.min(access.deadline));
        access.deadline = limit;
        let call = self.client.learning_if_current(
            &self.selection,
            access.grant,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < limit,
        );
        let (reply, start) = self.review_reply(&access, writes, call).await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let until = self
            .limit_review(start, reply.checked_at, reply.expires_at)
            .map_err(|_| failure)?;
        let mut report = self.report(self.label("personal.learning","Preference review"), json!({
            "result":reply.result,"persona_revision":reply.persona_revision,"grant_revision":reply.grant_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,
        }))?;
        report.view.rows.push(format!(
            "Persona · v{} · {}",
            reply.persona_revision, reply.expires_at
        ));
        let status = match &reply.result {
            Outcome::Pending { rows } => {
                if rows.is_empty() {
                    self.label("personal.review_empty", "No eligible entries")
                } else {
                    for (index, row) in rows.iter().enumerate() {
                        self.proposal(&mut report, row, index + 1, until)?;
                    }
                    self.label("personal.choose_keys", "↑↓ Select · Enter Open")
                }
            }
            Outcome::Applied => self.label("personal.review_done", "Change saved"),
            Outcome::Unchanged => self.label("personal.review_unchanged", "No change needed"),
            Outcome::Rejected => self.label("personal.review_rejected", "Rejected"),
        };
        report.view.status = status.into();
        Ok(report)
    }

    fn proposal(
        &self,
        report: &mut Report,
        row: &Proposal,
        index: usize,
        until: Instant,
    ) -> Result<(), String> {
        let field = match row.field {
            Field::CommunicationStyle => self.label("personal.review_style", "Communication style"),
            Field::Interests => self.label("personal.review_interest", "Assistant interest"),
        };
        let prior = row
            .prior
            .map(|v| slug(&v))
            .transpose()?
            .unwrap_or_else(|| "—".into());
        let next = slug(&row.value)?;
        let scope = slug(&row.scope)?;
        let kind = if row.correction {
            self.label("personal.review_correct", "Correction")
        } else {
            field
        };
        let description = format!("{index} · {field} · {scope}\n{prior} → {next}");
        report.view.rows.push(description.clone());
        report
            .cli_notes
            .push(format!("{index} · --review {}", row.review));
        for (verb, action) in [
            (
                self.label("personal.review_apply", "Apply"),
                Learn::Approve {
                    review: row.review.clone(),
                },
            ),
            (
                self.label("personal.review_reject", "Reject"),
                Learn::Reject {
                    review: row.review.clone(),
                },
            ),
        ] {
            offer(
                report,
                format!("{index} · {kind} · {verb}"),
                Command::Learning {
                    action,
                    deadline: Some(until),
                },
                Some(format!("{description}\n\n{verb}?")),
            );
        }
        Ok(())
    }
}
