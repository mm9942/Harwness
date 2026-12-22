//! Learning, retention and review of the private spaces of this device. The
//! host counts what a change would remove, and only the confirmation of
//! exactly that preview changes anything.

use super::*;
use harw_protocol::uia::{
    AssistantMemoryLearning as Learning, AssistantMemorySettingsAction as Settings,
    AssistantMemorySettingsResult as SettingsView, AssistantMemorySettingsRow as Row,
    AssistantMemorySpaceSettings as Rules,
};

/// Days that the owner can choose here, besides none. Any other number is
/// possible in the command line.
const DAYS: [u16; 3] = [30, 90, 365];
const MAX_OFFERS: usize = 48;

fn settings(action: Settings, token: &str) -> Command {
    Command::Memory {
        action: Fact::Settings { action },
        review: Some(token.to_owned()),
    }
}

/// The same terms for the command line.
fn flags(space: &str, revision: u64, rules: &Rules) -> String {
    let learning = match rules.learning {
        Learning::Off => "off",
        Learning::Manual => "manual",
        Learning::ApprovedAutomatic => "approved-automatic",
    };
    let days = |days: Option<u16>| days.map_or_else(|| "none".to_owned(), |days| days.to_string());
    format!(
        "--space {space} --revision {revision} --learning {learning} --retain-days {} --review-days {}",
        days(rules.retain_days),
        days(rules.review_days)
    )
}

/// Every single change that this view offers for one space. An end that comes
/// earlier needs the right to delete.
fn changes(current: Rules, may_forget: bool) -> Vec<Rules> {
    let learning =
        [Learning::Off, Learning::Manual, Learning::ApprovedAutomatic].map(|learning| Rules {
            learning,
            ..current
        });
    let ends = || [None].into_iter().chain(DAYS.into_iter().map(Some));
    learning
        .into_iter()
        .chain(ends().map(|retain_days| Rules {
            retain_days,
            ..current
        }))
        .chain(ends().map(|review_days| Rules {
            review_days,
            ..current
        }))
        .filter(|rules| *rules != current && (may_forget || !rules.shortens(&current)))
        .collect()
}

impl Chat {
    fn settings_title(&self) -> &'static str {
        self.label("uia_memory_settings.title", "Memory settings")
    }

    fn learning_name(&self, learning: Learning) -> &'static str {
        match learning {
            Learning::Off => self.label("uia_memory_settings.learning_off", "Learns nothing"),
            Learning::Manual => self.label(
                "uia_memory_settings.learning_manual",
                "Proposals wait for you",
            ),
            Learning::ApprovedAutomatic => self.label(
                "uia_memory_settings.learning_automatic",
                "Keeps proposals without asking",
            ),
        }
    }

    fn retention(&self, days: Option<u16>) -> String {
        match days {
            None => self
                .label("uia_memory_settings.kept", "Kept until deleted")
                .to_owned(),
            Some(days) => self.translated(
                "uia_memory_settings.retain",
                "Days until removal after the last change: {days}",
                &[("days", &days.to_string())],
            ),
        }
    }

    fn reminder(&self, days: Option<u16>) -> String {
        match days {
            None => self
                .label("uia_memory_settings.no_reminder", "No review reminder")
                .to_owned(),
            Some(days) => self.translated(
                "uia_memory_settings.reminder",
                "Days until a review reminder: {days}",
                &[("days", &days.to_string())],
            ),
        }
    }

    fn settings_line(&self, space: &str, rules: &Rules) -> String {
        format!(
            "{space} · {} · {} · {}",
            self.learning_name(rules.learning),
            self.retention(rules.retain_days),
            self.reminder(rules.review_days)
        )
    }

    /// Space and all three values of a change in plain words.
    pub(super) fn settings_change(&self, action: &Settings) -> Vec<String> {
        match action {
            Settings::Configure {
                space, settings, ..
            } => vec![self.settings_line(space, settings)],
            Settings::List | Settings::Preview { .. } => Vec::new(),
        }
    }

    pub(super) fn offer_settings(&self, report: &mut Report, token: &str) {
        report.json["data"]["settings_review"] = json!(token);
        report
            .cli_notes
            .push(format!("settings list --review {token}"));
        offer(
            report,
            self.settings_title(),
            settings(Settings::List, token),
            None,
        );
    }

    pub(super) fn settings_report(
        &self,
        reply: &Reply,
        context: &str,
        review: Review,
    ) -> Result<Report, String> {
        let token = review.token(context, Scope::Memory)?;
        let mut report = self.report(
            self.settings_title(),
            json!({
                "result":reply.result,"grant_revision":reply.grant_revision,
                "sharing_revision":reply.sharing_revision,"checked_at":reply.checked_at,
                "expires_at":reply.expires_at,"access":reply.access,"settings_review":token,
            }),
        )?;
        report.view.rows.push(format!(
            "v{} · {}",
            reply.sharing_revision, reply.expires_at
        ));
        let mut listed = false;
        match &reply.result {
            Outcome::Settings { result } => match result.as_ref() {
                SettingsView::List { rows } => {
                    listed = true;
                    self.settings_rows(&mut report, rows, reply.access.forget, &token);
                }
                SettingsView::Preview {
                    space,
                    settings: rules,
                    revision,
                    removes,
                    proof,
                } => {
                    let title = self.label("uia_memory_settings.apply", "Apply these settings");
                    let mut lines = vec![
                        self.settings_line(space, rules),
                        self.translated(
                            "uia_memory_settings.removes",
                            "Entries removed now: {count}",
                            &[("count", &removes.to_string())],
                        ),
                    ];
                    if *removes != 0 {
                        lines.push(
                            self.label(
                                "uia_memory_settings.removes_note",
                                "This includes everything derived from them, also in other memories.",
                            )
                            .to_owned(),
                        );
                    }
                    report.cli_notes.push(format!(
                        "settings apply {} --proof {proof} --review {token}",
                        flags(space, *revision, rules)
                    ));
                    let prompt = format!("{title}\n{}", lines.join("\n"));
                    report.view.rows.append(&mut lines);
                    let apply = Settings::Configure {
                        space: space.clone(),
                        expected: *revision,
                        settings: *rules,
                        proof: *proof,
                    };
                    offer(&mut report, title, settings(apply, &token), Some(prompt));
                }
            },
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
        if !listed {
            self.offer_settings(&mut report, &token);
        }
        offer(
            &mut report,
            self.label("personal.memories", "Memories"),
            Command::memory(),
            None,
        );
        Ok(report)
    }

    fn settings_rows(&self, report: &mut Report, rows: &[Row], may_forget: bool, token: &str) {
        if rows.is_empty() {
            report.view.rows.push(
                self.label("personal.review_empty", "No eligible entries")
                    .to_owned(),
            );
        }
        if !may_forget {
            report.view.rows.push(
                self.label(
                    "uia_memory_settings.needs_forget",
                    "Removing entries earlier also needs the right to delete.",
                )
                .to_owned(),
            );
        }
        let mut choices = Vec::new();
        for row in rows {
            let mut line = format!(
                "{} · v{}",
                self.settings_line(&row.space, &row.settings),
                row.revision
            );
            if row.shared {
                line = format!("{line} · {}", self.label("personal.fact_shared", "Shared"));
            }
            report.view.rows.push(line);
            if row.review_due != 0 {
                // Entries that this device may not read are only counted.
                let mut due = self.translated(
                    "uia_memory_settings.due",
                    "To review: {count}",
                    &[("count", &row.review_due.to_string())],
                );
                if !row.review.is_empty() {
                    due = format!("{due} · {}", row.review.join(", "));
                }
                report.view.rows.push(format!("{} · {due}", row.space));
            }
            for rules in changes(row.settings, may_forget) {
                let changed = if rules.learning != row.settings.learning {
                    self.learning_name(rules.learning).to_owned()
                } else if rules.retain_days != row.settings.retain_days {
                    self.retention(rules.retain_days)
                } else {
                    self.reminder(rules.review_days)
                };
                choices.push((
                    format!("{} · {changed}", row.space),
                    Settings::Preview {
                        space: row.space.clone(),
                        expected: row.revision,
                        settings: rules,
                    },
                ));
            }
        }
        let more = choices.len() > MAX_OFFERS;
        for (label, preview) in choices.into_iter().take(MAX_OFFERS) {
            offer(report, label, settings(preview, token), None);
        }
        if !rows.is_empty() {
            report.cli_notes.push(format!(
                "settings preview --space SPACE --revision REVISION --learning off|manual|approved-automatic --retain-days N|none --review-days N|none --review {token}"
            ));
        }
        if more {
            report.view.rows.push(
                self.label(
                    "uia_memory_settings.more",
                    "More settings are available in the command line.",
                )
                .to_owned(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_repeats_every_value() {
        let mut rules = Rules::default();
        assert_eq!(
            flags("house", 0, &rules),
            "--space house --revision 0 --learning off --retain-days none --review-days none"
        );
        rules = Rules {
            learning: Learning::ApprovedAutomatic,
            retain_days: Some(30),
            review_days: Some(7),
        };
        assert_eq!(
            flags("house", 3, &rules),
            "--space house --revision 3 --learning approved-automatic --retain-days 30 --review-days 7"
        );
    }

    #[test]
    fn an_earlier_end_is_offered_only_with_the_right_to_delete() {
        let current = Rules {
            retain_days: Some(90),
            ..Rules::default()
        };
        let retained = |may_forget| -> Vec<Option<u16>> {
            changes(current, may_forget)
                .into_iter()
                .map(|rules| rules.retain_days)
                .filter(|days| *days != current.retain_days)
                .collect()
        };
        assert_eq!(retained(true), [None, Some(30), Some(365)]);
        assert_eq!(retained(false), [None, Some(365)]);
        // Each offer changes one value and never repeats the present ones.
        assert!(changes(current, true).iter().all(|rules| *rules != current));
        assert_eq!(changes(current, true).len(), 8);
    }
}
