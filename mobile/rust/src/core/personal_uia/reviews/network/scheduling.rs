use super::super::{
    MobileAutomationChange, MobileAutomationEnd, MobileAutomationKind, MobileAutomationResearch,
    MobileAutomationRow, MobileAutomationRule, MobileAutomationSource, MobileAutomationStatus,
    MobileAutomationStep as Step, MobileAutomationTiming, MobileAutomationView,
    MobileReviewedSchedule, MobileRunNowState, MobileScheduleChange as Display, MobileWeekday,
};
use super::{
    Action, Binding, Command, MobilePersonalUiaVisit, Projection, Status, View, valid_interval,
};
use harw_protocol::uia::{
    AssistantAutomationAccess, AssistantAutomationAction, AssistantAutomationChange,
    AssistantAutomationEdit, AssistantAutomationKind, AssistantAutomationReply,
    AssistantAutomationRequest, AssistantAutomationResult, AssistantAutomationRow,
    AssistantAutomationSource, AssistantAutomationStatus, AssistantAutomationTiming,
    AssistantRecurrence, AssistantRecurrenceEnd, AssistantRecurrenceRule, AssistantResearchEgress,
    AssistantResearchMethod, AssistantScheduleChange as Change, AssistantScheduleKind as Kind,
    AssistantScheduleRow as Row, AssistantScheduleStatus as State,
    AssistantSchedulingAction as Schedule, AssistantSchedulingReply,
    AssistantSchedulingResult as Outcome, AssistantWeekday, AssistantWorkbenchReply,
    AssistantWorkbenchResult,
};
use jiff::{Timestamp, civil::Date};
use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

/// A page with less time left would expire before the owner could use it.
const USABLE_PAGE: Duration = Duration::from_secs(1);

pub(super) struct Notes {
    pub(super) notebook: Option<NonZeroU64>,
    pub(super) query: String,
    pub(super) offset: u16,
    checked: Timestamp,
    expires: Timestamp,
    /// None selects a note for a reminder of the first version.
    editing: Option<Box<Editing>>,
}

/// Purpose of a note page of the schedule editor. Without a target it
/// supplies the source of a new schedule.
#[derive(Clone)]
pub(super) struct Editing {
    access: AssistantAutomationAccess,
    target: Option<AssistantAutomationRow>,
}

pub(super) struct Listed {
    rows: Vec<Row>,
    busy: Vec<String>,
    next: Option<u16>,
    writable: bool,
    checked: Timestamp,
    expires: Timestamp,
}

pub(super) enum Bound {
    Rows(Listed),
    Notes {
        choices: Vec<(String, u64)>,
        next: Option<Notes>,
        checked: Timestamp,
        expires: Timestamp,
        editing: Option<Box<Editing>>,
    },
    Reviewed {
        change: Change,
        review: String,
        review_until: Timestamp,
    },
    Automation {
        rows: Vec<AssistantAutomationRow>,
        next: Option<u16>,
        access: AssistantAutomationAccess,
        checked: Timestamp,
        expires: Timestamp,
    },
    AutomationReviewed {
        change: Box<AssistantAutomationChange>,
        review: String,
        review_until: Timestamp,
        /// An earlier identical confirmation got no clear answer.
        unconfirmed: bool,
    },
}

pub(super) struct Preview {
    change: Change,
    before: Option<Row>,
}

pub(super) struct Draft {
    change: AssistantAutomationChange,
    before: Option<AssistantAutomationRow>,
}

pub(super) enum Automation {
    /// The list stays usable if the server has no editor.
    Open(Box<Listed>),
    Page {
        offset: u16,
    },
    Preview(Box<Draft>),
    Apply {
        change: Box<AssistantAutomationChange>,
        review: String,
        review_until: Timestamp,
        unconfirmed: bool,
    },
}

impl Automation {
    pub(super) fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

/// What a failed request for an extra run still needs once it was sent.
struct RunRequest {
    schedule: String,
    /// The identical confirmation. None for a preview.
    again: Option<Bound>,
    /// Whether this request already repeats an unconfirmed one.
    unconfirmed: bool,
}

impl RunRequest {
    fn of(operation: &Automation) -> Option<Self> {
        let (change, confirmed, unconfirmed) = match operation {
            Automation::Preview(draft) => (&draft.change, None, false),
            Automation::Apply {
                change,
                review,
                review_until,
                unconfirmed,
            } => (
                change.as_ref(),
                Some((review.clone(), *review_until)),
                *unconfirmed,
            ),
            Automation::Open(_) | Automation::Page { .. } => return None,
        };
        let AssistantAutomationChange::RunNow { id, .. } = change else {
            return None;
        };
        Some(Self {
            schedule: id.clone(),
            again: confirmed.map(|(review, review_until)| Bound::AutomationReviewed {
                change: Box::new(change.clone()),
                review,
                review_until,
                unconfirmed: true,
            }),
            unconfirmed,
        })
    }

    /// The lifetime, result and next step after a failure, or the status that
    /// ends the page. `left` is what remains of the page that was used.
    fn failed(
        self,
        status: Status,
        left: Option<u64>,
    ) -> Result<(u64, View, Option<Bound>), Status> {
        let applying = self.again.is_some();
        let status = match status {
            Status::Revoked if self.unconfirmed => return Err(Status::Unconfirmed),
            // A repeat that never left the phone does not settle the first try.
            Status::Unavailable | Status::Unsupported | Status::RefreshRequired
                if self.unconfirmed =>
            {
                Status::Unconfirmed
            }
            status => status,
        };
        let state = run_now_state(applying, status).ok_or(status)?;
        let missed = if applying {
            Status::Unconfirmed
        } else {
            status
        };
        let lifetime = left.ok_or(missed)?;
        Ok((lifetime, Self::view(self.schedule, state), self.again))
    }

    fn view(schedule: String, state: MobileRunNowState) -> View {
        View::Automation {
            view: Box::new(MobileAutomationView::RunNow { schedule, state }),
        }
    }
}

/// What a failed request for an extra run means. None passes the status on.
/// The host can refuse after it stored the run, so a failed confirmation never
/// means that nothing changed.
fn run_now_state(applying: bool, status: Status) -> Option<MobileRunNowState> {
    match status {
        Status::Unconfirmed | Status::Denied | Status::Busy if applying => {
            Some(MobileRunNowState::Unconfirmed)
        }
        Status::Unsupported | Status::Unavailable | Status::Denied if !applying => {
            Some(MobileRunNowState::Unavailable)
        }
        _ => None,
    }
}

/// One extra run per reviewed revision. A retry, a reload and a new start of
/// the app all name the same request, so none of them starts a second run.
fn run_request(revision: u64) -> String {
    format!("run-{revision}")
}

/// Whether to offer an extra run. The host decides, also about the runs left.
fn runnable(
    row: &AssistantAutomationRow,
    access: &AssistantAutomationAccess,
    checked: Timestamp,
) -> bool {
    let entitled = match row.kind {
        AssistantAutomationKind::Research | AssistantAutomationKind::Survey => access.research,
        _ => access.reminders,
    };
    entitled
        && !row.busy
        && row.status == AssistantAutomationStatus::Scheduled
        && !matches!(row.timing, AssistantAutomationTiming::Once { .. })
        && row.next_due.is_some_and(|due| due > checked)
        && row.timing.expires_at() > checked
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

fn pick<T>(rows: Vec<T>, index: u32) -> Result<T, Status> {
    rows.into_iter()
        .nth(index as usize)
        .ok_or(Status::RefreshRequired)
}

/// Kinds whose content comes from the owner and can change here.
fn owned(kind: AssistantAutomationKind) -> bool {
    matches!(
        kind,
        AssistantAutomationKind::Reminder | AssistantAutomationKind::Research
    )
}

fn editable(row: AssistantAutomationRow) -> Result<AssistantAutomationRow, Status> {
    if row.busy {
        Err(Status::Busy)
    } else if row.can_edit && owned(row.kind) {
        Ok(row)
    } else {
        Err(Status::Denied)
    }
}

fn draft(change: AssistantAutomationChange, before: Option<AssistantAutomationRow>) -> Automation {
    Automation::Preview(Box::new(Draft { change, before }))
}

/// Check instants only. The host owns the zone data and the occurrences.
fn upcoming(
    timing: &AssistantAutomationTiming,
    stored: Option<&AssistantAutomationTiming>,
    checked: Timestamp,
    expires: Timestamp,
) -> bool {
    use AssistantAutomationTiming as Timing;
    let end = timing.expires_at();
    end > checked
        && end <= expires
        && match timing {
            Timing::Once { due_at, .. } => *due_at > checked,
            Timing::Interval { first_due, .. } => {
                *first_due > checked
                    || matches!(
                        stored,
                        Some(Timing::Interval { first_due: old, .. }) if old == first_due
                    )
            }
            Timing::Calendar { .. } => true,
        }
}

/// A new timing for this kind. Reminders are exact, checks recur.
fn schedule(
    timing: MobileAutomationTiming,
    kind: AssistantAutomationKind,
    stored: Option<&AssistantAutomationTiming>,
    checked: Timestamp,
    expires: Timestamp,
) -> Result<AssistantAutomationTiming, Status> {
    use AssistantAutomationTiming as Timing;
    let timing = Timing::try_from(timing)?;
    let fits = match &timing {
        Timing::Once { .. } => kind == AssistantAutomationKind::Reminder,
        Timing::Interval { .. } => kind == AssistantAutomationKind::Research,
        Timing::Calendar { recurrence, .. } => {
            kind == AssistantAutomationKind::Research || recurrence.jitter_seconds == 0
        }
    };
    if fits && upcoming(&timing, stored, checked, expires) {
        Ok(timing)
    } else {
        Err(Status::Denied)
    }
}

/// Keep only the parts that differ from the reviewed row.
fn revise(
    row: AssistantAutomationRow,
    timing: Option<MobileAutomationTiming>,
    url: Option<String>,
    term: Option<String>,
    notify_changes: Option<bool>,
    checked: Timestamp,
    expires: Timestamp,
) -> Result<Automation, Status> {
    let row = editable(row)?;
    if row.kind != AssistantAutomationKind::Research
        && (url.is_some() || term.is_some() || notify_changes.is_some())
    {
        return Err(Status::Denied);
    }
    let timing = match timing {
        Some(timing) if MobileAutomationTiming::from(row.timing.clone()) == timing => None,
        Some(timing) => {
            let timing = schedule(timing, row.kind, Some(&row.timing), checked, expires)?;
            (timing != row.timing).then_some(timing)
        }
        None => None,
    };
    let edit = AssistantAutomationEdit {
        timing,
        source: None,
        url: url.filter(|url| row.url.as_ref() != Some(url)),
        term: term.filter(|term| row.term.as_ref() != Some(term)),
        notify_changes: notify_changes.filter(|notify| row.notify_changes != Some(*notify)),
    };
    if edit.timing.is_none()
        && edit.url.is_none()
        && edit.term.is_none()
        && edit.notify_changes.is_none()
    {
        return Err(Status::Denied);
    }
    let change = AssistantAutomationChange::Edit {
        id: row.id.clone(),
        expected: row.revision,
        edit,
    };
    Ok(draft(change, Some(row)))
}

fn resume(
    row: AssistantAutomationRow,
    expires_at: Option<&str>,
    checked: Timestamp,
    expires: Timestamp,
) -> Result<Automation, Status> {
    if row.busy {
        return Err(Status::Busy);
    }
    let expires_at = expires_at.map(parse).transpose()?;
    let ended =
        row.status == AssistantAutomationStatus::Expired || row.timing.expires_at() <= checked;
    let lasting = match expires_at {
        Some(end) => end > checked && end <= expires,
        None => !ended,
    };
    if !row.can_resume || !lasting {
        return Err(Status::Denied);
    }
    let change = AssistantAutomationChange::Resume {
        id: row.id.clone(),
        expected: row.revision,
        expires_at,
    };
    Ok(draft(change, Some(row)))
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        let command = match command {
            Command::Automation { step } => return self.step(step),
            other => other,
        };
        match (self, command) {
            (
                Self::Rows(Listed {
                    next: Some(offset), ..
                }),
                Command::Next,
            ) => Ok(Action::Scheduling(Schedule::Inspect { offset }, None)),
            (
                Self::Automation {
                    next: Some(offset), ..
                },
                Command::Next,
            ) => Ok(Action::Automation(Automation::Page { offset })),
            (
                Self::Rows(Listed {
                    checked, expires, ..
                }),
                Command::ReminderNotes { query },
            ) => Ok(Action::ReminderNotes(Notes {
                notebook: None,
                query,
                offset: 0,
                checked,
                expires,
                editing: None,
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
                    editing: None,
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
                Self::Rows(Listed {
                    rows,
                    busy,
                    checked,
                    ..
                }),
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

    /// Steps of the schedule editor. The first version has none of them.
    fn step(self, step: Step) -> Result<Action, Status> {
        let operation = match (self, step) {
            (Self::Rows(list), Step::Open) => Automation::Open(Box::new(list)),
            (
                Self::Automation {
                    rows,
                    access,
                    checked,
                    expires,
                    ..
                },
                Step::Notes { query, row },
            ) => {
                let target = match row {
                    Some(index) => Some(editable(pick(rows, index)?)?),
                    None if access.reminders || access.research => None,
                    None => return Err(Status::Denied),
                };
                return Ok(Action::ReminderNotes(Notes {
                    notebook: None,
                    query,
                    offset: 0,
                    checked,
                    expires,
                    editing: Some(Box::new(Editing { access, target })),
                }));
            }
            (
                Self::Notes {
                    choices,
                    checked,
                    expires,
                    editing: Some(editing),
                    ..
                },
                step,
            ) => {
                let Editing { access, target } = *editing;
                let source = |index| {
                    pick(choices, index)
                        .map(|(note, revision)| AssistantAutomationSource { note, revision })
                };
                match (target, step) {
                    (None, Step::CreateReminder { index, id, timing }) => {
                        let source = source(index)?;
                        if !access.reminders {
                            return Err(Status::Denied);
                        }
                        let kind = AssistantAutomationKind::Reminder;
                        let timing = schedule(timing, kind, None, checked, expires)?;
                        draft(
                            AssistantAutomationChange::CreateReminder { id, source, timing },
                            None,
                        )
                    }
                    (
                        None,
                        Step::CreateResearch {
                            index,
                            id,
                            url,
                            term,
                            timing,
                            notify_changes,
                        },
                    ) => {
                        let source = source(index)?;
                        if !access.research {
                            return Err(Status::Denied);
                        }
                        let kind = AssistantAutomationKind::Research;
                        let timing = schedule(timing, kind, None, checked, expires)?;
                        draft(
                            AssistantAutomationChange::CreateResearch {
                                id,
                                source,
                                url,
                                term,
                                timing,
                                notify_changes,
                            },
                            None,
                        )
                    }
                    (Some(row), Step::UseNote { index }) => {
                        let source = source(index)?;
                        if row.source.as_ref() == Some(&source) {
                            return Err(Status::Denied);
                        }
                        let change = AssistantAutomationChange::Edit {
                            id: row.id.clone(),
                            expected: row.revision,
                            edit: AssistantAutomationEdit {
                                timing: None,
                                source: Some(source),
                                url: None,
                                term: None,
                                notify_changes: None,
                            },
                        };
                        draft(change, Some(row))
                    }
                    _ => return Err(Status::RefreshRequired),
                }
            }
            (
                Self::Automation {
                    rows,
                    checked,
                    expires,
                    ..
                },
                Step::Edit {
                    index,
                    timing,
                    url,
                    term,
                    notify_changes,
                },
            ) => {
                let row = pick(rows, index)?;
                revise(row, timing, url, term, notify_changes, checked, expires)?
            }
            (
                Self::Automation {
                    rows,
                    checked,
                    expires,
                    ..
                },
                Step::Resume { index, expires_at },
            ) => resume(pick(rows, index)?, expires_at.as_deref(), checked, expires)?,
            (
                Self::Automation {
                    rows,
                    access,
                    checked,
                    ..
                },
                Step::RunNow { index },
            ) => {
                let row = pick(rows, index)?;
                if row.busy {
                    return Err(Status::Busy);
                }
                if !runnable(&row, &access, checked) {
                    return Err(Status::Denied);
                }
                let change = AssistantAutomationChange::RunNow {
                    id: row.id.clone(),
                    expected: row.revision,
                    request: run_request(row.revision),
                };
                draft(change, Some(row))
            }
            // A research can wait for this answer while its run is open.
            (Self::Automation { rows, .. }, Step::DecideWebsite { index, host, allow }) => {
                let row = pick(rows, index)?;
                if !row.pending_domains.contains(&host) {
                    return Err(Status::RefreshRequired);
                }
                let change = AssistantAutomationChange::DecideDomain {
                    id: row.id.clone(),
                    expected: row.revision,
                    host,
                    allow,
                };
                draft(change, Some(row))
            }
            (
                Self::AutomationReviewed {
                    change,
                    review,
                    review_until,
                    unconfirmed,
                },
                Step::Confirm,
            ) => Automation::Apply {
                change,
                review,
                review_until,
                unconfirmed,
            },
            _ => return Err(Status::RefreshRequired),
        };
        Ok(Action::Automation(operation))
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
    let notes = notes.into_iter().map(Into::into).collect();
    let more = next_offset.is_some();
    let checked_at = params.checked.to_string();
    let expires_at = params.expires.to_string();
    let editing = params.editing.clone();
    let result = match editing.as_deref() {
        Some(editing) => View::Automation {
            view: Box::new(MobileAutomationView::Notes {
                notes,
                more,
                target: editing.target.clone().map(|row| Box::new(row.into())),
                reminders: editing.access.reminders,
                research: editing.access.research,
                checked_at,
                expires_at,
            }),
        },
        None => View::ReminderNotes {
            notes,
            more,
            notebook_revision: reply.sharing_revision.get(),
            checked_at,
            expires_at,
        },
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
        editing,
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

fn listed(list: &Listed, editor: Option<Status>) -> View {
    let rows = list
        .rows
        .iter()
        .map(|row| {
            let busy = list.busy.contains(&row.id);
            MobileReviewedSchedule {
                busy,
                can_pause: !busy && can_pause(row, list.checked),
                can_cancel: !busy && can_cancel(row, list.checked),
                can_snooze: !busy && can_snooze(row, list.checked),
                row: row.clone().into(),
            }
        })
        .collect();
    View::Schedules {
        rows,
        more: list.next.is_some(),
        writable: list.writable,
        checked_at: list.checked.to_string(),
        expires_at: list.expires.to_string(),
        editor,
    }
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
            let list = Listed {
                rows,
                busy,
                next: next_offset,
                writable: reply.writable,
                checked,
                expires,
            };
            (
                listed(&list, None),
                Some(Binding::Scheduling(Bound::Rows(list))),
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

impl From<AssistantWeekday> for MobileWeekday {
    fn from(day: AssistantWeekday) -> Self {
        match day {
            AssistantWeekday::Monday => Self::Monday,
            AssistantWeekday::Tuesday => Self::Tuesday,
            AssistantWeekday::Wednesday => Self::Wednesday,
            AssistantWeekday::Thursday => Self::Thursday,
            AssistantWeekday::Friday => Self::Friday,
            AssistantWeekday::Saturday => Self::Saturday,
            AssistantWeekday::Sunday => Self::Sunday,
        }
    }
}

impl From<MobileWeekday> for AssistantWeekday {
    fn from(day: MobileWeekday) -> Self {
        match day {
            MobileWeekday::Monday => Self::Monday,
            MobileWeekday::Tuesday => Self::Tuesday,
            MobileWeekday::Wednesday => Self::Wednesday,
            MobileWeekday::Thursday => Self::Thursday,
            MobileWeekday::Friday => Self::Friday,
            MobileWeekday::Saturday => Self::Saturday,
            MobileWeekday::Sunday => Self::Sunday,
        }
    }
}

impl From<AssistantAutomationTiming> for MobileAutomationTiming {
    fn from(timing: AssistantAutomationTiming) -> Self {
        use AssistantAutomationTiming as Timing;
        match timing {
            Timing::Once {
                due_at,
                time_zone,
                expires_at,
            } => Self::Once {
                due_at: due_at.to_string(),
                time_zone,
                expires_at: expires_at.to_string(),
            },
            Timing::Interval {
                first_due,
                time_zone,
                seconds,
                max_runs,
                expires_at,
            } => Self::Interval {
                first_due: first_due.to_string(),
                time_zone,
                seconds,
                max_runs,
                expires_at: expires_at.to_string(),
            },
            Timing::Calendar {
                recurrence,
                starts_at,
                expires_at,
            } => Self::Calendar {
                time_zone: recurrence.time_zone,
                rule: match recurrence.rule {
                    AssistantRecurrenceRule::Daily {} => MobileAutomationRule::Daily,
                    AssistantRecurrenceRule::Weekdays { days } => MobileAutomationRule::Weekdays {
                        days: days.into_iter().map(Into::into).collect(),
                    },
                    AssistantRecurrenceRule::MonthDay { day } => {
                        MobileAutomationRule::MonthDay { day }
                    }
                },
                wall_minute: recurrence.wall_minute,
                end: match recurrence.end {
                    AssistantRecurrenceEnd::Until { date } => MobileAutomationEnd::Until {
                        date: date.to_string(),
                    },
                    AssistantRecurrenceEnd::Count { runs } => MobileAutomationEnd::Count { runs },
                },
                jitter_seconds: recurrence.jitter_seconds,
                starts_at: starts_at.to_string(),
                expires_at: expires_at.to_string(),
            },
        }
    }
}

impl TryFrom<MobileAutomationTiming> for AssistantAutomationTiming {
    type Error = Status;

    fn try_from(timing: MobileAutomationTiming) -> Result<Self, Status> {
        use MobileAutomationTiming as Timing;
        Ok(match timing {
            Timing::Once {
                due_at,
                time_zone,
                expires_at,
            } => Self::Once {
                due_at: parse(&due_at)?,
                time_zone,
                expires_at: parse(&expires_at)?,
            },
            Timing::Interval {
                first_due,
                time_zone,
                seconds,
                max_runs,
                expires_at,
            } => Self::Interval {
                first_due: parse(&first_due)?,
                time_zone,
                seconds,
                max_runs,
                expires_at: parse(&expires_at)?,
            },
            Timing::Calendar {
                time_zone,
                rule,
                wall_minute,
                end,
                jitter_seconds,
                starts_at,
                expires_at,
            } => Self::Calendar {
                recurrence: AssistantRecurrence {
                    time_zone,
                    rule: match rule {
                        MobileAutomationRule::Daily => AssistantRecurrenceRule::Daily {},
                        MobileAutomationRule::Weekdays { days } => {
                            let mut days: Vec<AssistantWeekday> =
                                days.into_iter().map(Into::into).collect();
                            days.sort_by_key(|day| *day as u8);
                            days.dedup();
                            AssistantRecurrenceRule::Weekdays { days }
                        }
                        MobileAutomationRule::MonthDay { day } => {
                            AssistantRecurrenceRule::MonthDay { day }
                        }
                    },
                    wall_minute,
                    end: match end {
                        MobileAutomationEnd::Until { date } => AssistantRecurrenceEnd::Until {
                            date: date.parse::<Date>().map_err(|_| Status::Denied)?,
                        },
                        MobileAutomationEnd::Count { runs } => {
                            AssistantRecurrenceEnd::Count { runs }
                        }
                    },
                    jitter_seconds,
                },
                starts_at: parse(&starts_at)?,
                expires_at: parse(&expires_at)?,
            },
        })
    }
}

impl From<AssistantAutomationSource> for MobileAutomationSource {
    fn from(source: AssistantAutomationSource) -> Self {
        Self {
            note: source.note,
            revision: source.revision,
        }
    }
}

impl From<AssistantAutomationRow> for MobileAutomationRow {
    fn from(row: AssistantAutomationRow) -> Self {
        use AssistantAutomationKind as Kind;
        use AssistantAutomationStatus as State;
        use MobileAutomationKind as MobileKind;
        use MobileAutomationStatus as MobileState;
        Self {
            can_edit: row.can_edit && owned(row.kind),
            id: row.id,
            revision: row.revision,
            kind: match row.kind {
                Kind::Reminder => MobileKind::Reminder,
                Kind::Research => MobileKind::Research,
                Kind::SetupHealth => MobileKind::SetupHealth,
                Kind::PersonaAnniversary => MobileKind::PersonaAnniversary,
                Kind::Briefing => MobileKind::Briefing,
                Kind::Reflect => MobileKind::Reflect,
                Kind::GoalRevisit => MobileKind::GoalRevisit,
                Kind::Survey => MobileKind::Survey,
            },
            status: match row.status {
                State::Scheduled => MobileState::Scheduled,
                State::Paused => MobileState::Paused,
                State::Cancelled => MobileState::Cancelled,
                State::Finished => MobileState::Finished,
                State::Expired => MobileState::Expired,
                State::SourceChanged => MobileState::SourceChanged,
                State::SourceForgotten => MobileState::SourceForgotten,
                State::Revoked => MobileState::Revoked,
            },
            timing: row.timing.into(),
            next_due: row.next_due.map(|time| time.to_string()),
            runs: row.runs,
            last_run_at: row.last_run_at.map(|time| time.to_string()),
            last_change: row.last_change,
            skipped: row.skipped,
            source: row.source.map(Into::into),
            url: row.url,
            term: row.term,
            notify_changes: row.notify_changes,
            busy: row.busy,
            can_resume: row.can_resume,
            // Depends on the page as well, see `runnable`.
            can_run: false,
            pending_websites: row.pending_domains,
        }
    }
}

impl From<AssistantResearchEgress> for MobileAutomationResearch {
    fn from(egress: AssistantResearchEgress) -> Self {
        // The clients describe exactly this one plain read. Another method
        // must not compile without its own description.
        let AssistantResearchMethod::Get = egress.method;
        Self {
            url: egress.url,
            interval_seconds: egress.interval_seconds,
            daily_requests: egress.daily_requests.get(),
            daily_limit: egress.daily_limit.get(),
            ends_at: egress.ends_at.to_string(),
        }
    }
}

/// An edit or resume does not name the kind, so the reply check alone cannot
/// require the network use of a research schedule or the text of a reminder.
fn disclosed(
    draft: &Draft,
    message: Option<&str>,
    research: Option<&AssistantResearchEgress>,
) -> bool {
    use AssistantAutomationChange as C;
    let (timing, url, source, end) = match &draft.change {
        C::CreateReminder { .. } | C::CreateResearch { .. } => return true,
        C::Edit { edit, .. } => (
            edit.timing.as_ref(),
            edit.url.as_ref(),
            edit.source.is_some(),
            None,
        ),
        C::Resume { expires_at, .. } => (None, None, false, *expires_at),
        // The text or the network use is all that the owner can judge here.
        C::RunNow { .. } => (None, None, true, None),
        C::DecideDomain { .. } => return message.is_none() && research.is_none(),
    };
    let Some(before) = &draft.before else {
        return false;
    };
    if matches!(draft.change, C::RunNow { .. })
        && before.kind != AssistantAutomationKind::Reminder
        && message.is_some()
    {
        return false;
    }
    if before.kind != AssistantAutomationKind::Research {
        let reminder = before.kind == AssistantAutomationKind::Reminder;
        return research.is_none() && (message.is_some() || !(reminder && source));
    }
    let timing = timing.unwrap_or(&before.timing);
    let interval = match timing {
        AssistantAutomationTiming::Interval { seconds, .. } => Some(*seconds),
        AssistantAutomationTiming::Once { .. } | AssistantAutomationTiming::Calendar { .. } => None,
    };
    research.is_some_and(|egress| {
        url.or(before.url.as_ref()) == Some(&egress.url)
            && egress.interval_seconds == interval
            && egress.ends_at <= end.unwrap_or_else(|| timing.expires_at())
    })
}

fn describe(draft: &Draft) -> Result<MobileAutomationChange, Status> {
    use AssistantAutomationChange as C;
    let row = || {
        draft
            .before
            .clone()
            .map(|row| Box::new(row.into()))
            .ok_or(Status::Unavailable)
    };
    Ok(match draft.change.clone() {
        C::CreateReminder { id, source, timing } => MobileAutomationChange::CreateReminder {
            id,
            source: source.into(),
            timing: timing.into(),
        },
        C::CreateResearch {
            id,
            source,
            url,
            term,
            timing,
            notify_changes,
        } => MobileAutomationChange::CreateResearch {
            id,
            source: source.into(),
            url,
            term,
            timing: timing.into(),
            notify_changes,
        },
        C::Edit { edit, .. } => MobileAutomationChange::Edit {
            row: row()?,
            timing: edit.timing.map(Into::into),
            source: edit.source.map(Into::into),
            url: edit.url,
            term: edit.term,
            notify_changes: edit.notify_changes,
        },
        C::Resume { expires_at, .. } => MobileAutomationChange::Resume {
            row: row()?,
            expires_at: expires_at.map(|time| time.to_string()),
        },
        C::RunNow { .. } => MobileAutomationChange::RunNow { row: row()? },
        C::DecideDomain { host, allow, .. } => MobileAutomationChange::DecideWebsite {
            row: row()?,
            host,
            allow,
        },
    })
}

fn project_automation(
    reply: AssistantAutomationReply,
    draft: Option<Box<Draft>>,
    writing: bool,
) -> Result<Projection, Status> {
    let AssistantAutomationReply {
        grant_revision,
        sharing_revision,
        checked_at: checked,
        expires_at: mut expires,
        access,
        result,
        ..
    } = reply;
    let automation = |view| View::Automation {
        view: Box::new(view),
    };
    let (result, next) = match result {
        AssistantAutomationResult::Schedules { rows, next_offset } => (
            automation(MobileAutomationView::Schedules {
                rows: rows
                    .iter()
                    .map(|row| MobileAutomationRow {
                        can_run: runnable(row, &access, checked),
                        ..row.clone().into()
                    })
                    .collect(),
                more: next_offset.is_some(),
                reminders: access.reminders,
                research: access.research,
                checked_at: checked.to_string(),
                expires_at: expires.to_string(),
            }),
            Some(Bound::Automation {
                rows,
                next: next_offset,
                access,
                checked,
                expires,
            }),
        ),
        AssistantAutomationResult::Review {
            review,
            review_until,
            next,
            message,
            research,
        } => {
            let draft = draft.ok_or(Status::Unavailable)?;
            if !disclosed(&draft, message.as_deref(), research.as_ref()) {
                return Err(Status::Unavailable);
            }
            expires = expires.min(review_until);
            (
                automation(MobileAutomationView::Review {
                    change: Box::new(describe(&draft)?),
                    next: next.iter().map(Timestamp::to_string).collect(),
                    message,
                    research: research.map(Into::into),
                }),
                Some(Bound::AutomationReviewed {
                    change: Box::new(draft.change),
                    review,
                    review_until,
                    unconfirmed: false,
                }),
            )
        }
        AssistantAutomationResult::Applied { row, replay } => (
            automation(MobileAutomationView::Applied {
                row: Box::new((*row).into()),
                replay,
            }),
            None,
        ),
        AssistantAutomationResult::Conflict {
            current_revision, ..
        } => (View::Conflict { current_revision }, None),
        AssistantAutomationResult::Protected { .. } => (View::Protected, None),
        AssistantAutomationResult::Runs { .. } | AssistantAutomationResult::Saved { .. } => {
            return Err(if writing {
                Status::Unconfirmed
            } else {
                Status::Unavailable
            });
        }
    };
    Ok(Projection {
        grant: grant_revision,
        sharing: Some(sharing_revision),
        lifetime: valid_interval(checked, expires),
        result,
        next: next.map(Binding::Scheduling),
    })
}

impl MobilePersonalUiaVisit {
    pub(super) async fn automate(
        &self,
        operation: Automation,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        until: Option<Instant>,
    ) -> Result<Projection, Status> {
        let begun = Instant::now();
        let writing = operation.writes();
        let run = RunRequest::of(&operation);
        let (action, draft, list) = match operation {
            Automation::Open(list) => (
                AssistantAutomationAction::Page { offset: 0 },
                None,
                Some(list),
            ),
            Automation::Page { offset } => (AssistantAutomationAction::Page { offset }, None, None),
            Automation::Preview(draft) => (
                AssistantAutomationAction::Preview {
                    change: draft.change.clone(),
                },
                Some(draft),
                None,
            ),
            Automation::Apply {
                change,
                review,
                review_until,
                ..
            } => (
                AssistantAutomationAction::Apply {
                    change: *change,
                    review,
                    review_until,
                },
                None,
                None,
            ),
        };
        // The list belongs to another enrollment. Its sharing revision never
        // enters this request and returns only together with the list.
        let sharing = match &list {
            Some(_) => None,
            None => Some(sharing_revision.ok_or(Status::RefreshRequired)?),
        };
        let request = AssistantAutomationRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision: sharing,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let reply = self.exchange_automation(request, (writing, until)).await;
        // The page lifetime counts from the start of this visit and never
        // outlasts the page that was used.
        let left = || {
            let until = until
                .filter(|until| until.saturating_duration_since(Instant::now()) >= USABLE_PAGE)?;
            u64::try_from(until.saturating_duration_since(begun).as_millis()).ok()
        };
        match (reply, list) {
            (Ok(reply), _) => {
                let mut projection = project_automation(reply, draft, writing)?;
                if let Some(run) = run
                    && matches!(projection.result, View::Protected)
                {
                    projection.result =
                        RunRequest::view(run.schedule, MobileRunNowState::Protected);
                }
                Ok(projection)
            }
            (
                Err(status @ (Status::Unsupported | Status::Denied | Status::Unavailable)),
                Some(list),
            ) => Ok(Projection {
                grant: grant_revision,
                sharing: sharing_revision,
                lifetime: left().ok_or(status)?,
                result: listed(&list, Some(status)),
                next: Some(Binding::Scheduling(Bound::Rows(*list))),
            }),
            (Err(status), _) => {
                let (lifetime, result, next) = run.ok_or(status)?.failed(status, left())?;
                Ok(Projection {
                    grant: grant_revision,
                    sharing: sharing_revision,
                    lifetime,
                    result,
                    next: next.map(Binding::Scheduling),
                })
            }
        }
    }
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
        Bound::Rows(Listed {
            rows: vec![row],
            busy: if busy { vec!["one".into()] } else { vec![] },
            next: None,
            writable: true,
            checked,
            expires,
        })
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

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap_or_default()
    }

    fn text(second: i64) -> String {
        at(second).to_string()
    }

    fn interval() -> AssistantAutomationTiming {
        AssistantAutomationTiming::Interval {
            first_due: at(50),
            time_zone: "UTC".into(),
            seconds: 600,
            max_runs: 8,
            expires_at: at(9_000),
        }
    }

    /// The first check already ran. The next one is planned.
    fn watch() -> AssistantAutomationRow {
        AssistantAutomationRow {
            id: "watch".into(),
            revision: 4,
            kind: AssistantAutomationKind::Research,
            status: AssistantAutomationStatus::Scheduled,
            timing: interval(),
            next_due: Some(at(650)),
            runs: 1,
            last_run_at: Some(at(60)),
            last_change: None,
            skipped: None,
            source: Some(AssistantAutomationSource {
                note: "reason".into(),
                revision: 2,
            }),
            url: Some("https://example.org/news".into()),
            term: Some("release".into()),
            notify_changes: Some(true),
            busy: false,
            can_edit: true,
            can_resume: false,
            pending_domains: Vec::new(),
        }
    }

    fn halted(status: AssistantAutomationStatus) -> AssistantAutomationRow {
        AssistantAutomationRow {
            status,
            next_due: None,
            can_edit: false,
            can_resume: true,
            ..watch()
        }
    }

    fn access(reminders: bool, research: bool) -> AssistantAutomationAccess {
        AssistantAutomationAccess {
            reminders,
            research,
            save_results: false,
        }
    }

    fn editor(row: AssistantAutomationRow) -> Bound {
        Bound::Automation {
            rows: vec![row],
            next: None,
            access: access(true, true),
            checked: at(100),
            expires: at(10_000),
        }
    }

    fn note_page(
        access: AssistantAutomationAccess,
        target: Option<AssistantAutomationRow>,
    ) -> Bound {
        Bound::Notes {
            choices: vec![("reason".into(), 2), ("other".into(), 5)],
            next: None,
            checked: at(100),
            expires: at(10_000),
            editing: Some(Box::new(Editing { access, target })),
        }
    }

    fn take(bound: Bound, step: Step) -> Result<Action, Status> {
        bound.action(Command::Automation { step })
    }

    fn reviewed(bound: Bound, step: Step) -> Option<Box<Draft>> {
        match take(bound, step) {
            Ok(Action::Automation(Automation::Preview(draft))) => Some(draft),
            _ => None,
        }
    }

    fn edit(
        timing: Option<AssistantAutomationTiming>,
        url: Option<&str>,
        term: Option<&str>,
        notify_changes: Option<bool>,
    ) -> Step {
        Step::Edit {
            index: 0,
            timing: timing.map(Into::into),
            url: url.map(Into::into),
            term: term.map(Into::into),
            notify_changes,
        }
    }

    fn egress(url: &str, interval_seconds: Option<u32>, ends_at: i64) -> AssistantResearchEgress {
        AssistantResearchEgress {
            url: url.into(),
            method: AssistantResearchMethod::Get,
            interval_seconds,
            daily_requests: std::num::NonZeroU16::MIN,
            daily_limit: std::num::NonZeroU16::MIN,
            ends_at: at(ends_at),
        }
    }

    #[test]
    fn an_edit_sends_only_changed_parts_and_never_nothing() {
        let same = Some("https://example.org/news");
        let draft = reviewed(
            editor(watch()),
            edit(Some(interval()), same, Some("beta"), Some(true)),
        );
        assert!(draft.is_some_and(|draft| matches!(
            &draft.change,
            AssistantAutomationChange::Edit { expected: 4, edit, .. }
                if edit.timing.is_none()
                    && edit.source.is_none()
                    && edit.url.is_none()
                    && edit.term.as_deref() == Some("beta")
                    && edit.notify_changes.is_none()
        )));
        assert!(matches!(
            take(
                editor(watch()),
                edit(Some(interval()), same, Some("release"), Some(true))
            ),
            Err(Status::Denied)
        ));
        // An unknown setting is not an equal one.
        let unknown = AssistantAutomationRow {
            notify_changes: None,
            ..watch()
        };
        assert!(reviewed(editor(unknown), edit(None, None, None, Some(false))).is_some());
        let busy = AssistantAutomationRow {
            busy: true,
            ..watch()
        };
        assert!(matches!(
            take(editor(busy), edit(None, None, Some("beta"), None)),
            Err(Status::Busy)
        ));
        let setup = AssistantAutomationRow {
            kind: AssistantAutomationKind::SetupHealth,
            url: None,
            term: None,
            notify_changes: None,
            ..watch()
        };
        assert!(take(editor(setup), edit(None, None, Some("beta"), None)).is_err());
    }

    #[test]
    fn a_started_interval_keeps_its_first_check_but_cannot_move_it_into_the_past() {
        let moved = |first_due, expires_at| AssistantAutomationTiming::Interval {
            first_due: at(first_due),
            time_zone: "UTC".into(),
            seconds: 600,
            max_runs: 9,
            expires_at: at(expires_at),
        };
        let preview = |timing| reviewed(editor(watch()), edit(Some(timing), None, None, None));
        assert!(preview(moved(50, 9_000)).is_some());
        assert!(preview(moved(60, 9_000)).is_none());
        assert!(preview(moved(700, 9_000)).is_some());
        assert!(preview(moved(700, 10_001)).is_none());
    }

    #[test]
    fn reminder_access_never_creates_research_and_kinds_keep_their_timing() {
        let research = |timing: AssistantAutomationTiming| Step::CreateResearch {
            index: 1,
            id: "new".into(),
            url: "https://example.org/".into(),
            term: "release".into(),
            timing: timing.into(),
            notify_changes: true,
        };
        let reminder = |timing: AssistantAutomationTiming| Step::CreateReminder {
            index: 1,
            id: "new".into(),
            timing: timing.into(),
        };
        let once = || AssistantAutomationTiming::Once {
            due_at: at(500),
            time_zone: "UTC".into(),
            expires_at: at(600),
        };
        let later = || AssistantAutomationTiming::Interval {
            first_due: at(500),
            time_zone: "UTC".into(),
            seconds: 600,
            max_runs: 8,
            expires_at: at(9_000),
        };
        assert!(matches!(
            take(note_page(access(true, false), None), research(later())),
            Err(Status::Denied)
        ));
        assert!(reviewed(note_page(access(false, true), None), research(later())).is_some());
        assert!(reviewed(note_page(access(true, true), None), research(once())).is_none());
        assert!(reviewed(note_page(access(true, true), None), reminder(once())).is_some());
        assert!(reviewed(note_page(access(true, true), None), reminder(later())).is_none());
        assert!(matches!(
            take(note_page(access(false, true), None), reminder(once())),
            Err(Status::Denied)
        ));
    }

    #[test]
    fn weekdays_are_sent_once_and_from_monday() {
        let calendar = |date: &str| {
            AssistantAutomationTiming::try_from(MobileAutomationTiming::Calendar {
                time_zone: "UTC".into(),
                rule: MobileAutomationRule::Weekdays {
                    days: vec![
                        MobileWeekday::Sunday,
                        MobileWeekday::Monday,
                        MobileWeekday::Sunday,
                    ],
                },
                wall_minute: 420,
                end: MobileAutomationEnd::Until { date: date.into() },
                jitter_seconds: 0,
                starts_at: text(0),
                expires_at: text(9_000),
            })
        };
        assert!(matches!(
            calendar("1970-01-05"),
            Ok(AssistantAutomationTiming::Calendar { recurrence, .. })
                if matches!(&recurrence.rule, AssistantRecurrenceRule::Weekdays { days }
                    if *days == [AssistantWeekday::Monday, AssistantWeekday::Sunday])
        ));
        assert!(calendar("1970-02-30").is_err());
    }

    #[test]
    fn an_expired_schedule_resumes_only_with_a_new_end() {
        use AssistantAutomationStatus as State;
        let again = |expires_at: Option<i64>| Step::Resume {
            index: 0,
            expires_at: expires_at.map(text),
        };
        let paused = || editor(halted(State::Paused));
        let expired = || editor(halted(State::Expired));
        assert!(reviewed(paused(), again(None)).is_some());
        assert!(matches!(take(expired(), again(None)), Err(Status::Denied)));
        assert!(reviewed(expired(), again(Some(9_500))).is_some());
        assert!(take(expired(), again(Some(100))).is_err());
        assert!(take(expired(), again(Some(10_001))).is_err());
        let ended = AssistantAutomationRow {
            timing: AssistantAutomationTiming::Interval {
                first_due: at(10),
                time_zone: "UTC".into(),
                seconds: 600,
                max_runs: 8,
                expires_at: at(100),
            },
            ..halted(State::Paused)
        };
        assert!(take(editor(ended), again(None)).is_err());
        assert!(matches!(
            take(editor(watch()), again(None)),
            Err(Status::Denied)
        ));
        let busy = AssistantAutomationRow {
            busy: true,
            ..halted(State::Paused)
        };
        assert!(matches!(take(editor(busy), again(None)), Err(Status::Busy)));
    }

    #[test]
    fn a_research_review_must_show_the_exact_network_use() {
        let page = "https://example.org/news";
        let resume = Draft {
            change: AssistantAutomationChange::Resume {
                id: "watch".into(),
                expected: 4,
                expires_at: None,
            },
            before: Some(halted(AssistantAutomationStatus::Paused)),
        };
        assert!(!disclosed(&resume, None, None));
        assert!(!disclosed(&resume, Some("text"), None));
        let shown = |url: &str, interval, end| {
            let research = egress(url, interval, end);
            disclosed(&resume, None, Some(&research))
        };
        assert!(shown(page, Some(600), 9_000));
        assert!(!shown("https://example.org/other", Some(600), 9_000));
        assert!(!shown(page, None, 9_000));
        assert!(!shown(page, Some(600), 9_001));
        let reminder = |source| Draft {
            change: AssistantAutomationChange::Edit {
                id: "watch".into(),
                expected: 4,
                edit: AssistantAutomationEdit {
                    timing: None,
                    source,
                    url: None,
                    term: None,
                    notify_changes: None,
                },
            },
            before: Some(AssistantAutomationRow {
                kind: AssistantAutomationKind::Reminder,
                ..watch()
            }),
        };
        let source = || {
            Some(AssistantAutomationSource {
                note: "other".into(),
                revision: 5,
            })
        };
        assert!(!disclosed(&reminder(source()), None, None));
        assert!(disclosed(&reminder(source()), Some("text"), None));
        assert!(disclosed(&reminder(None), None, None));
        assert!(!disclosed(
            &reminder(None),
            None,
            Some(&egress(page, Some(600), 9_000))
        ));
    }

    #[test]
    fn an_extra_run_is_offered_only_for_a_waiting_repeating_schedule() {
        use AssistantAutomationKind as Kind;
        let offered = |row: &AssistantAutomationRow| runnable(row, &access(true, true), at(100));
        assert!(offered(&watch()));
        assert!(!offered(&AssistantAutomationRow {
            busy: true,
            ..watch()
        }));
        for status in [
            AssistantAutomationStatus::Paused,
            AssistantAutomationStatus::Expired,
            AssistantAutomationStatus::Revoked,
        ] {
            assert!(!offered(&halted(status)));
        }
        for next_due in [None, Some(at(100)), Some(at(60))] {
            assert!(!offered(&AssistantAutomationRow {
                next_due,
                ..watch()
            }));
        }
        assert!(!offered(&AssistantAutomationRow {
            timing: AssistantAutomationTiming::Once {
                due_at: at(650),
                time_zone: "UTC".into(),
                expires_at: at(9_000),
            },
            ..watch()
        }));
        // An old page never offers a run after the end of the approval.
        assert!(!runnable(&watch(), &access(true, true), at(9_000)));
        for (kind, research) in [
            (Kind::Research, true),
            (Kind::Survey, true),
            (Kind::Reminder, false),
            (Kind::Briefing, false),
        ] {
            let row = AssistantAutomationRow { kind, ..watch() };
            assert!(runnable(&row, &access(!research, research), at(100)));
            assert!(!runnable(&row, &access(research, !research), at(100)));
        }
    }

    #[test]
    fn every_retry_of_an_extra_run_names_the_same_request() {
        let named = |row| {
            reviewed(editor(row), Step::RunNow { index: 0 }).and_then(|draft| match draft.change {
                AssistantAutomationChange::RunNow {
                    id,
                    expected,
                    request,
                } => Some((id, expected, request)),
                _ => None,
            })
        };
        let first = named(watch());
        assert_eq!(first, Some(("watch".into(), 4, "run-4".into())));
        assert_eq!(named(watch()), first);
        let later = AssistantAutomationRow {
            revision: 6,
            ..watch()
        };
        assert_eq!(named(later).map(|run| run.2), Some("run-6".into()));
        let busy = AssistantAutomationRow {
            busy: true,
            ..watch()
        };
        assert!(matches!(
            take(editor(busy), Step::RunNow { index: 0 }),
            Err(Status::Busy)
        ));
        assert!(matches!(
            take(
                editor(halted(AssistantAutomationStatus::Paused)),
                Step::RunNow { index: 0 }
            ),
            Err(Status::Denied)
        ));
        assert!(matches!(
            take(editor(watch()), Step::RunNow { index: 1 }),
            Err(Status::RefreshRequired)
        ));
    }

    fn run_now(kind: AssistantAutomationKind) -> Draft {
        Draft {
            change: AssistantAutomationChange::RunNow {
                id: "watch".into(),
                expected: 4,
                request: run_request(4),
            },
            before: Some(AssistantAutomationRow { kind, ..watch() }),
        }
    }

    #[test]
    fn an_extra_run_shows_its_message_or_its_exact_network_use() {
        use AssistantAutomationKind as Kind;
        let page = "https://example.org/news";
        let used = egress(page, Some(600), 9_000);
        let reminder = run_now(Kind::Reminder);
        assert!(!disclosed(&reminder, None, None));
        assert!(!disclosed(&reminder, Some("text"), Some(&used)));
        assert!(disclosed(&reminder, Some("text"), None));
        let research = run_now(Kind::Research);
        assert!(!disclosed(&research, None, None));
        assert!(!disclosed(&research, Some("text"), Some(&used)));
        for other in [
            egress("https://example.org/other", Some(600), 9_000),
            egress(page, None, 9_000),
            egress(page, Some(600), 9_001),
        ] {
            assert!(!disclosed(&research, None, Some(&other)));
        }
        assert!(disclosed(&research, None, Some(&used)));
        for kind in [Kind::Survey, Kind::Briefing] {
            assert!(disclosed(&run_now(kind), None, None));
            assert!(!disclosed(&run_now(kind), Some("text"), None));
            assert!(!disclosed(&run_now(kind), None, Some(&used)));
        }
        let unknown = Draft {
            before: None,
            ..run_now(Kind::Survey)
        };
        assert!(!disclosed(&unknown, None, None));
        assert!(matches!(
            describe(&research),
            Ok(MobileAutomationChange::RunNow { row }) if row.id == "watch"
        ));
    }

    #[test]
    fn a_failed_confirmation_of_an_extra_run_is_never_a_refusal() {
        use MobileRunNowState as Run;
        let preview = |status| run_now_state(false, status);
        let apply = |status| run_now_state(true, status);
        for status in [Status::Unsupported, Status::Unavailable, Status::Denied] {
            assert!(matches!(preview(status), Some(Run::Unavailable)));
        }
        for status in [Status::Unconfirmed, Status::Denied, Status::Busy] {
            assert!(matches!(apply(status), Some(Run::Unconfirmed)));
        }
        for status in [Status::Busy, Status::Revoked, Status::RefreshRequired] {
            assert!(preview(status).is_none());
        }
        for status in [
            Status::Unsupported,
            Status::Unavailable,
            Status::Revoked,
            Status::RefreshRequired,
        ] {
            assert!(apply(status).is_none());
        }
    }

    #[test]
    fn an_unconfirmed_extra_run_is_answered_only_by_the_identical_confirmation() {
        let confirm = |change| Automation::Apply {
            change: Box::new(change),
            review: "cd".repeat(32),
            review_until: at(190),
            unconfirmed: false,
        };
        let run = RunRequest::of(&confirm(run_now(AssistantAutomationKind::Research).change));
        assert!(run.as_ref().is_some_and(|run| run.schedule == "watch"));
        let again = run.and_then(|run| run.again);
        assert!(again.is_some_and(|bound| matches!(
            take(bound, Step::Confirm),
            Ok(Action::Automation(Automation::Apply { change, review, review_until, unconfirmed: true }))
                if *change == run_now(AssistantAutomationKind::Research).change
                    && review == "cd".repeat(32)
                    && review_until == at(190)
        )));
        let again = RunRequest::of(&confirm(run_now(AssistantAutomationKind::Research).change))
            .and_then(|run| run.again);
        assert!(again.is_some_and(|bound| take(bound, Step::RunNow { index: 0 }).is_err()));
        let preview = Automation::Preview(Box::new(run_now(AssistantAutomationKind::Research)));
        assert!(RunRequest::of(&preview).is_some_and(|run| run.again.is_none()));
        let other = AssistantAutomationChange::Resume {
            id: "watch".into(),
            expected: 4,
            expires_at: None,
        };
        assert!(RunRequest::of(&confirm(other)).is_none());
        assert!(RunRequest::of(&Automation::Page { offset: 0 }).is_none());
    }

    #[test]
    fn a_retry_that_never_left_the_phone_keeps_the_extra_run_unconfirmed() {
        let request = |unconfirmed| {
            RunRequest::of(&Automation::Apply {
                change: Box::new(run_now(AssistantAutomationKind::Research).change),
                review: "cd".repeat(32),
                review_until: at(190),
                unconfirmed,
            })
        };
        let failed =
            |unconfirmed, status, left| request(unconfirmed).map(|run| run.failed(status, left));
        for status in [
            Status::Unavailable,
            Status::Unsupported,
            Status::RefreshRequired,
            Status::Unconfirmed,
            Status::Denied,
            Status::Busy,
        ] {
            let Some(Ok((lifetime, View::Automation { view }, Some(next)))) =
                failed(true, status, Some(7_000))
            else {
                panic!("the identical confirmation must stay possible");
            };
            assert_eq!(lifetime, 7_000);
            assert!(matches!(
                *view,
                MobileAutomationView::RunNow {
                    state: MobileRunNowState::Unconfirmed,
                    ..
                }
            ));
            assert!(matches!(
                take(next, Step::Confirm),
                Ok(Action::Automation(Automation::Apply { change, review, review_until, unconfirmed: true }))
                    if *change == run_now(AssistantAutomationKind::Research).change
                        && review == "cd".repeat(32)
                        && review_until == at(190)
            ));
            assert!(matches!(
                failed(true, status, None),
                Some(Err(Status::Unconfirmed))
            ));
        }
        assert!(matches!(
            failed(true, Status::Revoked, Some(7_000)),
            Some(Err(Status::Unconfirmed))
        ));
        // The first confirmation was not sent, so nothing is open.
        assert!(matches!(
            failed(false, Status::Unavailable, Some(7_000)),
            Some(Err(Status::Unavailable))
        ));
        assert!(matches!(
            failed(false, Status::Revoked, Some(7_000)),
            Some(Err(Status::Revoked))
        ));
    }

    #[test]
    fn an_open_run_can_still_get_the_answer_about_a_website() {
        let waiting = || {
            editor(AssistantAutomationRow {
                kind: AssistantAutomationKind::Survey,
                busy: true,
                can_edit: false,
                pending_domains: vec!["example.org".into()],
                ..watch()
            })
        };
        let decide = |host: &str| Step::DecideWebsite {
            index: 0,
            host: host.into(),
            allow: true,
        };
        assert!(
            reviewed(waiting(), decide("example.org")).is_some_and(|draft| matches!(
                &draft.change,
                AssistantAutomationChange::DecideDomain { expected: 4, host, allow: true, .. }
                    if host == "example.org"
            ))
        );
        assert!(matches!(
            take(waiting(), decide("example.com")),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            take(waiting(), edit(None, None, Some("beta"), None)),
            Err(Status::Busy)
        ));
    }

    #[test]
    fn opening_the_editor_keeps_the_list_for_an_older_server() {
        assert!(matches!(
            take(rows(false, Kind::Reminder), Step::Open),
            Ok(Action::Automation(Automation::Open(list))) if list.rows.len() == 1
        ));
        assert!(take(rows(false, Kind::Reminder), Step::Confirm).is_err());
        let Bound::Rows(list) = rows(false, Kind::Reminder) else {
            return;
        };
        assert!(matches!(
            listed(&list, Some(Status::Denied)),
            View::Schedules {
                rows,
                writable: true,
                editor: Some(Status::Denied),
                ..
            } if rows.len() == 1 && rows[0].can_pause
        ));
        assert!(matches!(
            listed(&list, None),
            View::Schedules { editor: None, .. }
        ));
    }

    #[test]
    fn a_chosen_note_changes_only_the_source_and_each_note_page_keeps_its_purpose() {
        let draft = reviewed(
            note_page(access(true, true), Some(watch())),
            Step::UseNote { index: 1 },
        );
        assert!(draft.is_some_and(|draft| {
            draft.before.is_some()
                && matches!(
                    &draft.change,
                    AssistantAutomationChange::Edit { expected: 4, edit, .. }
                        if edit.source.as_ref().is_some_and(|source| {
                            source.note == "other" && source.revision == 5
                        }) && edit.timing.is_none()
                            && edit.url.is_none()
                            && edit.term.is_none()
                            && edit.notify_changes.is_none()
                )
        }));
        assert!(matches!(
            take(
                note_page(access(true, true), Some(watch())),
                Step::UseNote { index: 0 }
            ),
            Err(Status::Denied)
        ));
        assert!(matches!(
            take(
                note_page(access(true, true), None),
                Step::UseNote { index: 0 }
            ),
            Err(Status::RefreshRequired)
        ));
        let reminder = || Command::PreviewReminder {
            index: 0,
            id: "new".into(),
            due_at: text(500),
            time_zone: "UTC".into(),
            expires_at: text(600),
        };
        assert!(matches!(
            note_page(access(true, true), None).action(reminder()),
            Err(Status::RefreshRequired)
        ));
        let first = |editing| Bound::Notes {
            choices: vec![("reason".into(), 2)],
            next: None,
            checked: at(100),
            expires: at(10_000),
            editing,
        };
        assert!(matches!(
            first(None).action(reminder()),
            Ok(Action::Scheduling(..))
        ));
        assert!(matches!(
            take(first(None), Step::UseNote { index: 0 }),
            Err(Status::RefreshRequired)
        ));
    }
}
