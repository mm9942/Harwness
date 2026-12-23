//! Showing schedules is a distinct, read-only workbench call. Every edit
//! here requires separate scheduling authority and a fresh server review.
//! Creating, editing and resuming use the newer automation call. Its two
//! rights are independent, and a page check always shows its network use.
use super::timing::{Check, timestamp};
use super::*;
use clap::{Args, Subcommand};
use harwness_sdk::{
    AssistantAutomationAction as Automate, AssistantAutomationChange as AutomationChange,
    AssistantAutomationEdit, AssistantAutomationKind as AutomationKind, AssistantAutomationReply,
    AssistantAutomationRequest, AssistantAutomationResult as Automated, AssistantAutomationRow,
    AssistantAutomationSource, AssistantAutomationStatus as AutomationStatus,
    AssistantAutomationTiming as Timing, AssistantRecurrenceEnd, AssistantRecurrenceRule,
    AssistantResearchEgress, AssistantResearchMethod, AssistantScheduleKind as Kind,
    AssistantScheduleStatus as Status, AssistantSchedulingReply as Reply,
    AssistantSchedulingRequest, AssistantSchedulingResult as Outcome, RemoteCallErrorKind,
    SdkError,
};

fn scope(action: &Schedule) -> Scope<'_> {
    match action {
        Schedule::Inspect { .. } => Scope::Scheduling,
        Schedule::Preview { change } => match change {
            DateChange::Remind { .. } => Scope::ScheduleCreate,
            DateChange::Pause { id, expected }
            | DateChange::Cancel { id, expected }
            | DateChange::Snooze { id, expected, .. } => Scope::ScheduleTarget(id, *expected),
        },
        Schedule::Apply { review, .. } => Scope::ScheduleApply(review),
    }
}

fn upcoming(row: &harwness_sdk::AssistantScheduleRow, busy: &[String], now: Timestamp) -> bool {
    row.expires_at > now
        && !busy.contains(&row.id)
        && matches!(row.status, Status::Scheduled | Status::Paused)
}

impl Chat {
    pub(in super::super) async fn scheduling(
        &mut self,
        action: Schedule,
        token: Option<&str>,
        source: Option<ReminderSource>,
    ) -> Result<Report, String> {
        let mut access = self.review_authority(token, scope(&action))?;
        if let Some(note) = &source {
            if !matches!(action, Schedule::Inspect { offset: 0 }) || token.is_some() {
                return Err(CHANGED.into());
            }
            let owner =
                self.review_authority(Some(&note.review), Scope::Note(&note.note, note.revision))?;
            access.deadline = access.deadline.min(owner.deadline);
        }
        let selected = self.selected()?;
        let request = AssistantSchedulingRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let failure = self.review_failure(request.action.writes());
        let call = self.client.scheduling_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < access.deadline,
        );
        let (reply, start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        reply.validate_for(&request).map_err(|_| failure)?;
        let expires = match reply.result {
            Outcome::Review { review_until, .. } => review_until.min(reply.expires_at),
            _ => reply.expires_at,
        };
        let review = self
            .reviewed_until(reply.sharing_revision, start, reply.checked_at, expires)
            .map_err(|_| failure)?;
        self.scheduling_report(&request.action, &reply, &access.context, review, source)
    }

    fn scheduling_report(
        &self,
        action: &Schedule,
        reply: &Reply,
        context: &str,
        review: Review,
        source: Option<ReminderSource>,
    ) -> Result<Report, String> {
        let mut report=self.report(self.label("personal.schedule_manage","Manage schedules"),json!({
            "result":reply.result,"grant_revision":reply.grant_revision,"sharing_revision":reply.sharing_revision,
            "checked_at":reply.checked_at,"expires_at":reply.expires_at,"writable":reply.writable,
        }))?;
        let pause = self.label("personal.schedule_pause", "Pause");
        let cancel = self.label("personal.schedule_cancel", "Cancel schedule");
        let snooze = self.label("personal.schedule_snooze", "Postpone");
        let remind = self.label("personal.schedule_new", "Remind me about this note");
        match &reply.result {
            Outcome::View {
                rows,
                busy,
                next_offset,
            } => {
                let mut refs = vec![];
                offer(
                    &mut report,
                    self.label("personal.automation_manage", "Reminders and page checks"),
                    Command::Automation {
                        action: Automate::Page { offset: 0 },
                        review: None,
                        source: source.clone(),
                    },
                    None,
                );
                if reply.writable {
                    let token = review.token(context, Scope::ScheduleCreate)?;
                    report.json["data"]["create_review"] = json!(token);
                    report.cli_notes.push(format!(
                        "remind --note ID --note-revision N --review {token}"
                    ));
                    if let Some(note) = source {
                        let label = format!("{remind} · {} · v{}", note.note, note.revision);
                        report.view.rows.push(label.clone());
                        offer(
                            &mut report,
                            label,
                            edit(OwnerEditor::Timing(TimingEditor::Reminder {
                                note: note.note,
                                revision: note.revision,
                                review: token,
                            })),
                            None,
                        );
                    } else {
                        offer(
                            &mut report,
                            self.label("personal.notebook", "Notebook"),
                            Command::Notebook(
                                harw_tui::hosted::personal::NotebookCommand::first_page(),
                            ),
                            None,
                        );
                    }
                }
                if rows.is_empty() {
                    report.view.rows.push(
                        self.label("personal.notes_empty", "No matching items")
                            .into(),
                    );
                }
                for row in rows {
                    let id = &row.id;
                    let expected = row.revision;
                    report.view.rows.push(self.schedule_row(row));
                    if busy.contains(id) {
                        report.view.rows.push(
                            self.label(
                                "personal.schedule_busy",
                                "In progress · Changes unavailable",
                            )
                            .into(),
                        );
                        continue;
                    }
                    if !reply.writable || !upcoming(row, busy, reply.checked_at) {
                        continue;
                    }
                    let token = review.token(context, Scope::ScheduleTarget(id, expected))?;
                    let can_pause = row.status == Status::Scheduled;
                    let can_snooze = can_pause
                        && row.kind == Kind::Reminder
                        && row.next_due.is_some_and(|due| due < row.expires_at);
                    refs.push(json!({"id":id,"revision":expected,"review":token,"can_pause":can_pause,"can_snooze":can_snooze,"can_cancel":true}));
                    report
                        .cli_notes
                        .push(format!("--id {id} --revision {expected} --review {token}"));
                    let preview = |change| Command::Scheduling {
                        action: Schedule::Preview { change },
                        review: Some(token.clone()),
                        source: None,
                    };
                    if can_pause {
                        offer(
                            &mut report,
                            format!("{pause} · {id}"),
                            preview(DateChange::Pause {
                                id: id.clone(),
                                expected,
                            }),
                            None,
                        );
                    }
                    offer(
                        &mut report,
                        format!("{cancel} · {id}"),
                        preview(DateChange::Cancel {
                            id: id.clone(),
                            expected,
                        }),
                        None,
                    );
                    if can_snooze {
                        offer(
                            &mut report,
                            format!("{snooze} · {id}"),
                            edit(OwnerEditor::Timing(TimingEditor::Snooze {
                                id: id.clone(),
                                expected,
                                review: token,
                            })),
                            None,
                        );
                    }
                }
                report.json["data"]["targets"] = json!(refs);
                if let Some(offset) = next_offset {
                    let token = review.token(context, Scope::Scheduling)?;
                    report.json["data"]["next_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {token}"));
                    offer(
                        &mut report,
                        self.label("personal.notes_next", "Next page"),
                        Command::Scheduling {
                            action: Schedule::Inspect { offset: *offset },
                            review: Some(token),
                            source: None,
                        },
                        None,
                    );
                }
            }
            Outcome::Review {
                review: confirmation,
                review_until,
                message,
            } => {
                let Schedule::Preview { change } = action else {
                    return Err(CHANGED.into());
                };
                let token = review.token(context, Scope::ScheduleApply(confirmation))?;
                let summary = match change {
                    DateChange::Pause { id, expected } => format!("{pause} · {id} · v{expected}"),
                    DateChange::Cancel { id, expected } => format!("{cancel} · {id} · v{expected}"),
                    DateChange::Snooze {
                        id,
                        expected,
                        due_at,
                    } => format!("{snooze} · {id} · v{expected}\n{due_at}"),
                    DateChange::Remind {
                        id,
                        note,
                        note_revision,
                        due_at,
                        time_zone,
                        expires_at,
                    } => {
                        let body = message.as_deref().ok_or(CHANGED)?.replace('\t', "⇥");
                        let timing = self.translated(
                            "personal.job_limits",
                            "Due {due} · Expires {expiry}",
                            &[
                                ("due", &due_at.to_string()),
                                ("expiry", &expires_at.to_string()),
                            ],
                        );
                        format!(
                            "{remind} · {id}\n{note} · v{note_revision}\n{timing} · {time_zone}\n\n{body}"
                        )
                    }
                };
                report
                    .view
                    .rows
                    .extend([summary.clone(), review_until.to_string()]);
                report.json["data"]["apply_review"] = json!(token);
                report.json["data"]["change"] = json!(change);
                report.cli_notes.push(format!("Mit denselben Daten bestätigen · --review {token} --confirm {confirmation} --until {review_until}"));
                let apply = self.label("personal.review_apply", "Apply");
                offer(
                    &mut report,
                    apply,
                    Command::Scheduling {
                        action: Schedule::Apply {
                            change: change.clone(),
                            review: confirmation.clone(),
                            review_until: *review_until,
                        },
                        review: Some(token),
                        source: None,
                    },
                    Some(format!("{summary}\n\n{review_until} · {apply}?")),
                );
            }
            Outcome::Applied { row } => report.view.rows.extend([
                self.label("personal.review_done", "Change saved").into(),
                self.schedule_row(row),
            ]),
            Outcome::Protected => report.view.rows.push(
                self.label(
                    "personal.review_denied",
                    "Protected · Local owner review required",
                )
                .into(),
            ),
            Outcome::Conflict => report.view.rows.push(
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
        }
        Ok(report)
    }
}

/// Spread of a new page check with a calendar rule.
const RESEARCH_JITTER_SECS: u32 = 300;

#[derive(Debug, Args)]
pub(in super::super) struct Automation {
    #[command(subcommand)]
    action: AutomationCommand,
}

#[derive(Debug, Args)]
struct TimingArgs {
    /// IANA-Zeitzone, zum Beispiel Europe/Berlin.
    #[arg(long)]
    time_zone: String,
    /// Zum Beispiel "once DUE EXPIRES", "every:3600 FIRST x10 EXPIRES" oder "mon,fri 08:00 x10 EXPIRES".
    #[arg(long)]
    timing: String,
    /// Beginn einer Kalenderregel. Die Bestätigung benötigt den Wert der Vorschau.
    #[arg(long)]
    starts_at: Option<String>,
}

#[derive(Debug, Subcommand)]
enum AutomationCommand {
    /// Erinnerungen, Prüfungen und die beiden Rechte dieses Geräts anzeigen.
    Inspect {
        #[arg(long, default_value_t = 0)]
        offset: u16,
        #[arg(long)]
        review: Option<String>,
    },
    /// Einmalige oder wiederkehrende Erinnerung aus einer eigenen Notiz.
    Remind {
        #[arg(long)]
        id: String,
        #[arg(long)]
        note: String,
        #[arg(long)]
        note_revision: u64,
        #[command(flatten)]
        timing: TimingArgs,
        #[command(flatten)]
        check: Check,
    },
    /// Wiederkehrende Prüfung genau einer öffentlichen Seite.
    Research {
        #[arg(long)]
        id: String,
        #[arg(long)]
        note: String,
        #[arg(long)]
        note_revision: u64,
        #[arg(long)]
        url: String,
        /// Wird nur auf dem eigenen Koordinator verglichen.
        #[arg(long)]
        term: String,
        /// Bei einer Änderung benachrichtigen.
        #[arg(long)]
        notify_changes: bool,
        /// Größte Verzögerung einer Prüfung nach Kalenderregel.
        #[arg(long, default_value_t = RESEARCH_JITTER_SECS)]
        jitter_seconds: u32,
        #[command(flatten)]
        timing: TimingArgs,
        #[command(flatten)]
        check: Check,
    },
    /// Nur die angegebenen Teile eines aktiven Termins ändern.
    Edit {
        #[arg(long)]
        id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long, requires = "timing")]
        time_zone: Option<String>,
        /// Gleiche Form wie beim Anlegen.
        #[arg(long, requires = "time_zone")]
        timing: Option<String>,
        #[arg(long, requires = "timing")]
        starts_at: Option<String>,
        /// Größte Verzögerung einer Prüfung nach neuer Kalenderregel. Ohne Angabe keine.
        #[arg(long, requires = "timing")]
        jitter_seconds: Option<u32>,
        #[arg(long, requires = "note_revision")]
        note: Option<String>,
        #[arg(long, requires = "note")]
        note_revision: Option<u64>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        term: Option<String>,
        #[arg(long)]
        notify_changes: Option<bool>,
        #[command(flatten)]
        check: Check,
    },
    /// Eine Website erlauben oder verweigern, auf die eine Themenrecherche wartet.
    Website {
        #[arg(long)]
        id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        host: String,
        /// true erlaubt, false verweigert.
        #[arg(long, action = clap::ArgAction::Set)]
        allow: bool,
        #[command(flatten)]
        check: Check,
    },
    /// Pausierten oder abgelaufenen Termin fortsetzen.
    Resume {
        #[arg(long)]
        id: String,
        #[arg(long)]
        revision: u64,
        /// Neues Ende. Ein abgelaufener Termin benötigt es.
        #[arg(long)]
        expires_at: Option<String>,
        #[command(flatten)]
        check: Check,
    },
    /// Einen wiederkehrenden Termin jetzt einmal zusätzlich ausführen. Der Lauf zählt zu den genehmigten Läufen.
    ///
    /// Der reguläre Termin bleibt. Jede Wiederholung mit derselben Revision meint denselben Lauf.
    RunNow {
        #[arg(long)]
        id: String,
        #[arg(long)]
        revision: u64,
        #[command(flatten)]
        check: Check,
    },
}

impl TimingArgs {
    fn parse(self, research: bool, jitter: u32, confirming: bool) -> Result<Timing, String> {
        let mut words = self.timing.split_ascii_whitespace();
        let mut timing = TimingEditor::timing(&self.time_zone, &mut words, research, jitter)
            .filter(|_| words.next().is_none())
            .ok_or("Zeitplan in der beschriebenen Form angeben.")?;
        match (&mut timing, &self.starts_at) {
            (Timing::Calendar { starts_at, .. }, Some(start)) => *starts_at = timestamp(start)?,
            (Timing::Calendar { .. }, None) if confirming => {
                return Err("Für die Bestätigung --starts-at aus der Vorschau angeben.".into());
            }
            (_, Some(_)) => {
                return Err("--starts-at gehört nur zu einer Kalenderregel.".into());
            }
            _ => {}
        }
        Ok(timing)
    }
}

impl Automation {
    pub(in super::super) fn command(self) -> Result<(Automate, Option<String>), String> {
        use AutomationCommand as A;
        let page = |url: &str| {
            TimingEditor::page_url(url)
                .ok_or("Vollständige HTTPS-Adresse ohne Abfrage und Fragment angeben.")
        };
        let (change, token, approval) = match self.action {
            A::Inspect { offset, review } => return Ok((Automate::Page { offset }, review)),
            A::Remind {
                id,
                note,
                note_revision,
                timing,
                check,
            } => {
                let (token, approval) = check.approved()?;
                let change = AutomationChange::CreateReminder {
                    id,
                    source: AssistantAutomationSource {
                        note,
                        revision: note_revision,
                    },
                    timing: timing.parse(false, 0, approval.is_some())?,
                };
                (change, token, approval)
            }
            A::Research {
                id,
                note,
                note_revision,
                url,
                term,
                notify_changes,
                jitter_seconds,
                timing,
                check,
            } => {
                let (token, approval) = check.approved()?;
                let change = AutomationChange::CreateResearch {
                    id,
                    source: AssistantAutomationSource {
                        note,
                        revision: note_revision,
                    },
                    url: page(&url)?,
                    term,
                    timing: timing.parse(true, jitter_seconds, approval.is_some())?,
                    notify_changes,
                };
                (change, token, approval)
            }
            A::Edit {
                id,
                revision,
                time_zone,
                timing,
                starts_at,
                jitter_seconds,
                note,
                note_revision,
                url,
                term,
                notify_changes,
                check,
            } => {
                let (token, approval) = check.approved()?;
                let timing = match (time_zone, timing) {
                    (Some(time_zone), Some(timing)) => {
                        // The host refuses a form that the stored kind lacks.
                        let research = !timing.trim_start().starts_with("once");
                        Some(
                            TimingArgs {
                                time_zone,
                                timing,
                                starts_at,
                            }
                            .parse(
                                research,
                                jitter_seconds.unwrap_or(0),
                                approval.is_some(),
                            )?,
                        )
                    }
                    _ => None,
                };
                let change = AutomationChange::Edit {
                    id,
                    expected: revision,
                    edit: AssistantAutomationEdit {
                        timing,
                        source: note
                            .zip(note_revision)
                            .map(|(note, revision)| AssistantAutomationSource { note, revision }),
                        url: url.as_deref().map(page).transpose()?,
                        term,
                        notify_changes,
                    },
                };
                (change, token, approval)
            }
            A::Website {
                id,
                revision,
                host,
                allow,
                check,
            } => {
                let (token, approval) = check.approved()?;
                let change = AutomationChange::DecideDomain {
                    id,
                    expected: revision,
                    host,
                    allow,
                };
                (change, token, approval)
            }
            A::Resume {
                id,
                revision,
                expires_at,
                check,
            } => {
                let (token, approval) = check.approved()?;
                let change = AutomationChange::Resume {
                    id,
                    expected: revision,
                    expires_at: expires_at.as_deref().map(timestamp).transpose()?,
                };
                (change, token, approval)
            }
            A::RunNow {
                id,
                revision,
                check,
            } => {
                let (token, approval) = check.approved()?;
                let change = AutomationChange::RunNow {
                    request: TimingEditor::run_request(&id, revision),
                    id,
                    expected: revision,
                };
                (change, token, approval)
            }
        };
        let action = match approval {
            None => Automate::Preview { change },
            Some((review, review_until)) => Automate::Apply {
                change,
                review,
                review_until,
            },
        };
        Ok((action, Some(token)))
    }
}

/// Run history has no view here, so its actions have no scope.
fn automation_scope(action: &Automate) -> Result<Scope<'_>, String> {
    Ok(match action {
        Automate::Page { .. } => Scope::Scheduling,
        Automate::Preview { change } => match change {
            AutomationChange::CreateReminder { .. } | AutomationChange::CreateResearch { .. } => {
                Scope::ScheduleCreate
            }
            AutomationChange::Edit { id, expected, .. }
            | AutomationChange::Resume { id, expected, .. }
            | AutomationChange::DecideDomain { id, expected, .. }
            | AutomationChange::RunNow { id, expected, .. } => Scope::ScheduleTarget(id, *expected),
        },
        Automate::Apply { review, .. } => Scope::ScheduleApply(review),
        Automate::Runs { .. } | Automate::SaveResult { .. } => return Err(CHANGED.into()),
    })
}

fn requests_run(action: &Automate) -> bool {
    matches!(
        action,
        Automate::Preview {
            change: AutomationChange::RunNow { .. },
        } | Automate::Apply {
            change: AutomationChange::RunNow { .. },
            ..
        }
    )
}

fn change_timing(change: &AutomationChange) -> Option<&Timing> {
    match change {
        AutomationChange::CreateReminder { timing, .. }
        | AutomationChange::CreateResearch { timing, .. } => Some(timing),
        AutomationChange::Edit { edit, .. } => edit.timing.as_ref(),
        AutomationChange::Resume { .. }
        | AutomationChange::DecideDomain { .. }
        | AutomationChange::RunNow { .. } => None,
    }
}

fn time_zone(timing: &Timing) -> &str {
    match timing {
        Timing::Once { time_zone, .. } | Timing::Interval { time_zone, .. } => time_zone,
        Timing::Calendar { recurrence, .. } => &recurrence.time_zone,
    }
}

/// Local time of the schedule together with the unambiguous instant.
fn moment(at: Timestamp, zone: Option<&str>) -> String {
    zone.and_then(|name| Some((name, jiff::tz::TimeZone::get(name).ok()?)))
        .map_or_else(
            || at.to_string(),
            |(name, zone)| format!("{} {name} ({at})", zone.to_datetime(at)),
        )
}

impl Chat {
    pub(in super::super) async fn automation(
        &mut self,
        action: Automate,
        token: Option<&str>,
        source: Option<ReminderSource>,
    ) -> Result<Report, String> {
        let mut access = self.review_authority(token, automation_scope(&action)?)?;
        if let Some(note) = &source {
            if !matches!(action, Automate::Page { offset: 0 }) || token.is_some() {
                return Err(CHANGED.into());
            }
            let owner =
                self.review_authority(Some(&note.review), Scope::Note(&note.note, note.revision))?;
            access.deadline = access.deadline.min(owner.deadline);
        }
        let selected = self.selected()?;
        let request = AssistantAutomationRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: access.grant,
            sharing_revision: access.sharing,
            action,
        };
        request.validate().map_err(|_| self.invalid_review())?;
        let failure = self.review_failure(request.action.writes());
        let call = self.client.automation_if_current(
            &self.selection,
            access.grant,
            access.sharing,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < access.deadline,
        );
        // Only this preview shows that an older host lacks the function. Every
        // failed apply stays unconfirmed.
        let asks = matches!(
            request.action,
            Automate::Preview {
                change: AutomationChange::RunNow { .. },
            }
        );
        let call = async {
            match call.await {
                Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)) if asks => Ok(None),
                answer => answer.map(Some),
            }
        };
        let (reply, start) = self
            .review_reply(&access, request.action.writes(), call)
            .await?;
        let Some(reply) = reply else {
            return self.no_extra_run();
        };
        reply.validate_for(&request).map_err(|_| failure)?;
        let expires = match reply.result {
            Automated::Review { review_until, .. } => review_until.min(reply.expires_at),
            _ => reply.expires_at,
        };
        let review = self
            .reviewed_until(reply.sharing_revision, start, reply.checked_at, expires)
            .map_err(|_| failure)?;
        self.automation_report(&request.action, &reply, &access.context, review, source)
    }

    fn no_extra_run(&self) -> Result<Report, String> {
        let title = self.label("personal.automation_manage", "Reminders and page checks");
        let mut report = self.report(title, json!({"state":"not_offered"}))?;
        report.view.rows.push(
            self.label(
                "personal.change_unsupported",
                "This server does not offer this function yet. Nothing was changed.",
            )
            .into(),
        );
        offer(&mut report, title, Command::automation(), None);
        Ok(report)
    }

    fn run_now_label(&self) -> &'static str {
        self.label("personal.automation_run_now", "Run now")
    }

    fn automation_timing(&self, timing: &Timing) -> String {
        let zone = Some(time_zone(timing));
        let (text, expires_at) = match timing {
            Timing::Once {
                due_at, expires_at, ..
            } => (
                format!(
                    "{} · {}",
                    self.label("personal.automation_once", "Once"),
                    moment(*due_at, zone)
                ),
                expires_at,
            ),
            Timing::Interval {
                first_due,
                seconds,
                max_runs,
                expires_at,
                ..
            } => (
                format!(
                    "{} · {}",
                    self.translated(
                        "personal.automation_every",
                        "Every {seconds} seconds · At most {runs} runs",
                        &[
                            ("seconds", &seconds.to_string()),
                            ("runs", &max_runs.to_string()),
                        ],
                    ),
                    self.translated(
                        "personal.automation_from",
                        "From {start}",
                        &[("start", &moment(*first_due, zone))],
                    )
                ),
                expires_at,
            ),
            Timing::Calendar {
                recurrence,
                expires_at,
                ..
            } => {
                let rule = match &recurrence.rule {
                    AssistantRecurrenceRule::Daily {} => {
                        self.label("personal.automation_daily", "Daily").to_owned()
                    }
                    AssistantRecurrenceRule::Weekdays { days } => {
                        // The same names as in the input form.
                        let days = days
                            .iter()
                            .filter_map(|day| slug(day).ok()?.get(..3).map(str::to_owned))
                            .collect::<Vec<_>>()
                            .join(",");
                        self.translated(
                            "personal.automation_weekly",
                            "Weekly on {days}",
                            &[("days", &days)],
                        )
                    }
                    AssistantRecurrenceRule::MonthDay { day } => self.translated(
                        "personal.automation_monthly",
                        "Monthly on day {day}",
                        &[("day", &day.to_string())],
                    ),
                };
                let end = match &recurrence.end {
                    AssistantRecurrenceEnd::Until { date } => self.translated(
                        "personal.automation_until",
                        "Until {date}",
                        &[("date", &date.to_string())],
                    ),
                    AssistantRecurrenceEnd::Count { runs } => self.translated(
                        "personal.automation_count",
                        "{runs} runs in total",
                        &[("runs", &runs.to_string())],
                    ),
                };
                let mut text = format!(
                    "{rule} · {:02}:{:02} {} · {end}",
                    recurrence.wall_minute / 60,
                    recurrence.wall_minute % 60,
                    recurrence.time_zone,
                );
                if recurrence.jitter_seconds > 0 {
                    text.push_str(" · ");
                    text.push_str(&self.translated(
                        "personal.automation_delay",
                        "Up to {seconds} seconds later",
                        &[("seconds", &recurrence.jitter_seconds.to_string())],
                    ));
                }
                (text, expires_at)
            }
        };
        let end = self.translated(
            "personal.automation_ends",
            "Ends {end}",
            &[("end", &moment(*expires_at, zone))],
        );
        format!("{text}\n{end}")
    }

    fn automation_row(&self, row: &AssistantAutomationRow) -> String {
        use AutomationKind as K;
        use AutomationStatus as S;
        let kind = match row.kind {
            K::Reminder => self.label("personal.schedule_reminder", "Reminder"),
            K::Research => self.label("personal.schedule_research", "Research"),
            K::SetupHealth => self.label("personal.setup", "Setup"),
            K::PersonaAnniversary => {
                self.label("personal.schedule_anniversary", "Persona anniversary")
            }
            K::Briefing => self.label("personal.automation_briefing", "Briefing"),
            K::Reflect => self.label("personal.automation_reflect", "Reflection"),
            K::GoalRevisit => self.label("personal.automation_goal", "Goal review"),
            K::Survey => self.label("personal.automation_survey", "Topic research"),
        };
        let state = match row.status {
            S::Scheduled => self.label("personal.schedule_scheduled", "Scheduled"),
            S::Paused => self.label("personal.paused", "Paused"),
            S::Cancelled => self.label("personal.cancelled", "Cancelled"),
            S::Finished => self.label("personal.completed", "Completed"),
            S::Expired => self.label("personal.schedule_expired", "Expired"),
            S::SourceChanged => self.label("personal.schedule_changed", "Source changed"),
            S::SourceForgotten => self.label("personal.automation_forgotten", "Source deleted"),
            S::Revoked => self.label("personal.schedule_revoked", "Revoked"),
        };
        let zone = Some(time_zone(&row.timing));
        let time = |at: Option<Timestamp>| at.map_or_else(|| "—".to_owned(), |at| moment(at, zone));
        let mut text = format!(
            "{} · v{}  ·  {kind} · {state}\n{}\n{}\n{} {} · {}",
            row.id,
            row.revision,
            self.automation_timing(&row.timing),
            self.translated(
                "personal.automation_next",
                "Next: {time}",
                &[("time", &time(row.next_due))],
            ),
            self.label("personal.schedule_runs", "Runs"),
            row.runs,
            time(row.last_run_at),
        );
        if let (Some(url), Some(term)) = (&row.url, &row.term) {
            let change = match row.last_change {
                Some(true) => self.label("personal.yes", "Yes"),
                Some(false) => self.label("personal.no", "No"),
                None => self.label("personal.schedule_unavailable", "No comparable observation"),
            };
            text.push_str(&format!(
                "\n{url} · {term}\n{} · {change}",
                self.label("personal.schedule_delta", "Last observed change")
            ));
        }
        if row.status == S::Expired && row.can_resume {
            text.push('\n');
            text.push_str(self.label(
                "personal.automation_needs_end",
                "Ended. Continue only with a new end.",
            ));
        }
        if !row.pending_domains.is_empty() {
            text.push('\n');
            text.push_str(&self.translated(
                "personal.automation_domains_waiting",
                "Waiting for your decision: {hosts}",
                &[("hosts", &row.pending_domains.join(", "))],
            ));
        }
        if row.busy {
            text.push('\n');
            text.push_str(self.label(
                "personal.schedule_busy",
                "In progress · Changes unavailable",
            ));
        }
        text
    }

    /// The network use that this review approves.
    fn automation_egress(&self, egress: &AssistantResearchEgress, zone: Option<&str>) -> String {
        let method = match egress.method {
            AssistantResearchMethod::Get => "GET",
        };
        let mut text = format!("{method} {}", egress.url);
        if let Some(seconds) = egress.interval_seconds {
            text.push('\n');
            text.push_str(&self.translated(
                "personal.automation_interval",
                "Every {seconds} seconds",
                &[("seconds", &seconds.to_string())],
            ));
        }
        text.push('\n');
        text.push_str(&self.translated(
            "personal.automation_daily_use",
            "Up to {daily} requests per day · Shared daily limit {limit}",
            &[
                ("daily", &egress.daily_requests.to_string()),
                ("limit", &egress.daily_limit.to_string()),
            ],
        ));
        text.push('\n');
        text.push_str(&self.translated(
            "personal.automation_ends",
            "Ends {end}",
            &[("end", &moment(egress.ends_at, zone))],
        ));
        text
    }

    /// Every part that the change names, so that the confirmation shows it.
    fn domain_label(&self, allow: bool) -> &'static str {
        if allow {
            self.label(
                "personal.automation_domain_allow",
                "Allow this website for this research",
            )
        } else {
            self.label(
                "personal.automation_domain_refuse",
                "Refuse this website for this research",
            )
        }
    }

    fn automation_change(&self, change: &AutomationChange) -> String {
        let notify = |on: bool| {
            format!(
                "{} · {}",
                self.label("personal.automation_notify", "Notify about changes"),
                if on {
                    self.label("personal.yes", "Yes")
                } else {
                    self.label("personal.no", "No")
                }
            )
        };
        match change {
            AutomationChange::CreateReminder { id, source, timing } => format!(
                "{} · {id}\n{} · v{}\n{}",
                self.label("personal.automation_remind", "New reminder with timing"),
                source.note,
                source.revision,
                self.automation_timing(timing)
            ),
            AutomationChange::CreateResearch {
                id,
                source,
                url,
                term,
                timing,
                notify_changes,
            } => format!(
                "{} · {id}\n{} · v{}\n{url} · {term}\n{}\n{}",
                self.label("personal.automation_research", "New page check"),
                source.note,
                source.revision,
                self.automation_timing(timing),
                notify(*notify_changes)
            ),
            AutomationChange::Edit { id, expected, edit } => {
                let mut parts = vec![format!(
                    "{} · {id} · v{expected}",
                    self.label("personal.automation_edit", "Edit")
                )];
                parts.extend(
                    edit.timing
                        .as_ref()
                        .map(|timing| self.automation_timing(timing)),
                );
                parts.extend(
                    edit.source
                        .as_ref()
                        .map(|source| format!("{} · v{}", source.note, source.revision)),
                );
                parts.extend(edit.url.clone());
                parts.extend(edit.term.clone());
                parts.extend(edit.notify_changes.map(notify));
                parts.join("\n")
            }
            AutomationChange::Resume {
                id,
                expected,
                expires_at,
            } => {
                let mut text = format!(
                    "{} · {id} · v{expected}",
                    self.label("personal.automation_resume", "Resume")
                );
                if let Some(end) = expires_at {
                    text.push('\n');
                    text.push_str(&self.translated(
                        "personal.automation_ends",
                        "Ends {end}",
                        &[("end", &end.to_string())],
                    ));
                }
                text
            }
            AutomationChange::DecideDomain {
                id,
                expected,
                host,
                allow,
            } => format!("{} · {host}\n{id} · v{expected}", self.domain_label(*allow)),
            AutomationChange::RunNow { id, expected, .. } => format!(
                "{} · {id} · v{expected}\n{}",
                self.run_now_label(),
                self.label(
                    "personal.automation_run_now_note",
                    "One extra run. It counts towards the approved runs. The regular date stays.",
                )
            ),
        }
    }

    fn automation_report(
        &self,
        action: &Automate,
        reply: &AssistantAutomationReply,
        context: &str,
        review: Review,
        source: Option<ReminderSource>,
    ) -> Result<Report, String> {
        let mut report = self.report(
            self.label("personal.automation_manage", "Reminders and page checks"),
            json!({
                "result":reply.result,"grant_revision":reply.grant_revision,
                "sharing_revision":reply.sharing_revision,"access":reply.access,
                "checked_at":reply.checked_at,"expires_at":reply.expires_at,
            }),
        )?;
        match &reply.result {
            Automated::Schedules { rows, next_offset } => {
                if reply.access.reminders || reply.access.research {
                    let token = review.token(context, Scope::ScheduleCreate)?;
                    report.json["data"]["create_review"] = json!(token);
                    report.cli_notes.push(format!(
                        "remind|research --note ID --note-revision N --review {token}"
                    ));
                    if let Some(note) = &source {
                        let label =
                            |text: &str| format!("{text} · {} · v{}", note.note, note.revision);
                        if reply.access.reminders {
                            offer(
                                &mut report,
                                label(self.label(
                                    "personal.automation_remind",
                                    "New reminder with timing",
                                )),
                                edit(OwnerEditor::Timing(TimingEditor::AutomationReminder {
                                    note: note.note.clone(),
                                    revision: note.revision,
                                    review: token.clone(),
                                })),
                                None,
                            );
                        }
                        if reply.access.research {
                            offer(
                                &mut report,
                                label(self.label("personal.automation_research", "New page check")),
                                edit(OwnerEditor::Timing(TimingEditor::AutomationResearch {
                                    note: note.note.clone(),
                                    revision: note.revision,
                                    review: token,
                                })),
                                None,
                            );
                        }
                    } else {
                        offer(
                            &mut report,
                            self.label("personal.notebook", "Notebook"),
                            Command::Notebook(
                                harw_tui::hosted::personal::NotebookCommand::first_page(),
                            ),
                            None,
                        );
                    }
                }
                if rows.is_empty() {
                    report.view.rows.push(
                        self.label("personal.notes_empty", "No matching items")
                            .into(),
                    );
                }
                let mut refs = vec![];
                for row in rows {
                    report.view.rows.push(self.automation_row(row));
                    if row.runs > 0 {
                        offer(
                            &mut report,
                            format!(
                                "{} · {}",
                                self.label("personal.runs_open", "Run history"),
                                row.id
                            ),
                            Command::Notebook(harw_tui::hosted::personal::NotebookCommand::Runs {
                                schedule: row.id.clone(),
                                after: None,
                                review: None,
                            }),
                            None,
                        );
                    }
                    let run = TimingEditor::can_run_now(row, &reply.access);
                    if !run && !row.can_edit && !row.can_resume && row.pending_domains.is_empty() {
                        continue;
                    }
                    let (id, expected) = (&row.id, row.revision);
                    let token = review.token(context, Scope::ScheduleTarget(id, expected))?;
                    refs.push(json!({"id":id,"revision":expected,"review":token,"can_edit":row.can_edit,"can_resume":row.can_resume,"can_run_now":run}));
                    report
                        .cli_notes
                        .push(format!("--id {id} --revision {expected} --review {token}"));
                    if run {
                        report.cli_notes.push(format!(
                            "run-now --id {id} --revision {expected} --review {token}"
                        ));
                    }
                    self.automation_offers(&mut report, row, &token, source.as_ref(), run);
                }
                report.json["data"]["targets"] = json!(refs);
                if let Some(offset) = next_offset {
                    let token = review.token(context, Scope::Scheduling)?;
                    report.json["data"]["next_review"] = json!(token);
                    report
                        .cli_notes
                        .push(format!("--offset {offset} --review {token}"));
                    offer(
                        &mut report,
                        self.label("personal.notes_next", "Next page"),
                        Command::Automation {
                            action: Automate::Page { offset: *offset },
                            review: Some(token),
                            source: None,
                        },
                        None,
                    );
                }
            }
            Automated::Review {
                review: confirmation,
                review_until,
                next,
                message,
                research,
            } => {
                let Automate::Preview { change } = action else {
                    return Err(CHANGED.into());
                };
                let token = review.token(context, Scope::ScheduleApply(confirmation))?;
                let timing = change_timing(change);
                // An unchanged zone is not part of the answer. UTC stays exact.
                let zone = timing.map(time_zone);
                let mut parts = vec![self.automation_change(change)];
                parts.extend(next.iter().map(|at| {
                    self.translated(
                        "personal.automation_next",
                        "Next: {time}",
                        &[("time", &moment(*at, zone))],
                    )
                }));
                if let Some(body) = message {
                    parts.push(format!("\n{}", body.replace('\t', "⇥")));
                }
                if let Some(egress) = research {
                    parts.push(format!("\n{}", self.automation_egress(egress, zone)));
                }
                if matches!(change, AutomationChange::RunNow { .. })
                    && message.is_none()
                    && research.is_none()
                {
                    parts.push(
                        self.label(
                            "personal.automation_run_now_kept",
                            "Runs under the stored approval.",
                        )
                        .to_owned(),
                    );
                }
                let summary = parts.join("\n");
                report
                    .view
                    .rows
                    .extend([summary.clone(), review_until.to_string()]);
                report.json["data"]["apply_review"] = json!(token);
                report.json["data"]["change"] = json!(change);
                let start = match timing {
                    Some(Timing::Calendar { starts_at, .. }) => format!("--starts-at {starts_at} "),
                    _ => String::new(),
                };
                report.cli_notes.push(format!("Mit denselben Daten bestätigen · {start}--review {token} --confirm {confirmation} --until {review_until}"));
                let apply = self.label("personal.review_apply", "Apply");
                offer(
                    &mut report,
                    apply,
                    Command::Automation {
                        action: Automate::Apply {
                            change: change.clone(),
                            review: confirmation.clone(),
                            review_until: *review_until,
                        },
                        review: Some(token),
                        source: None,
                    },
                    Some(format!("{summary}\n\n{review_until} · {apply}?")),
                );
            }
            Automated::Applied { row, replay } => {
                let done = match (requests_run(action), *replay) {
                    (true, true) => self.label(
                        "personal.automation_run_now_replay",
                        "This run was already requested",
                    ),
                    (true, false) => {
                        self.label("personal.automation_run_now_done", "Run requested")
                    }
                    _ => self.label("personal.review_done", "Change saved"),
                };
                report
                    .view
                    .rows
                    .extend([done.into(), self.automation_row(row)]);
            }
            Automated::Protected { id } => {
                let refused = if requests_run(action) {
                    self.label(
                        "personal.automation_run_now_refused",
                        "Not possible now. The schedule must repeat, be active and idle, and have more than one approved run left. This device needs the right for it.",
                    )
                } else {
                    self.label(
                        "personal.review_denied",
                        "Protected · Local owner review required",
                    )
                };
                report.view.rows.push(format!("{id} · {refused}"));
            }
            Automated::Conflict {
                id,
                current_revision,
            } => {
                let current = current_revision
                    .map(|revision| format!(" · v{revision}"))
                    .unwrap_or_default();
                report.view.rows.push(format!(
                    "{id}{current} · {}",
                    self.label(
                        "personal.review_changed",
                        "Revision changed. Reopen the current view.",
                    )
                ));
            }
            Automated::Runs { .. } | Automated::Saved { .. } => return Err(CHANGED.into()),
        }
        Ok(report)
    }

    /// Only what the host currently allows for this row. An expired schedule
    /// has no plain resume, because it needs a new end first.
    fn automation_offers(
        &self,
        report: &mut Report,
        row: &AssistantAutomationRow,
        token: &str,
        source: Option<&ReminderSource>,
        run: bool,
    ) {
        let id = &row.id;
        let research = row.kind == AutomationKind::Research;
        if run {
            offer(
                report,
                format!("{} · {id}", self.run_now_label()),
                Command::Automation {
                    action: Automate::Preview {
                        change: TimingEditor::run_now(row),
                    },
                    review: Some(token.to_owned()),
                    source: None,
                },
                None,
            );
        }
        if row.can_edit {
            offer(
                report,
                format!("{} · {id}", self.label("personal.automation_edit", "Edit")),
                edit(OwnerEditor::Timing(TimingEditor::AutomationEdit {
                    id: id.clone(),
                    expected: row.revision,
                    research,
                    jitter: match &row.timing {
                        Timing::Calendar { recurrence, .. } => recurrence.jitter_seconds,
                        _ if research => RESEARCH_JITTER_SECS,
                        _ => 0,
                    },
                    source: source.map(|note| (note.note.clone(), note.revision)),
                    review: token.to_owned(),
                })),
                None,
            );
        }
        if row.can_resume && row.status == AutomationStatus::Paused {
            offer(
                report,
                format!(
                    "{} · {id}",
                    self.label("personal.automation_resume", "Resume")
                ),
                Command::Automation {
                    action: Automate::Preview {
                        change: AutomationChange::Resume {
                            id: id.clone(),
                            expected: row.revision,
                            expires_at: None,
                        },
                    },
                    review: Some(token.to_owned()),
                    source: None,
                },
                None,
            );
        }
        // Other kinds keep the end of their own local approval.
        if row.can_resume && (research || row.kind == AutomationKind::Reminder) {
            offer(
                report,
                format!(
                    "{} · {id}",
                    self.label("personal.automation_extend", "Resume with a new end")
                ),
                edit(OwnerEditor::Timing(TimingEditor::AutomationResume {
                    id: id.clone(),
                    expected: row.revision,
                    review: token.to_owned(),
                })),
                None,
            );
        }
        for host in &row.pending_domains {
            for allow in [true, false] {
                offer(
                    report,
                    format!("{} · {host}", self.domain_label(allow)),
                    Command::Automation {
                        action: Automate::Preview {
                            change: AutomationChange::DecideDomain {
                                id: id.clone(),
                                expected: row.revision,
                                host: host.clone(),
                                allow,
                            },
                        },
                        review: Some(token.to_owned()),
                        source: None,
                    },
                    None,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        automation: Automation,
    }

    fn command(line: &[&str]) -> Result<(Automate, Option<String>), String> {
        Line::try_parse_from([&["automation"][..], line].concat())
            .map_err(|error| error.to_string())?
            .automation
            .command()
    }

    #[test]
    fn a_requested_run_is_the_same_change_in_preview_and_confirmation() -> Result<(), String> {
        let line = ["run-now", "--id", "watch", "--revision", "3", "--review"];
        let approval = "ab".repeat(32);
        let (seen, token) = command(&[&line[..], &["1.2.3.proof"][..]].concat())?;
        assert_eq!(token.as_deref(), Some("1.2.3.proof"));
        let confirm = [
            "4.5.6.proof",
            "--confirm",
            approval.as_str(),
            "--until",
            "2198-01-01T00:00:00Z",
        ];
        let (applied, _) = command(&[&line[..], &confirm[..]].concat())?;
        let Automate::Preview { change } = &seen else {
            return Err("preview".into());
        };
        assert!(matches!(
            change,
            AutomationChange::RunNow { id, expected: 3, request }
                if id == "watch" && *request == TimingEditor::run_request("watch", 3)
        ));
        assert!(matches!(
            &applied,
            Automate::Apply { change: repeated, review, .. }
                if repeated == change && *review == approval
        ));
        assert!(requests_run(&seen) && requests_run(&applied));
        assert!(automation_scope(&seen).is_ok());
        Ok(())
    }
}
