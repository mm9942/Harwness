use super::super::{MobileReviewedSchedule, MobileScheduleChange as Display};
use super::{Action, Binding, Command, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantScheduleChange as Change, AssistantScheduleKind as Kind, AssistantScheduleRow as Row,
    AssistantScheduleStatus as State, AssistantSchedulingAction as Schedule,
    AssistantSchedulingReply, AssistantSchedulingResult as Outcome, AssistantWorkbenchReply,
    AssistantWorkbenchResult,
};
use jiff::Timestamp;
use std::{num::NonZeroU64, time::Duration};

pub(super) struct Notes {
    pub(super) notebook: Option<NonZeroU64>,
    pub(super) query: String,
    pub(super) offset: u16,
    checked: Timestamp,
    expires: Timestamp,
}

pub(super) enum Bound {
    Rows {
        rows: Vec<Row>,
        busy: Vec<String>,
        next: Option<u16>,
        checked: Timestamp,
        expires: Timestamp,
    },
    Notes {
        choices: Vec<(String, u64)>,
        next: Option<Notes>,
        checked: Timestamp,
        expires: Timestamp,
    },
    Reviewed {
        change: Change,
        review: String,
        review_until: Timestamp,
    },
}

pub(super) struct Preview {
    change: Change,
    before: Option<Row>,
}

fn preview(change: Change, before: Option<Row>) -> Action {
    Action::Scheduling(
        Schedule::Preview {
            change: change.clone(),
        },
        Some(Preview { change, before }),
    )
}

fn can_pause(row: &Row, now: Timestamp) -> bool {
    row.status == State::Scheduled && row.expires_at > now
}

fn can_cancel(row: &Row, now: Timestamp) -> bool {
    matches!(row.status, State::Scheduled | State::Paused) && row.expires_at > now
}

fn can_snooze(row: &Row, now: Timestamp) -> bool {
    can_pause(row, now) && row.kind == Kind::Reminder && row.next_due.is_some()
}

fn parse(text: &str) -> Result<Timestamp, Status> {
    text.parse().map_err(|_| Status::Denied)
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        match (self, command) {
            (
                Self::Rows {
                    next: Some(offset), ..
                },
                Command::Next,
            ) => Ok(Action::Scheduling(Schedule::Inspect { offset }, None)),
            (
                Self::Rows {
                    checked, expires, ..
                },
                Command::ReminderNotes { query },
            ) => Ok(Action::ReminderNotes(Notes {
                notebook: None,
                query,
                offset: 0,
                checked,
                expires,
            })),
            (
                Self::Notes {
                    next: Some(next), ..
                },
                Command::Next,
            ) => Ok(Action::ReminderNotes(next)),
            (
                Self::Notes {
                    choices,
                    checked,
                    expires,
                    ..
                },
                Command::PreviewReminder {
                    index,
                    id,
                    due_at,
                    time_zone,
                    expires_at,
                },
            ) => {
                let (note, note_revision) = choices
                    .into_iter()
                    .nth(index as usize)
                    .ok_or(Status::RefreshRequired)?;
                let due_at = parse(&due_at)?;
                let expires_at = parse(&expires_at)?;
                if due_at <= checked || due_at >= expires_at || expires_at > expires {
                    return Err(Status::Denied);
                }
                Ok(preview(
                    Change::Remind {
                        id,
                        note,
                        note_revision,
                        due_at,
                        time_zone,
                        expires_at,
                    },
                    None,
                ))
            }
            (
                Self::Rows {
                    rows,
                    busy,
                    checked,
                    ..
                },
                command,
            ) => {
                let index = match &command {
                    Command::PreviewSchedulePause { index }
                    | Command::PreviewScheduleCancel { index }
                    | Command::PreviewSnooze { index, .. } => *index,
                    _ => return Err(Status::RefreshRequired),
                };
                let row = rows
                    .into_iter()
                    .nth(index as usize)
                    .ok_or(Status::RefreshRequired)?;
                if busy.contains(&row.id) {
                    return Err(Status::Busy);
                }
                let expected = row.revision;
                let id = row.id.clone();
                let change = match command {
                    Command::PreviewSchedulePause { .. } if can_pause(&row, checked) => {
                        Change::Pause { id, expected }
                    }
                    Command::PreviewScheduleCancel { .. } if can_cancel(&row, checked) => {
                        Change::Cancel { id, expected }
                    }
                    Command::PreviewSnooze { due_at, .. } if can_snooze(&row, checked) => {
                        let due_at = parse(&due_at)?;
                        if due_at <= checked
                            || due_at >= row.expires_at
                            || row.next_due.is_none_or(|old| due_at <= old)
                        {
                            return Err(Status::Denied);
                        }
                        Change::Snooze {
                            id,
                            expected,
                            due_at,
                        }
                    }
                    _ => return Err(Status::Denied),
                };
                Ok(preview(change, Some(row)))
            }
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                Command::ConfirmSchedule,
            ) => Ok(Action::Scheduling(
                Schedule::Apply {
                    change,
                    review,
                    review_until,
                },
                None,
            )),
            _ => Err(Status::RefreshRequired),
        }
    }
}

pub(super) fn notes(
    reply: AssistantWorkbenchReply,
    params: Notes,
    scheduling: NonZeroU64,
    budget: Duration,
) -> Result<Projection, Status> {
    let AssistantWorkbenchResult::Notes { rows, next_offset } = reply.result else {
        return Err(Status::Unavailable);
    };
    let notes = rows
        .into_iter()
        .filter(|row| {
            !row.archived
                && !row.protected
                && matches!(row.author, harw_protocol::uia::AssistantNoteAuthor::Owner)
                && !row.id.starts_with("setup-")
        })
        .collect::<Vec<_>>();
    let choices = notes
        .iter()
        .map(|note| (note.id.clone(), note.revision))
        .collect();
    let result = View::ReminderNotes {
        notes: notes.into_iter().map(Into::into).collect(),
        more: next_offset.is_some(),
        notebook_revision: reply.sharing_revision.get(),
        checked_at: params.checked.to_string(),
        expires_at: params.expires.to_string(),
    };
    let checked = params.checked;
    let expires = params.expires;
    let next = next_offset.map(|offset| Notes {
        notebook: Some(reply.sharing_revision),
        offset,
        ..params
    });
    let next = Bound::Notes {
        choices,
        next,
        checked,
        expires,
    };
    let remaining = u64::try_from(budget.as_millis()).unwrap_or_default();
    Ok(Projection {
        grant: reply.grant_revision,
        sharing: Some(scheduling),
        lifetime: remaining.min(valid_interval(reply.checked_at, reply.expires_at)),
        result,
        next: Some(Binding::Scheduling(next)),
    })
}

fn display(
    change: &Change,
    before: Option<Row>,
    message: Option<String>,
) -> Result<Display, Status> {
    Ok(match change {
        Change::Remind {
            id,
            note,
            note_revision,
            due_at,
            time_zone,
            expires_at,
        } => Display::Remind {
            id: id.clone(),
            note: note.clone(),
            note_revision: *note_revision,
            due_at: due_at.to_string(),
            time_zone: time_zone.clone(),
            expires_at: expires_at.to_string(),
            message: message.ok_or(Status::Unavailable)?,
        },
        Change::Pause { .. } => Display::Pause {
            row: before.ok_or(Status::Unavailable)?.into(),
        },
        Change::Cancel { .. } => Display::Cancel {
            row: before.ok_or(Status::Unavailable)?.into(),
        },
        Change::Snooze { due_at, .. } => Display::Snooze {
            row: before.ok_or(Status::Unavailable)?.into(),
            due_at: due_at.to_string(),
        },
    })
}

pub(super) fn project(
    reply: AssistantSchedulingReply,
    preview: Option<Preview>,
) -> Result<Projection, Status> {
    let checked = reply.checked_at;
    let mut expires = reply.expires_at;
    let (result, next) = match reply.result {
        Outcome::View {
            rows,
            busy,
            next_offset,
        } => {
            let visible = rows
                .iter()
                .map(|row| {
                    let busy = busy.contains(&row.id);
                    MobileReviewedSchedule {
                        busy,
                        can_pause: !busy && can_pause(row, checked),
                        can_cancel: !busy && can_cancel(row, checked),
                        can_snooze: !busy && can_snooze(row, checked),
                        row: row.clone().into(),
                    }
                })
                .collect();
            let next = Bound::Rows {
                rows,
                busy,
                next: next_offset,
                checked,
                expires,
            };
            (
                View::Schedules {
                    rows: visible,
                    more: next_offset.is_some(),
                    writable: reply.writable,
                    checked_at: checked.to_string(),
                    expires_at: expires.to_string(),
                },
                Some(Binding::Scheduling(next)),
            )
        }
        Outcome::Review {
            review,
            review_until,
            message,
        } => {
            expires = expires.min(review_until);
            let Preview { change, before } = preview.ok_or(Status::Unavailable)?;
            let result = View::ScheduleReview {
                change: display(&change, before, message)?,
            };
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
            };
            (result, Some(Binding::Scheduling(next)))
        }
        Outcome::Applied { row } => (View::Scheduled { row: row.into() }, None),
        Outcome::Conflict => (
            View::Conflict {
                current_revision: None,
            },
            None,
        ),
        Outcome::Protected => (View::Protected, None),
    };
    Ok(Projection {
        grant: reply.grant_revision,
        sharing: Some(reply.sharing_revision),
        lifetime: valid_interval(checked, expires),
        result,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rows(busy: bool, kind: Kind) -> Bound {
        let checked = Timestamp::UNIX_EPOCH;
        let expires = Timestamp::from_second(500).unwrap_or_default();
        let row = Row {
            id: "one".into(),
            revision: 3,
            kind,
            status: State::Scheduled,
            next_due: Timestamp::from_second(200).ok(),
            expires_at: expires,
            time_zone: "UTC".into(),
            runs: 0,
            last_run_at: None,
            last_change: None,
        };
        Bound::Rows {
            rows: vec![row],
            busy: if busy { vec!["one".into()] } else { vec![] },
            next: None,
            checked,
            expires,
        }
    }

    #[test]
    fn only_a_free_current_reminder_can_move_later_within_its_original_expiry() {
        let change = |due_at: &str| Command::PreviewSnooze {
            index: 0,
            due_at: due_at.into(),
        };
        let later = "1970-01-01T00:05:00Z";
        assert!(rows(true, Kind::Reminder).action(change(later)).is_err());
        assert!(rows(false, Kind::Research).action(change(later)).is_err());
        assert!(
            rows(false, Kind::Reminder)
                .action(change("1970-01-01T00:03:00Z"))
                .is_err()
        );
        assert!(
            rows(false, Kind::Reminder)
                .action(change("1970-01-01T00:09:00Z"))
                .is_err()
        );
        assert!(matches!(
            rows(false, Kind::Reminder).action(change(later)),
            Ok(Action::Scheduling(
                Schedule::Preview {
                    change: Change::Snooze { expected: 3, .. }
                },
                Some(_)
            ))
        ));
        assert!(
            rows(false, Kind::Reminder)
                .action(Command::ConfirmSchedule)
                .is_err()
        );
    }
}
