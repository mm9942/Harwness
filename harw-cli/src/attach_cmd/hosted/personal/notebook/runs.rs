//! Completed runs of one schedule: what was checked, what changed and what
//! could not be checked. Runs belong to the automation release, which has its
//! own sharing revision, so no review value of a note ever fits here. Saving
//! a result is sent once, and a lost answer is never repeated.

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::{Command, NotebookCommand, OptionRow};
use harw_types::WorkId;
use harwness_sdk::{
    AssistantAutomationAction as Action, AssistantAutomationReply as Reply,
    AssistantAutomationRequest, AssistantAutomationResult as Outcome,
    AssistantEvidenceState as Evidence, AssistantResearchReport, AssistantRunChange as Change,
    AssistantRunGap as Gap, AssistantRunOutcome as Checked, AssistantRunRow as Row,
};
use serde_json::json;

use super::{
    CHANGED, Capability, Chat, Report, UNAVAILABLE,
    display::option,
    review::{Review, Scope},
};

/// One result with a source that still counts and no note yet.
fn saveable(row: &Row) -> bool {
    row.saved_note.is_none()
        && matches!(
            row.outcome,
            Checked::Measured {
                evidence: Evidence::Available,
                ..
            }
        )
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Quoted page text always starts with a mark, so that no line of it can look
/// like a field of the run.
fn quote(text: &str) -> String {
    text.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Chat {
    pub(super) fn runs_title(&self) -> &'static str {
        self.label("personal.runs_title", "Run history")
    }

    fn runs_unavailable(&self) -> &'static str {
        self.label(
            "personal.runs_unavailable",
            "The run history cannot be read here. Check the schedule ID. This device needs its notebook share and a right for reminders or research checks.",
        )
    }

    /// Without a review the current release is read first. A following page
    /// stays on the release and the schedule that its review names.
    pub(super) async fn runs_page(
        &mut self,
        schedule: String,
        after: Option<WorkId>,
        review: Option<String>,
    ) -> Result<Report, String> {
        let context = self.full_context()?;
        let sharing = match review {
            Some(review) => {
                self.runs_verify(&context, &review, Scope::ScheduleRuns(&schedule))?
            }
            None if after.is_some() => return Err(CHANGED.into()),
            None => {
                self.runs_visit(None, Action::Page { offset: 0 })
                    .await?
                    .0
                    .sharing_revision
            }
        };
        let action = Action::Runs { schedule, after };
        let (reply, review) = self.runs_visit(Some(sharing), action).await?;
        self.runs_report(&reply, review, &context)
    }

    pub(super) async fn runs_save(
        &mut self,
        schedule: String,
        run: WorkId,
        review: String,
    ) -> Result<Report, String> {
        let context = self.full_context()?;
        let scope = Scope::RunSave(&schedule, run.as_str());
        let sharing = self.runs_verify(&context, &review, scope)?;
        let action = Action::SaveResult { schedule, run };
        let (reply, review) = self.runs_visit(Some(sharing), action).await?;
        self.runs_report(&reply, review, &context)
    }

    /// The automation sharing revision of a valid review. The view ends with
    /// it.
    fn runs_verify(
        &mut self,
        context: &str,
        value: &str,
        scope: Scope<'_>,
    ) -> Result<NonZeroU64, String> {
        let (sharing, until) = Review::verify(
            value,
            context,
            scope,
            self.permissions.as_ref().ok_or(UNAVAILABLE)?.checked_at,
            self.permission_start.ok_or(CHANGED)?,
        )?;
        self.valid_until = Some(self.valid_until.map_or(until, |other| other.min(until)));
        Ok(sharing)
    }

    /// `runs_verify` already bound `valid_until` to the review in use.
    async fn runs_visit(
        &mut self,
        sharing: Option<NonZeroU64>,
        action: Action,
    ) -> Result<(Reply, Review), String> {
        let presentation = self.require(Capability::ReadConversation)?;
        let grant = self
            .permissions
            .as_ref()
            .ok_or(UNAVAILABLE)?
            .grant_revision;
        let request = AssistantAutomationRequest {
            instance: presentation.instance.clone(),
            definition: presentation.definition.clone(),
            config_revision: presentation.config_revision,
            grant_revision: grant,
            sharing_revision: sharing,
            action,
        };
        let failure = if request.action.writes() {
            self.label(
                "personal.notes_lost",
                "Change unconfirmed. Reopen the notebook and check the same ID before retrying.",
            )
        } else {
            self.runs_unavailable()
        };
        // Nothing is sent for an ID that the wire does not admit.
        request.validate().map_err(|_| self.runs_unavailable())?;
        let deadline = self.valid_until.ok_or(CHANGED)?;
        self.verify().await?;
        self.require_grant(grant)?;
        let start = Instant::now();
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call = self.client.automation_if_current(
            &self.selection,
            grant,
            sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = tokio::time::timeout_at(deadline.into(), call)
            .await
            .map_err(|_| failure)?
            .map_err(|_| failure)?;
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(grant).map_err(|_| failure)?;
        if Instant::now() >= deadline {
            return Err(failure.into());
        }
        reply.validate_for(&request).map_err(|_| failure)?;
        let review = Review::at(reply.sharing_revision, reply.checked_at, reply.expires_at)
            .map_err(|_| failure)?;
        let expiry = review.deadline(start).map_err(|_| failure)?;
        self.valid_until = Some(deadline.min(expiry));
        Ok((reply, review))
    }

    fn run_change(&self, change: Change) -> &'static str {
        match change {
            Change::Baseline => self.label(
                "personal.run_baseline",
                "First reading, nothing to compare",
            ),
            Change::NoMatch => self.label("personal.run_no_match", "Search text not found"),
            Change::Unchanged => self.label("personal.run_unchanged", "Unchanged"),
            Change::Appeared => self.label("personal.run_appeared", "Search text appeared"),
            Change::Removed => {
                self.label("personal.run_removed", "Search text no longer found")
            }
            Change::Changed => self.label("personal.run_changed", "Matching text changed"),
        }
    }

    fn run_gap(&self, gap: Gap) -> &'static str {
        match gap {
            Gap::Refused => self.label("personal.run_gap_refused", "Request refused"),
            Gap::Redirect => {
                self.label("personal.run_gap_redirect", "The page redirects elsewhere")
            }
            Gap::Gone => self.label("personal.run_gap_gone", "Page no longer exists"),
            Gap::Unreachable => self.label("personal.run_gap_unreachable", "Page not reachable"),
            Gap::Timeout => self.label("personal.run_gap_timeout", "No answer in time"),
            Gap::Unsupported => {
                self.label("personal.run_gap_unsupported", "Content not supported")
            }
            Gap::TooLarge => self.label("personal.run_gap_too_large", "Page too large"),
            Gap::Stale => self.label("personal.run_gap_stale", "No longer current"),
            Gap::Untrusted => {
                self.label("personal.run_gap_untrusted", "Page content not trusted")
            }
            Gap::Interrupted => self.label("personal.run_gap_interrupted", "Run interrupted"),
            Gap::BudgetExhausted => {
                self.label("personal.run_gap_budget", "Request limit used up")
            }
            Gap::PendingDomain => {
                self.label("personal.run_gap_domain", "Domain not approved yet")
            }
        }
    }

    fn run_evidence(&self, evidence: Evidence) -> &'static str {
        match evidence {
            Evidence::Available => self.label("personal.run_available", "Source available"),
            Evidence::Withdrawn => self.label("personal.run_withdrawn", "Source withdrawn"),
            Evidence::Expired => self.label("personal.run_expired", "Source expired"),
        }
    }

    /// What was not checked never carries a word about a change.
    fn run_text(&self, row: &Row) -> String {
        let mut lines = vec![format!("{} · {}", row.completed_at, row.work)];
        if row.due_at != row.completed_at {
            lines.push(format!(
                "{}: {}",
                self.label("personal.run_due", "Due"),
                row.due_at
            ));
        }
        let observed = |at: &jiff::Timestamp| {
            format!("{}: {at}", self.label("personal.run_observed", "Read"))
        };
        match &row.outcome {
            Checked::Delivered {} => lines.push(
                self.label("personal.run_delivered", "Reminder delivered")
                    .to_owned(),
            ),
            Checked::Measured {
                url,
                observed_at,
                change,
                compared_with,
                digest,
                evidence,
                excerpt,
            } => {
                lines.push(self.run_change(*change).to_owned());
                lines.push(url.clone());
                lines.push(observed(observed_at));
                lines.push(format!(
                    "{}: {}",
                    self.label("personal.run_compared", "Compared with"),
                    compared_with.as_ref().map_or_else(
                        || self.label("personal.run_no_earlier", "no earlier run"),
                        |run| run.as_str()
                    )
                ));
                lines.push(format!(
                    "{}: {digest}",
                    self.label("personal.run_digest", "Fingerprint")
                ));
                lines.push(self.run_evidence(*evidence).to_owned());
                match excerpt {
                    Some(text) => lines.push(format!(
                        "{}:\n{}",
                        self.label(
                            "personal.run_excerpt",
                            "Quoted from the page, unverified content"
                        ),
                        quote(text)
                    )),
                    None => lines.push(
                        self.label("personal.run_no_excerpt", "No excerpt")
                            .to_owned(),
                    ),
                }
            }
            Checked::Checked {
                observed_at,
                change,
            } => {
                lines.push(self.run_change(*change).to_owned());
                lines.push(observed(observed_at));
            }
            Checked::Unavailable { gap } => lines.push(self.translated(
                "personal.run_unchecked",
                "Not checked: {reason}",
                &[("reason", self.run_gap(*gap))],
            )),
        }
        if let Some(report) = &row.report {
            self.run_report(report, &mut lines);
        }
        if let Some(note) = &row.saved_note {
            lines.push(format!(
                "{}: {note}",
                self.label("personal.run_note", "Saved as note")
            ));
        }
        lines.join("\n")
    }

    fn run_report(&self, report: &AssistantResearchReport, lines: &mut Vec<String>) {
        lines.push(
            if report.partial {
                self.label("personal.run_partial", "Report, incomplete")
            } else {
                self.label("personal.run_report", "Report")
            }
            .to_owned(),
        );
        lines.extend(report.findings.iter().map(|found| quote(&found.text)));
        lines.extend(report.gaps.iter().map(|gap| {
            self.translated(
                "personal.run_unchecked",
                "Not checked: {reason}",
                &[("reason", self.run_gap(*gap))],
            )
        }));
        if let Some(step) = &report.next_step {
            lines.push(format!(
                "{}:\n{}",
                self.label("personal.run_next_step", "Suggested next step"),
                quote(step)
            ));
        }
    }

    fn runs_note(&self, note: &str) -> OptionRow {
        option(
            &format!("{} · {note}", self.label("personal.notes_open", "Open note")),
            Command::Notebook(NotebookCommand::Get {
                id: note.to_owned(),
                review: None,
            }),
        )
    }

    fn runs_report(
        &self,
        reply: &Reply,
        review: Review,
        context: &str,
    ) -> Result<Report, String> {
        let mut report = self.report(
            self.runs_title(),
            json!({
                "sharing_revision": reply.sharing_revision,
                "checked_at": reply.checked_at,
                "expires_at": reply.expires_at,
                "access": reply.access,
                "result": reply.result,
            }),
        )?;
        match &reply.result {
            Outcome::Runs {
                schedule,
                rows,
                next,
            } => {
                report.view.rows.push(schedule.clone());
                if rows.is_empty() {
                    report.view.rows.push(
                        self.label("personal.runs_empty", "No completed run recorded")
                            .to_owned(),
                    );
                }
                let mut saves = serde_json::Map::new();
                for row in rows {
                    report.view.rows.push(self.run_text(row));
                    if let Some(note) = &row.saved_note {
                        report.view.options.push(self.runs_note(note));
                    }
                    let Checked::Measured { url, .. } = &row.outcome else {
                        continue;
                    };
                    if !reply.access.save_results || !saveable(row) {
                        continue;
                    }
                    let run = row.work.as_str();
                    let token = review.token(context, Scope::RunSave(schedule, run))?;
                    saves.insert(run.to_owned(), json!(token));
                    report.cli_notes.push(format!(
                        "save-run --schedule {} --run {} --review {token}",
                        quoted(schedule),
                        quoted(run)
                    ));
                    let time = row.completed_at.to_string();
                    report.view.options.push(OptionRow {
                        label: format!(
                            "{} · {time}",
                            self.label("personal.run_save", "Save result as note")
                        ),
                        command: Command::Notebook(NotebookCommand::SaveRun {
                            schedule: schedule.clone(),
                            run: row.work.clone(),
                            review: token,
                        }),
                        confirmation: Some(self.translated(
                            "personal.run_save_confirm",
                            "Save this result as a note? Schedule {schedule}, run of {time}, {url}",
                            &[("schedule", schedule), ("time", &time), ("url", url)],
                        )),
                    });
                }
                if !saves.is_empty() {
                    report.json["data"]["save_reviews"] = json!(saves);
                }
                if let Some(next) = next {
                    let follow = review.token(context, Scope::ScheduleRuns(schedule))?;
                    report.json["data"]["page_review"] = json!(follow);
                    report.cli_notes.push(format!(
                        "runs --schedule {} --after {} --review {follow}",
                        quoted(schedule),
                        quoted(next.as_str())
                    ));
                    report.view.options.push(option(
                        self.label("personal.notes_next", "Next page"),
                        Command::Notebook(NotebookCommand::Runs {
                            schedule: schedule.clone(),
                            after: Some(next.clone()),
                            review: Some(follow),
                        }),
                    ));
                }
            }
            Outcome::Saved {
                note,
                revision,
                replay,
                ..
            } => {
                let label = if *replay {
                    self.label("personal.run_replayed", "Result was already saved")
                } else {
                    self.label("personal.notes_saved", "Note saved")
                };
                report
                    .view
                    .rows
                    .push(format!("{label} · {note} · v{revision}"));
                report.view.options.push(self.runs_note(note));
            }
            Outcome::Conflict { id, .. } | Outcome::Protected { id } => {
                report.view.rows.push(id.clone());
                report.view.rows.push(
                    self.label(
                        "personal.run_refused",
                        "Nothing was saved. The run or its release has changed. Read the run history again.",
                    )
                    .to_owned(),
                );
            }
            Outcome::Schedules { .. } | Outcome::Review { .. } | Outcome::Applied { .. } => {
                return Err(CHANGED.into());
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::ContentDigest;
    use jiff::Timestamp;

    fn row(outcome: Checked) -> Result<Row, Box<dyn std::error::Error>> {
        Ok(Row {
            work: WorkId::try_from_str("work:1")?,
            due_at: Timestamp::UNIX_EPOCH,
            completed_at: Timestamp::UNIX_EPOCH,
            outcome,
            report: None,
            saved_note: None,
        })
    }

    fn measured(evidence: Evidence) -> Checked {
        Checked::Measured {
            url: "https://example.org/news".into(),
            observed_at: Timestamp::UNIX_EPOCH,
            change: Change::Baseline,
            compared_with: None,
            digest: ContentDigest::of(b"page"),
            evidence,
            excerpt: None,
        }
    }

    #[test]
    fn only_an_available_result_without_a_note_can_be_saved()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut available = row(measured(Evidence::Available))?;
        assert!(saveable(&available));
        available.saved_note = Some("run-1".into());
        assert!(!saveable(&available));
        for outcome in [
            measured(Evidence::Withdrawn),
            measured(Evidence::Expired),
            Checked::Delivered {},
            Checked::Unavailable { gap: Gap::Timeout },
            Checked::Checked {
                observed_at: Timestamp::UNIX_EPOCH,
                change: Change::Unchanged,
            },
        ] {
            assert!(!saveable(&row(outcome)?));
        }
        Ok(())
    }

    #[test]
    fn page_text_stays_marked_on_every_line() {
        assert_eq!(quote("one\nUnchanged"), "> one\n> Unchanged");
        assert_eq!(quoted("a'b"), r"'a'\''b'");
    }
}
