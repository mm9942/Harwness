//! A schedule editor and a contact restriction each require their own
//! negotiated owner grant. These are unrelated to the notebook's read lease.
//! Creating, editing and resuming use the newer automation call. Every such
//! change is confirmed on the device, with all parts it names.
use super::*;
use harw_protocol::uia::{
    AssistantAutomationAccess, AssistantAutomationAction as Automate,
    AssistantAutomationChange as Altered, AssistantAutomationEdit, AssistantAutomationKind as Sort,
    AssistantAutomationReply, AssistantAutomationResult as Automated, AssistantAutomationRow,
    AssistantAutomationSource, AssistantAutomationStatus as State,
    AssistantAutomationTiming as Timing, AssistantRecurrenceEnd, AssistantRecurrenceRule,
    AssistantWeekday,
};
use harw_tui::hosted::personal::TimingEditor;
#[cfg(test)]
mod tests;

/// Independent rights and the end of the grant behind the shown page.
pub(super) struct Automation {
    expires_at: Timestamp,
    access: AssistantAutomationAccess,
}

pub(super) struct Outreach {
    revision: u64,
    enabled: bool,
    watching: bool,
    can_watch: bool,
    paused_until: Option<Timestamp>,
}

pub(super) enum Confirmation {
    Protected,
    Conflict,
    Review {
        review: String,
        review_until: Timestamp,
        message: Option<String>,
        /// Next runs and network use of an automation change.
        details: Option<Value>,
    },
}

/// Whether the change delivers the text of the note opened in this visit.
/// Every other message belongs to the stored source of the schedule.
pub(super) fn quotes_note(change: &Change) -> bool {
    matches!(
        change,
        Change::Remind { .. }
            | Change::CreateReminder { .. }
            | Change::EditAutomation { note: true, .. }
    )
}

pub(super) fn confirmation(answer: Answer, visit: &Visit, quoted: bool) -> Result<Confirmation> {
    let opened = |text: &str| -> Result<bool> {
        let note = visit.reminder.as_ref().ok_or(Failure::Review)?;
        Ok(note.until > Instant::now() && blake3::hash(text.as_bytes()) == note.digest)
    };
    use Confirmation::{Conflict, Protected, Review};
    Ok(match answer {
        Answer::Plan(reply) => match reply.result {
            Goals::Review {
                review,
                review_until,
            } => Review {
                review,
                review_until,
                message: None,
                details: None,
            },
            Goals::Conflict => Conflict,
            Goals::Protected => Protected,
            _ => return Err(Failure::Review),
        },
        Answer::Reach(reply) => match reply.result {
            Options::Review {
                review,
                review_until,
            } => Review {
                review,
                review_until,
                message: None,
                details: None,
            },
            Options::Conflict => Conflict,
            Options::Protected => Protected,
            _ => return Err(Failure::Review),
        },
        Answer::Schedule(reply) => match reply.result {
            ScheduleResult::Review {
                review,
                review_until,
                message,
            } => {
                if let Some(text) = &message
                    && !opened(text)?
                {
                    return Ok(Conflict);
                }
                Review {
                    review,
                    review_until,
                    message,
                    details: None,
                }
            }
            ScheduleResult::Conflict => Conflict,
            ScheduleResult::Protected => Protected,
            _ => return Err(Failure::Review),
        },
        Answer::Automation(reply) => match reply.result {
            Automated::Review {
                review,
                review_until,
                next,
                message,
                research,
            } => {
                if let Some(text) = &message
                    && quoted
                    && !opened(text)?
                {
                    return Ok(Conflict);
                }
                Review {
                    review,
                    review_until,
                    message,
                    details: Some(json!({
                        "next":next.iter().map(Timestamp::to_string).collect::<Vec<_>>(),
                        "research":research,
                    })),
                }
            }
            Automated::Conflict { .. } => Conflict,
            Automated::Protected { .. } => Protected,
            _ => return Err(Failure::Review),
        },
        _ => return Err(Failure::Review),
    })
}

fn utc(value: &str) -> Result<Timestamp> {
    if !value.ends_with('Z') || value.len() > 32 {
        return Err(Failure::Invalid);
    }
    value.parse().map_err(|_| Failure::Invalid)
}

pub(super) fn row(entry: &Row) -> Result<Value> {
    let mut value = serde_json::to_value(entry).map_err(|_| Failure::Invalid)?;
    value["revision"] = json!(entry.revision.to_string());
    Ok(value)
}

pub(super) fn automation_row(entry: &AssistantAutomationRow) -> Result<Value> {
    let mut value = serde_json::to_value(entry).map_err(|_| Failure::Invalid)?;
    value["revision"] = json!(entry.revision.to_string());
    if let Some(source) = &entry.source {
        value["source"]["revision"] = json!(source.revision.to_string());
    }
    Ok(value)
}

pub(super) fn automation_outcome(reply: AssistantAutomationReply) -> Result<Value> {
    match reply.result {
        Automated::Applied { row, .. } => Ok(json!({
            "status":"applied","revision":row.revision.to_string(),
            "automation":automation_row(&row)?,
        })),
        Automated::Conflict { .. } => Ok(json!({"status":"conflict"})),
        Automated::Protected { .. } => Ok(json!({"status":"protected"})),
        _ => Err(Failure::Unknown),
    }
}

fn weekday(day: AssistantWeekday) -> &'static str {
    match day {
        AssistantWeekday::Monday => "Montag",
        AssistantWeekday::Tuesday => "Dienstag",
        AssistantWeekday::Wednesday => "Mittwoch",
        AssistantWeekday::Thursday => "Donnerstag",
        AssistantWeekday::Friday => "Freitag",
        AssistantWeekday::Saturday => "Samstag",
        AssistantWeekday::Sunday => "Sonntag",
    }
}

/// Complete timing for the device. A new end also replaces the last date of
/// a calendar rule, which only the host can compute.
fn spoken(timing: &Timing, end: Option<Timestamp>) -> String {
    let text = match timing {
        Timing::Once {
            due_at, time_zone, ..
        } => format!("einmal um {due_at} ({time_zone})"),
        Timing::Interval {
            first_due,
            time_zone,
            seconds,
            max_runs,
            ..
        } => format!(
            "alle {seconds} Sekunden ab {first_due} ({time_zone}), insgesamt höchstens {max_runs} Läufe"
        ),
        Timing::Calendar { recurrence, .. } => {
            let rule = match &recurrence.rule {
                AssistantRecurrenceRule::Daily {} => "täglich".to_owned(),
                AssistantRecurrenceRule::Weekdays { days } => format!(
                    "jeden {}",
                    days.iter()
                        .map(|day| weekday(*day))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                AssistantRecurrenceRule::MonthDay { day } => format!("monatlich am {day}. Tag"),
            };
            let mut text = format!(
                "{rule} um {:02}:{:02} ({})",
                recurrence.wall_minute / 60,
                recurrence.wall_minute % 60,
                recurrence.time_zone
            );
            match recurrence.end {
                AssistantRecurrenceEnd::Count { runs } => {
                    text.push_str(&format!(", insgesamt {runs} Läufe"));
                }
                AssistantRecurrenceEnd::Until { date } if end.is_none() => {
                    text.push_str(&format!(", letzter Tag {date}"));
                }
                AssistantRecurrenceEnd::Until { .. } => {}
            }
            if recurrence.jitter_seconds > 0 {
                text.push_str(&format!(
                    ", bis zu {} Sekunden später",
                    recurrence.jitter_seconds
                ));
            }
            text
        }
    };
    format!("{text}, gültig bis {}", end.unwrap_or(timing.expires_at()))
}

/// Unattended network use of one schedule after the change.
fn network(url: &str, term: &str, timing: &Timing, end: Option<Timestamp>) -> String {
    format!("GET {url} · Suchbegriff {term} · {}", spoken(timing, end))
}

impl Visit {
    pub(super) fn automations(&mut self, reply: AssistantAutomationReply) -> Result<Value> {
        let Automated::Schedules { rows, next_offset } = reply.result else {
            return Err(Failure::Changed);
        };
        // `access` names the memory rights in every other browser page.
        let rights = json!(reply.access);
        self.automation = Some(Automation {
            expires_at: reply.expires_at,
            access: reply.access,
        });
        let mut projection = Vec::with_capacity(rows.len());
        for entry in rows {
            let mut item = automation_row(&entry)?;
            item["handle"] = json!(self.index(Target::Automation(entry))?);
            projection.push(item);
        }
        let more = self.next_page(next_offset.map(Read::Automation))?;
        let note = self
            .reminder
            .as_ref()
            .map(|note| json!({"id":note.id,"revision":note.revision.to_string()}));
        Ok(
            json!({"status":"automation","rows":projection,"more":more,"note":note,"rights":rights,
            "checked_at":reply.checked_at.to_string(),"expires_at":reply.expires_at.to_string()}),
        )
    }

    pub(super) fn automation_action(
        &self,
        change: &Change,
        grant: &AssistantPermissionsReply,
        approval: Option<(String, Timestamp)>,
    ) -> Result<(Call, Option<String>)> {
        let (change, summary) = self.automated(change, Timestamp::now())?;
        let request = harw_protocol::uia::AssistantAutomationRequest {
            instance: grant.instance.clone(),
            definition: grant.definition.clone(),
            config_revision: grant.config_revision,
            grant_revision: self.grant,
            sharing_revision: self.share,
            action: match approval {
                Some((review, review_until)) => Automate::Apply {
                    change,
                    review,
                    review_until,
                },
                None => Automate::Preview { change },
            },
        };
        request.validate().map_err(|_| Failure::Invalid)?;
        Ok((Call::Automation(request.action), Some(summary)))
    }

    /// The note is the one opened in this visit. The browser never names it.
    fn opened_note(&self) -> Result<AssistantAutomationSource> {
        self.reminder
            .as_ref()
            .filter(|note| note.until > Instant::now())
            .map(|note| AssistantAutomationSource {
                note: note.id.clone(),
                revision: note.revision,
            })
            .ok_or(Failure::Review)
    }

    fn shown_automation(&self, handle: &str) -> Result<&AssistantAutomationRow> {
        match self.target(handle)? {
            Target::Automation(row) => Ok(row),
            _ => Err(Failure::Review),
        }
    }

    pub(super) fn automated(&self, change: &Change, now: Timestamp) -> Result<(Altered, String)> {
        let page = self.automation.as_ref().ok_or(Failure::Review)?;
        let ending = |end: Timestamp| {
            if end > now && end <= page.expires_at {
                Ok(end)
            } else {
                Err(Failure::Review)
            }
        };
        let decoded = |timing: &Value| -> Result<Timing> {
            let timing =
                serde_json::from_value::<Timing>(timing.clone()).map_err(|_| Failure::Invalid)?;
            ending(timing.expires_at())?;
            Ok(timing)
        };
        let fresh = |id: &str| {
            !self
                .handles
                .iter()
                .any(|(_, target)| matches!(target, Target::Automation(row) if row.id == id))
        };
        match change {
            Change::CreateReminder { id, timing } if page.access.reminders && fresh(id) => {
                let source = self.opened_note()?;
                let timing = decoded(timing)?;
                let summary = format!(
                    "Erinnerung {id} aus {} Revision {} im Chat · {}",
                    source.note,
                    source.revision,
                    spoken(&timing, None)
                );
                Ok((
                    Altered::CreateReminder {
                        id: id.clone(),
                        source,
                        timing,
                    },
                    summary,
                ))
            }
            Change::CreateResearch {
                id,
                url,
                term,
                timing,
                notify_changes,
            } if page.access.research && fresh(id) => {
                let source = self.opened_note()?;
                let timing = decoded(timing)?;
                let summary = format!(
                    "Unbeaufsichtigte Prüfung {id} aus {} Revision {} · {} · Hinweis bei Änderung {}",
                    source.note,
                    source.revision,
                    network(url, term, &timing, None),
                    if *notify_changes { "an" } else { "aus" }
                );
                Ok((
                    Altered::CreateResearch {
                        id: id.clone(),
                        source,
                        url: url.clone(),
                        term: term.clone(),
                        timing,
                        notify_changes: *notify_changes,
                    },
                    summary,
                ))
            }
            Change::EditAutomation {
                handle,
                timing,
                note,
                url,
                term,
                notify_changes,
            } => {
                let row = self.shown_automation(handle)?;
                let research = row.kind == Sort::Research;
                if !row.can_edit
                    || !row.status.active()
                    || row.timing.expires_at() <= now
                    || !self.manages(row)
                    || !research && (url.is_some() || term.is_some() || notify_changes.is_some())
                {
                    return Err(Failure::Review);
                }
                let edit = AssistantAutomationEdit {
                    timing: timing.as_ref().map(decoded).transpose()?,
                    source: note.then(|| self.opened_note()).transpose()?,
                    url: url.clone(),
                    term: term.clone(),
                    notify_changes: *notify_changes,
                };
                let mut summary = format!("Zeitplan {} Revision {} ändern", row.id, row.revision);
                if let Some(source) = &edit.source {
                    summary.push_str(&format!(
                        " · neue Quelle {} Revision {}",
                        source.note, source.revision
                    ));
                }
                if edit.url.is_some() {
                    summary.push_str(" · neue Seite");
                }
                if edit.term.is_some() {
                    summary.push_str(" · neuer Suchbegriff");
                }
                if edit.timing.is_some() {
                    summary.push_str(" · neuer Zeitplan");
                }
                if let Some(notify) = edit.notify_changes {
                    summary.push_str(if notify {
                        " · Hinweis bei Änderung an"
                    } else {
                        " · Hinweis bei Änderung aus"
                    });
                }
                let timing = edit.timing.as_ref().unwrap_or(&row.timing);
                summary.push_str(" · ");
                summary.push_str(&if research {
                    network(
                        edit.url
                            .as_deref()
                            .or(row.url.as_deref())
                            .ok_or(Failure::Review)?,
                        edit.term
                            .as_deref()
                            .or(row.term.as_deref())
                            .ok_or(Failure::Review)?,
                        timing,
                        None,
                    )
                } else {
                    spoken(timing, None)
                });
                Ok((
                    Altered::Edit {
                        id: row.id.clone(),
                        expected: row.revision,
                        edit,
                    },
                    summary,
                ))
            }
            Change::ResumeAutomation { handle, expires_at } => {
                let row = self.shown_automation(handle)?;
                let expired = row.status == State::Expired || row.timing.expires_at() <= now;
                if !row.can_resume || !self.manages(row) || expired && expires_at.is_none() {
                    return Err(Failure::Review);
                }
                let end = expires_at
                    .as_deref()
                    .map(|end| ending(utc(end)?))
                    .transpose()?;
                let timing = if row.kind == Sort::Research {
                    network(
                        row.url.as_deref().ok_or(Failure::Review)?,
                        row.term.as_deref().ok_or(Failure::Review)?,
                        &row.timing,
                        end,
                    )
                } else {
                    spoken(&row.timing, end)
                };
                Ok((
                    Altered::Resume {
                        id: row.id.clone(),
                        expected: row.revision,
                        expires_at: end,
                    },
                    format!(
                        "Zeitplan {} Revision {} fortsetzen · {timing}",
                        row.id, row.revision
                    ),
                ))
            }
            Change::DecideWebsite {
                handle,
                host,
                allow,
            } => {
                let row = self.shown_automation(handle)?;
                // A requested run keeps the schedule busy until this answer.
                if !self.manages(row) || !row.pending_domains.contains(host) {
                    return Err(Failure::Review);
                }
                Ok((
                    Altered::DecideDomain {
                        id: row.id.clone(),
                        expected: row.revision,
                        host: host.clone(),
                        allow: *allow,
                    },
                    format!(
                        "Website {host} für die Recherche {} Revision {} {}",
                        row.id,
                        row.revision,
                        if *allow { "erlauben" } else { "verweigern" }
                    ),
                ))
            }
            Change::RunAutomation { handle } => {
                let row = self.shown_automation(handle)?;
                if !TimingEditor::can_run_now(row, &page.access) || row.timing.expires_at() <= now {
                    return Err(Failure::Review);
                }
                let timing = if row.kind == Sort::Research {
                    network(
                        row.url.as_deref().ok_or(Failure::Review)?,
                        row.term.as_deref().ok_or(Failure::Review)?,
                        &row.timing,
                        None,
                    )
                } else {
                    spoken(&row.timing, None)
                };
                Ok((
                    TimingEditor::run_now(row),
                    format!(
                        "Zeitplan {} Revision {} jetzt einmal zusätzlich ausführen · zählt zu den genehmigten Läufen, der reguläre Termin bleibt · {timing}",
                        row.id, row.revision
                    ),
                ))
            }
            _ => Err(Failure::Review),
        }
    }

    /// Neither right covers the other kind.
    fn manages(&self, row: &AssistantAutomationRow) -> bool {
        self.automation.as_ref().is_some_and(|page| {
            if matches!(row.kind, Sort::Research | Sort::Survey) {
                page.access.research
            } else {
                page.access.reminders
            }
        })
    }

    pub(super) fn schedules(&mut self, reply: ScheduleReply) -> Result<Value> {
        let ScheduleResult::View {
            rows,
            busy,
            next_offset,
        } = reply.result
        else {
            return Err(Failure::Changed);
        };
        self.schedule_expiry = Some(reply.expires_at);
        let mut projection = Vec::with_capacity(rows.len());
        for entry in rows {
            let mut item = row(&entry)?;
            let busy = busy.contains(&entry.id);
            item["busy"] = json!(busy);
            item["handle"] = json!(self.index(Target::Schedule { row: entry, busy })?);
            projection.push(item);
        }
        let more = self.next_page(next_offset.map(Read::Scheduling))?;
        let note = self
            .reminder
            .as_ref()
            .map(|note| json!({"id":note.id,"revision":note.revision.to_string()}));
        Ok(
            json!({"status":"scheduling","rows":projection,"more":more,"note":note,
            "checked_at":reply.checked_at.to_string(),"expires_at":reply.expires_at.to_string()}),
        )
    }

    pub(super) fn restrictions(&mut self, reply: Reached) -> Result<Value> {
        let Options::View {
            enabled,
            watching,
            can_watch,
            paused_until,
            contacts,
        } = reply.result
        else {
            return Err(Failure::Changed);
        };
        self.outreach = Some(Outreach {
            revision: reply.policy_revision,
            enabled,
            watching,
            can_watch,
            paused_until,
        });
        let mut rows = Vec::with_capacity(contacts.len());
        for contact in contacts {
            let mut item = json!({"from_minute":contact.from_minute,"until_minute":contact.until_minute,
                "time_zone":contact.time_zone,"expires_at":contact.expires_at.to_string()});
            item["handle"] = json!(self.index(Target::Contact(contact))?);
            rows.push(item);
        }
        Ok(
            json!({"status":"outreach","revision":reply.policy_revision.to_string(),
            "enabled":enabled,"watching":watching,"can_watch":can_watch,
            "paused_until":paused_until.map(|time|time.to_string()),
            "checked_at":reply.checked_at.to_string(),"contacts":rows}),
        )
    }

    pub(super) fn schedule_action(
        &self,
        change: &Change,
        grant: &AssistantPermissionsReply,
        approval: Option<(String, Timestamp)>,
    ) -> Result<(Call, Option<String>)> {
        let now = Timestamp::now();
        let change = self.control(change, now)?;
        let summary = match &change {
            Control::Remind {
                id,
                note,
                note_revision,
                due_at,
                time_zone,
                expires_at,
            } => Some(format!(
                "Erinnerung {id} aus {note} Revision {note_revision} im Chat um {due_at} ({time_zone}), gültig bis {expires_at}"
            )),
            Control::Pause { id, expected } => {
                Some(format!("Zeitplan {id} Revision {expected} pausieren"))
            }
            Control::Cancel { id, expected } => {
                Some(format!("Zeitplan {id} Revision {expected} abbrechen"))
            }
            Control::Snooze { .. } => None,
        };
        let request = harw_protocol::uia::AssistantSchedulingRequest {
            instance: grant.instance.clone(),
            definition: grant.definition.clone(),
            config_revision: grant.config_revision,
            grant_revision: self.grant,
            sharing_revision: self.share,
            action: match approval {
                Some((review, review_until)) => Schedule::Apply {
                    change,
                    review,
                    review_until,
                },
                None => Schedule::Preview { change },
            },
        };
        request.validate().map_err(|_| Failure::Invalid)?;
        Ok((Call::Schedule(request.action), summary))
    }

    pub(super) fn control(&self, change: &Change, now: Timestamp) -> Result<Control> {
        let expiry = self.schedule_expiry.ok_or(Failure::Review)?;
        match change {
            Change::Remind {
                id,
                due_at,
                time_zone,
                expires_at,
            } => {
                let note = self.reminder.as_ref().ok_or(Failure::Review)?;
                let due_at = utc(due_at)?;
                let expires_at = utc(expires_at)?;
                if note.until <= Instant::now() || due_at <= now || due_at >= expires_at
                    || expires_at > expiry || expires_at.duration_since(now) > jiff::SignedDuration::from_hours(366*24)
                    || self.handles.iter().any(|(_,target)| matches!(target, Target::Schedule { row, .. } if &row.id == id)) {
                    return Err(Failure::Review);
                }
                Ok(Control::Remind {
                    id: id.clone(),
                    note: note.id.clone(),
                    note_revision: note.revision,
                    due_at,
                    time_zone: time_zone.clone(),
                    expires_at,
                })
            }
            Change::PauseSchedule { handle }
            | Change::CancelSchedule { handle }
            | Change::Snooze { handle, .. } => {
                let Target::Schedule { row, busy: false } = self.target(handle)? else {
                    return Err(Failure::Review);
                };
                if row.expires_at <= now {
                    return Err(Failure::Review);
                }
                let id = row.id.clone();
                let expected = row.revision;
                match change {
                    Change::PauseSchedule { .. } if row.status == Status::Scheduled => {
                        Ok(Control::Pause { id, expected })
                    }
                    Change::CancelSchedule { .. }
                        if matches!(row.status, Status::Scheduled | Status::Paused) =>
                    {
                        Ok(Control::Cancel { id, expected })
                    }
                    Change::Snooze { due_at, .. }
                        if row.kind == Kind::Reminder && row.status == Status::Scheduled =>
                    {
                        let due_at = utc(due_at)?;
                        if due_at <= now
                            || due_at >= row.expires_at
                            || row.next_due.is_none_or(|old| due_at <= old)
                        {
                            return Err(Failure::Review);
                        }
                        Ok(Control::Snooze {
                            id,
                            expected,
                            due_at,
                        })
                    }
                    _ => Err(Failure::Review),
                }
            }
            _ => Err(Failure::Review),
        }
    }

    pub(super) fn outreach_action(
        &self,
        change: &Change,
        grant: &AssistantPermissionsReply,
        approval: Option<(String, Timestamp)>,
    ) -> Result<(Call, Option<String>)> {
        let (expected, change) = self.restrict(change, Timestamp::now())?;
        let summary = match &change {
            Restrict::Watch { enabled: true } => Some(format!(
                "Vordergrundhinweise für dieses Gerät aktivieren · Revision {expected}"
            )),
            Restrict::Withdraw { id } => {
                let contact = self
                    .handles
                    .iter()
                    .find_map(|(_, item)| match item {
                        Target::Contact(row) if &row.id == id => Some(row),
                        _ => None,
                    })
                    .ok_or(Failure::Review)?;
                Some(format!(
                    "Kontakt bis {} ({}) zurückziehen · Revision {expected}",
                    contact.expires_at, contact.time_zone
                ))
            }
            Restrict::Stop => Some(format!(
                "Weitere Gesprächsanstöße beenden · Revision {expected}"
            )),
            _ => None,
        };
        let request = harw_protocol::uia::AssistantOutreachRequest {
            instance: grant.instance.clone(),
            definition: grant.definition.clone(),
            config_revision: grant.config_revision,
            grant_revision: self.grant,
            sharing_revision: self.share,
            action: match approval {
                Some((review, review_until)) => Reach::Apply {
                    expected,
                    change,
                    review,
                    review_until,
                },
                None => Reach::Preview { expected, change },
            },
        };
        request.validate().map_err(|_| Failure::Invalid)?;
        Ok((Call::Reach(request.action), summary))
    }

    pub(super) fn restrict(&self, change: &Change, now: Timestamp) -> Result<(u64, Restrict)> {
        let policy = self.outreach.as_ref().ok_or(Failure::Review)?;
        let restricted = match change {
            Change::WatchInbox { enabled } if policy.can_watch && policy.watching != *enabled => {
                Restrict::Watch { enabled: *enabled }
            }
            Change::PauseOutreach { until } if policy.enabled => {
                let until = utc(until)?;
                if until <= now
                    || policy.paused_until.is_some_and(|prior| until <= prior)
                    || until.duration_since(now)
                        > jiff::SignedDuration::from_hours(
                            harw_protocol::uia::ASSISTANT_OUTREACH_PAUSE_HOURS,
                        )
                {
                    return Err(Failure::Review);
                }
                Restrict::Pause { until }
            }
            Change::StopOutreach {} if policy.enabled => Restrict::Stop,
            Change::QuietHours { handle, .. } | Change::WithdrawContact { handle }
                if policy.enabled =>
            {
                let Target::Contact(target) = self.target(handle)? else {
                    return Err(Failure::Review);
                };
                if target.expires_at <= now {
                    return Err(Failure::Review);
                }
                let id = target.id.clone();
                match change {
                    Change::QuietHours {
                        from_minute,
                        until_minute,
                        ..
                    } if target.extends_quiet_hours(*from_minute, *until_minute) => {
                        Restrict::QuietHours {
                            id,
                            from_minute: *from_minute,
                            until_minute: *until_minute,
                        }
                    }
                    Change::WithdrawContact { .. } => Restrict::Withdraw { id },
                    _ => return Err(Failure::Review),
                }
            }
            _ => return Err(Failure::Review),
        };
        Ok((policy.revision, restricted))
    }
}

#[cfg(test)]
mod automation_tests {
    use super::*;

    fn at(second: i64) -> Result<Timestamp> {
        Timestamp::new(second, 0).map_err(|_| Failure::Invalid)
    }

    fn visit(reminders: bool, research: bool) -> Result<Visit> {
        let mut visit = Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET);
        visit.automation = Some(Automation {
            expires_at: at(100_000)?,
            access: AssistantAutomationAccess {
                reminders,
                research,
                save_results: false,
            },
        });
        Ok(visit)
    }

    fn open(visit: &mut Visit) {
        visit.reminder = Some(notebook::ReminderNote {
            id: "opened".into(),
            revision: 83,
            digest: blake3::hash(b"message"),
            until: Instant::now() + BUDGET,
        });
    }

    fn once() -> Result<Timing> {
        Ok(Timing::Once {
            due_at: at(5_000)?,
            time_zone: "UTC".into(),
            expires_at: at(9_000)?,
        })
    }

    fn row(kind: Sort) -> Result<AssistantAutomationRow> {
        let research = kind == Sort::Research;
        Ok(AssistantAutomationRow {
            id: "one".into(),
            revision: u64::MAX - 4,
            kind,
            status: State::Scheduled,
            timing: if research {
                Timing::Interval {
                    first_due: at(5_000)?,
                    time_zone: "UTC".into(),
                    seconds: 600,
                    max_runs: 5,
                    expires_at: at(9_000)?,
                }
            } else {
                once()?
            },
            next_due: Some(at(5_000)?),
            runs: 0,
            last_run_at: None,
            last_change: None,
            skipped: None,
            source: Some(AssistantAutomationSource {
                note: "note".into(),
                revision: u64::MAX,
            }),
            url: research.then(|| "https://example.org/".into()),
            term: research.then(|| "strike".into()),
            notify_changes: research.then_some(true),
            busy: false,
            can_edit: true,
            can_resume: false,
            pending_domains: Vec::new(),
        })
    }

    fn edit(handle: &str) -> Change {
        Change::EditAutomation {
            handle: handle.into(),
            timing: None,
            note: false,
            url: None,
            term: None,
            notify_changes: Some(false),
        }
    }

    #[test]
    fn revisions_never_reach_the_browser_as_numbers() -> Result<()> {
        let value = automation_row(&row(Sort::Reminder)?)?;
        assert_eq!(value["revision"], json!((u64::MAX - 4).to_string()));
        assert_eq!(value["source"]["revision"], json!(u64::MAX.to_string()));
        Ok(())
    }

    #[test]
    fn a_new_schedule_needs_its_own_right_and_the_opened_note() -> Result<()> {
        let now = at(60)?;
        let timing = serde_json::to_value(once()?).map_err(|_| Failure::Invalid)?;
        let reminder = Change::CreateReminder {
            id: "new".into(),
            timing: timing.clone(),
        };
        let mut allowed = visit(true, false)?;
        assert!(allowed.automated(&reminder, now).is_err());
        open(&mut allowed);
        let (change, summary) = allowed.automated(&reminder, now)?;
        assert!(matches!(
            change,
            Altered::CreateReminder { source, .. } if source.note == "opened" && source.revision == 83
        ));
        assert!(summary.contains("new") && summary.contains("opened"));
        assert!(allowed.automated(&reminder, at(9_000)?).is_err());
        let research = Change::CreateResearch {
            id: "new".into(),
            url: "https://example.org/".into(),
            term: "strike".into(),
            timing,
            notify_changes: true,
        };
        assert!(allowed.automated(&research, now).is_err());
        let mut other = visit(false, true)?;
        open(&mut other);
        assert!(other.automated(&reminder, now).is_err());
        let (_, summary) = other.automated(&research, now)?;
        assert!(summary.contains("GET https://example.org/"));
        Ok(())
    }

    #[test]
    fn an_edit_uses_only_a_shown_schedule_of_the_permitted_kind() -> Result<()> {
        let now = at(60)?;
        let mut visit = visit(false, true)?;
        let research = visit.index(Target::Automation(row(Sort::Research)?))?;
        let reminder = visit.index(Target::Automation(row(Sort::Reminder)?))?;
        let locked = visit.index(Target::Automation(AssistantAutomationRow {
            can_edit: false,
            ..row(Sort::Research)?
        }))?;
        let (change, summary) = visit.automated(&edit(&research), now)?;
        assert!(matches!(
            change,
            Altered::Edit { expected, .. } if expected == u64::MAX - 4
        ));
        // The unchanged page is still shown on the device.
        assert!(summary.contains("GET https://example.org/") && summary.contains("600"));
        for handle in [reminder.as_str(), locked.as_str(), "other"] {
            assert!(visit.automated(&edit(handle), now).is_err());
        }
        assert!(visit.automated(&edit(&research), at(9_000)?).is_err());
        Ok(())
    }

    #[test]
    fn an_expired_schedule_resumes_only_with_an_end_inside_the_grant() -> Result<()> {
        let now = at(20_000)?;
        let mut visit = visit(true, false)?;
        let handle = visit.index(Target::Automation(AssistantAutomationRow {
            status: State::Expired,
            next_due: None,
            can_edit: false,
            can_resume: true,
            ..row(Sort::Reminder)?
        }))?;
        let resume = |end: Option<i64>| -> Result<(Altered, String)> {
            let change = Change::ResumeAutomation {
                handle: handle.clone(),
                expires_at: end
                    .map(|end| at(end).map(|end| end.to_string()))
                    .transpose()?,
            };
            visit.automated(&change, now)
        };
        assert!(resume(None).is_err());
        assert!(resume(Some(20_000)).is_err());
        assert!(resume(Some(100_001)).is_err());
        assert!(resume(Some(90_000)).is_ok());
        Ok(())
    }

    #[test]
    fn an_extra_run_names_only_the_shown_revision_of_a_free_repeating_schedule() -> Result<()> {
        let now = at(60)?;
        let mut visit = visit(false, true)?;
        let run = |visit: &Visit, handle: &str, now| {
            let change = Change::RunAutomation {
                handle: handle.into(),
            };
            assert!(!quotes_note(&change));
            visit.automated(&change, now)
        };
        let free = visit.index(Target::Automation(row(Sort::Research)?))?;
        let (change, summary) = run(&visit, &free, now)?;
        assert!(matches!(
            change,
            Altered::RunNow { id, expected, request }
                if id == "one" && expected == u64::MAX - 4
                    && request == TimingEditor::run_request("one", u64::MAX - 4)
        ));
        assert!(summary.contains("GET https://example.org/") && summary.contains("zusätzlich"));
        assert!(run(&visit, &free, at(9_000)?).is_err());
        for refused in [
            AssistantAutomationRow {
                busy: true,
                can_edit: false,
                ..row(Sort::Research)?
            },
            AssistantAutomationRow {
                status: State::Paused,
                ..row(Sort::Research)?
            },
            AssistantAutomationRow {
                timing: once()?,
                ..row(Sort::Research)?
            },
            // The right for page checks does not cover a reminder.
            AssistantAutomationRow {
                timing: row(Sort::Research)?.timing,
                ..row(Sort::Reminder)?
            },
        ] {
            let handle = visit.index(Target::Automation(refused))?;
            assert!(run(&visit, &handle, now).is_err());
        }
        assert!(run(&visit, "other", now).is_err());
        Ok(())
    }

    #[test]
    fn a_waiting_run_still_takes_the_decision_about_its_website() -> Result<()> {
        let mut visit = visit(false, true)?;
        let handle = visit.index(Target::Automation(AssistantAutomationRow {
            kind: Sort::Survey,
            url: None,
            term: None,
            notify_changes: None,
            busy: true,
            can_edit: false,
            pending_domains: vec!["example.org".into()],
            ..row(Sort::Research)?
        }))?;
        let decide = |host: &str| Change::DecideWebsite {
            handle: handle.clone(),
            host: host.into(),
            allow: true,
        };
        assert!(matches!(
            visit.automated(&decide("example.org"), at(60)?)?.0,
            Altered::DecideDomain { host, allow: true, .. } if host == "example.org"
        ));
        assert!(visit.automated(&decide("example.net"), at(60)?).is_err());
        Ok(())
    }

    #[test]
    fn only_the_opened_note_is_compared_with_the_message() -> Result<()> {
        assert!(!quotes_note(&edit("one")));
        assert!(quotes_note(&Change::EditAutomation {
            handle: "one".into(),
            timing: None,
            note: true,
            url: None,
            term: None,
            notify_changes: None,
        }));
        assert!(!quotes_note(&Change::ResumeAutomation {
            handle: "one".into(),
            expires_at: None,
        }));
        Ok(())
    }
}
