//! A schedule editor and a contact restriction each require their own
//! negotiated owner grant. These are unrelated to the notebook's read lease.
use super::*;
#[cfg(test)]
mod tests;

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
    },
}

pub(super) fn confirmation(answer: Answer, visit: &Visit) -> Result<Confirmation> {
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
                if let Some(text) = &message {
                    let note = visit.reminder.as_ref().ok_or(Failure::Review)?;
                    if note.until <= Instant::now() || blake3::hash(text.as_bytes()) != note.digest
                    {
                        return Ok(Conflict);
                    }
                }
                Review {
                    review,
                    review_until,
                    message,
                }
            }
            ScheduleResult::Conflict => Conflict,
            ScheduleResult::Protected => Protected,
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

impl Visit {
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
