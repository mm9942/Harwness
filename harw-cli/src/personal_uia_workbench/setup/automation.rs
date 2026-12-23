//! Reviewed reminders and research watches of an enrolled device. Every
//! change is staged on the private notebook instance opened for this visit.
//! A preview or failed guard discards that instance. The two local rights are
//! independent, and each research change is checked against the current
//! egress policy again. Completed runs are readable with either right, and one
//! measured run can be kept as a note where the notebook share is writable.

mod runs;

use super::super::{
    RejectedChange,
    research::{self, pipeline},
};
use crate::{
    personal_uia_policy,
    personal_uia_provision::{STORE, open_private},
};
use harw_knowledge::workbench::assistant::{Author, NoteRef, Notebook};
use harw_ops::workbench::agenda::{
    Action as Task, Binding, Delta, Entry, MAX_ACTIVE, MAX_OCCURRENCES, MAX_REMINDER_BYTES,
    MAX_WEB_PER_DAY, Plan, Question, Recurrence, RecurrenceEnd, RecurrenceRule, RunRefusal, Status,
};
use harw_protocol::uia::{
    ASSISTANT_AUTOMATION_PAGE as PAGE, ASSISTANT_DOMAIN_REVIEW_SECS,
    ASSISTANT_OCCURRENCE_PREVIEW as PREVIEW, AssistantAutomationAccess as Access,
    AssistantAutomationAction as Action, AssistantAutomationChange as Change,
    AssistantAutomationEdit, AssistantAutomationKind as Kind, AssistantAutomationReply,
    AssistantAutomationRequest, AssistantAutomationResult as Reply, AssistantAutomationRow as Row,
    AssistantAutomationSource, AssistantAutomationStatus as Label,
    AssistantAutomationTiming as Timing, AssistantRecurrence, AssistantRecurrenceEnd,
    AssistantRecurrenceRule, AssistantResearchEgress, AssistantResearchMethod,
    AssistantWeekday as Weekday,
};
use harw_session_host::{
    AssistantAdmission, AssistantAutomationProvider, AssistantNotebookWitness, HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp, civil::Time, tz::TimeZone};
use std::num::NonZeroU16;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::{
    Fleet, Opened, Snapshot, Source, State, Witness, notebook,
    scheduling::{busy, occupied},
    standing_approval,
};

type Projection = (AssistantAutomationReply, Box<dyn AssistantNotebookWitness>);

const DAY_SECS: u32 = 86_400;
/// Checks of one research schedule and model calls of one recurring wake, as
/// in the calendar engine.
const MAX_CHECKS: usize = 64;
/// Interval of a one-run probe. It never reaches a stored plan.
const PROBE_SECS: u32 = 300;
/// Longest approval that the calendar engine accepts.
const HORIZON: SignedDuration = SignedDuration::from_hours(366 * 24);
/// Days counted from Monday, like the ISO numbers of the engine.
const WEEK: [Weekday; 7] = [
    Weekday::Monday,
    Weekday::Tuesday,
    Weekday::Wednesday,
    Weekday::Thursday,
    Weekday::Friday,
    Weekday::Saturday,
    Weekday::Sunday,
];

impl AssistantAutomationProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantAutomationRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self.0.get(admission.instance()).ok_or(HostError::Revoked)?;
        let opened = source.open(
            record,
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        )?;
        source.automation(opened, record, request, admission.expires_at(), attached)
    }
}

/// Neither right implies the other. Local checks belong to the reminders.
fn manages(access: &Access, action: &Task) -> bool {
    match action {
        Task::Research { .. } | Task::Survey { .. } => access.research,
        _ => access.reminders,
    }
}

/// What the rights exclude before any schedule is read. An edit, a resume or
/// a requested run does not name its kind, so that is checked against the
/// stored row.
fn permitted(access: &Access, change: &Change) -> bool {
    match change {
        Change::CreateReminder { .. } => access.reminders,
        Change::CreateResearch { .. } | Change::DecideDomain { .. } => access.research,
        Change::Edit { edit, .. } if edit.url.is_some() || edit.term.is_some() => access.research,
        Change::Edit { .. } | Change::Resume { .. } | Change::RunNow { .. } => {
            access.reminders || access.research
        }
    }
}

/// The smallest instant after `now`. A date that is due right now has passed.
fn after(now: Timestamp) -> Option<Timestamp> {
    now.checked_add(SignedDuration::from_nanos(1)).ok()
}

fn engine_rule(wire: &AssistantRecurrence) -> Option<Recurrence> {
    let hour = i8::try_from(wire.wall_minute / 60).ok()?;
    let minute = i8::try_from(wire.wall_minute % 60).ok()?;
    Some(Recurrence {
        rule: match &wire.rule {
            AssistantRecurrenceRule::Daily {} => RecurrenceRule::Daily {},
            AssistantRecurrenceRule::Weekdays { days } => RecurrenceRule::Weekly {
                weekdays: (1_u8..)
                    .zip(WEEK)
                    .filter(|(_, day)| days.contains(day))
                    .map(|(number, _)| number)
                    .collect(),
            },
            AssistantRecurrenceRule::MonthDay { day } => RecurrenceRule::Monthly { day: *day },
        },
        wall_time: Time::new(hour, minute, 0, 0).ok()?,
        timezone: wire.time_zone.clone(),
        end: match wire.end {
            AssistantRecurrenceEnd::Until { date } => RecurrenceEnd::Until { date },
            AssistantRecurrenceEnd::Count { runs } => RecurrenceEnd::Count { runs },
        },
        jitter_seconds: wire.jitter_seconds,
    })
}

/// A local rule may name a last day long after its approval. The wire form
/// allows one day more than the approval, which has the same occurrences.
fn wire_rule(rule: &Recurrence, expires_at: Timestamp) -> Option<AssistantRecurrence> {
    let minute = i16::from(rule.wall_time.hour()) * 60 + i16::from(rule.wall_time.minute());
    Some(AssistantRecurrence {
        time_zone: rule.timezone.clone(),
        rule: match &rule.rule {
            RecurrenceRule::Daily {} => AssistantRecurrenceRule::Daily {},
            RecurrenceRule::Weekly { weekdays } => AssistantRecurrenceRule::Weekdays {
                days: (1_u8..)
                    .zip(WEEK)
                    .filter(|(number, _)| weekdays.contains(number))
                    .map(|(_, day)| day)
                    .collect(),
            },
            RecurrenceRule::Monthly { day } => AssistantRecurrenceRule::MonthDay { day: *day },
        },
        wall_minute: u16::try_from(minute).ok()?,
        end: match rule.end {
            RecurrenceEnd::Until { date } => AssistantRecurrenceEnd::Until {
                date: date.min(
                    TimeZone::UTC
                        .to_datetime(expires_at)
                        .date()
                        .tomorrow()
                        .ok()?,
                ),
            },
            RecurrenceEnd::Count { runs } => AssistantRecurrenceEnd::Count { runs },
        },
        jitter_seconds: rule.jitter_seconds,
    })
}

/// Fixed distance and total number of runs, without a calendar rule.
fn interval(plan: &Plan) -> Option<(u32, u16)> {
    match &plan.action {
        Task::SetupHealth {
            interval_seconds,
            max_runs,
            ..
        }
        | Task::Research {
            source_turn: None,
            interval_seconds,
            max_runs,
            ..
        } if plan.recurrence.is_none() => Some((*interval_seconds, *max_runs)),
        _ => None,
    }
}

fn timing(plan: &Plan) -> Option<Timing> {
    let expires_at = plan.expires_at;
    if let Some(rule) = &plan.recurrence {
        return Some(Timing::Calendar {
            recurrence: wire_rule(rule, expires_at)?,
            starts_at: plan.due_at,
            expires_at,
        });
    }
    let time_zone = plan.timezone.clone();
    Some(match interval(plan) {
        Some((seconds, max_runs)) => Timing::Interval {
            first_due: plan.due_at,
            time_zone,
            seconds,
            max_runs,
            expires_at,
        },
        None => Timing::Once {
            due_at: plan.due_at,
            time_zone,
            expires_at,
        },
    })
}

/// First slot of the original anchor after `now`.
fn slot(anchor: Timestamp, now: Timestamp, seconds: u32) -> Option<Timestamp> {
    let interval = i64::from(seconds);
    let passed = now
        .duration_since(anchor)
        .as_secs()
        .checked_div(interval)?
        .checked_add(1)?;
    anchor
        .checked_add(SignedDuration::from_secs(interval.checked_mul(passed)?))
        .ok()
}

/// The real run of a nominal calendar date, including its bounded delay.
fn delayed(plan: &Plan, anchor: Timestamp) -> Timestamp {
    Plan {
        due_at: anchor,
        ..plan.clone()
    }
    .first_due()
}

/// Dates that can still run, starting with exactly `anchor`. The engine only
/// lists complete series of at least two dates.
fn nominal(rule: &Recurrence, anchor: Timestamp, completed: usize) -> Option<Vec<Timestamp>> {
    let limit = match rule.end {
        RecurrenceEnd::Count { runs } => usize::from(runs).checked_sub(completed)?,
        RecurrenceEnd::Until { .. } => MAX_OCCURRENCES + 1,
    };
    let mut dates = Vec::new();
    let mut from = anchor;
    while dates.len() < limit {
        let Ok(at) = rule.first(from) else { break };
        from = at.checked_add(SignedDuration::from_secs(1)).ok()?;
        dates.push(at);
    }
    (dates.first() == Some(&anchor) && dates.len() <= MAX_OCCURRENCES).then_some(dates)
}

/// Number of planned checks. Only a research rule stores it.
fn budget(plan: &mut Plan, runs: usize) -> Option<()> {
    if plan.recurrence.is_some()
        && let Task::Research { max_runs, .. } = &mut plan.action
    {
        *max_runs = u16::try_from(runs).ok()?;
    }
    Some(())
}

/// What a schedule still does after the check.
struct Course {
    /// Nominal date of the next run. A delay or a snooze only moves the run.
    anchor: Timestamp,
    /// Real times of the next runs, never empty.
    next: Vec<Timestamp>,
    /// Runs left, including the next one.
    left: usize,
    /// Completed and remaining runs together.
    total: usize,
}

/// `kept` is the stored nominal and real date of a run that is still ahead.
fn upcoming(
    plan: &Plan,
    kept: Option<(Timestamp, Timestamp)>,
    now: Timestamp,
) -> Option<(Timestamp, Timestamp)> {
    if kept.is_some() {
        return kept;
    }
    if plan.due_at > now {
        return Some((plan.due_at, plan.first_due()));
    }
    // Missed dates are never caught up one by one.
    if let Some(rule) = &plan.recurrence {
        let anchor = rule.first(after(now)?).ok()?;
        return Some((anchor, delayed(plan, anchor)));
    }
    let at = slot(plan.due_at, now, interval(plan)?.0)?;
    Some((at, at))
}

/// `Plan::validate` describes a new schedule: It refuses an old first date
/// and counts from there. A copy that starts with the remaining dates applies
/// the same limits to a schedule that has already run.
fn course(
    plan: &Plan,
    kept: Option<(Timestamp, Timestamp)>,
    completed: usize,
    notes: &Notebook,
    now: Timestamp,
    limit: Timestamp,
) -> Option<Course> {
    let (anchor, first) = upcoming(plan, kept, now)?;
    if first <= now || first >= plan.expires_at {
        return None;
    }
    let mut probe = plan.clone();
    let mut next = vec![first];
    let (left, total) = if let Some(rule) = &plan.recurrence {
        let dates = nominal(rule, anchor, completed)?;
        let total = completed.checked_add(dates.len())?;
        if total > MAX_OCCURRENCES
            || ((plan.research() || plan.thinks() || plan.surveys()) && total > MAX_CHECKS)
        {
            return None;
        }
        // A delayed or snoozed run keeps a nominal date that has passed.
        let ahead = dates
            .iter()
            .copied()
            .filter(|at| *at > now)
            .collect::<Vec<_>>();
        probe.due_at = ahead.first().copied().unwrap_or(first);
        if ahead.len() >= 2 {
            if let Some(Recurrence {
                end: RecurrenceEnd::Count { runs },
                ..
            }) = &mut probe.recurrence
            {
                *runs = u16::try_from(ahead.len()).ok()?;
            }
            budget(&mut probe, ahead.len())?;
        } else {
            let last = dates
                .last()?
                .checked_add(SignedDuration::from_secs(i64::from(rule.jitter_seconds)))
                .ok()?;
            if plan.quiet_until(last).unwrap_or(last) >= plan.expires_at {
                return None;
            }
            probe.recurrence = None;
            if let Task::Research {
                interval_seconds,
                max_runs,
                ..
            } = &mut probe.action
            {
                *interval_seconds = PROBE_SECS;
                *max_runs = 2;
            }
        }
        // Dates before a snoozed run are merged into it.
        next.extend(
            dates
                .iter()
                .skip(1)
                .filter(|at| **at > first)
                .take(PREVIEW.saturating_sub(1))
                .map(|at| delayed(plan, *at)),
        );
        (dates.len(), total)
    } else if let Some((seconds, runs)) = interval(plan) {
        let left = usize::from(runs)
            .checked_sub(completed)
            .filter(|left| *left > 0)?;
        probe.due_at = first;
        if let Task::SetupHealth { max_runs, .. } | Task::Research { max_runs, .. } =
            &mut probe.action
        {
            *max_runs = u16::try_from(left.max(2)).ok()?;
        }
        let step = SignedDuration::from_secs(i64::from(seconds));
        next.extend(
            std::iter::successors(first.checked_add(step).ok(), |at| at.checked_add(step).ok())
                .take(left.min(PREVIEW).saturating_sub(1)),
        );
        (left, usize::from(runs))
    } else {
        probe.due_at = first;
        (1, completed.checked_add(1)?)
    };
    probe.validate(notes, now, limit).ok()?;
    next.retain(|at| *at < plan.expires_at);
    Some(Course {
        anchor,
        next,
        left,
        total,
    })
}

/// The stored next run, if it is still ahead. This keeps a snooze.
fn kept(entry: &Entry, now: Timestamp) -> Option<(Timestamp, Timestamp)> {
    let due = entry
        .next_due
        .filter(|due| *due > now && entry.status.active() && now < entry.plan.expires_at)?;
    Some((entry.anchor.unwrap_or(due), due))
}

/// Put requested dates into the plan. `stored` is the first date of the same
/// interval schedule, the only one that may have passed.
fn retime(
    plan: &mut Plan,
    timing: &Timing,
    stored: Option<Timestamp>,
    now: Timestamp,
) -> Option<()> {
    match (timing, &mut plan.action) {
        (
            Timing::Once {
                due_at, time_zone, ..
            },
            Task::Reminder,
        ) if *due_at > now => {
            plan.due_at = *due_at;
            plan.timezone.clone_from(time_zone);
            plan.recurrence = None;
        }
        (
            Timing::Interval {
                first_due,
                time_zone,
                seconds,
                max_runs: runs,
                ..
            },
            Task::Research {
                source_turn: None,
                interval_seconds,
                max_runs,
                ..
            },
        ) if *first_due > now || stored == Some(*first_due) => {
            *interval_seconds = *seconds;
            *max_runs = *runs;
            plan.due_at = *first_due;
            plan.timezone.clone_from(time_zone);
            plan.recurrence = None;
        }
        (
            Timing::Calendar {
                recurrence,
                starts_at,
                ..
            },
            action,
        ) => {
            match action {
                Task::Reminder if recurrence.jitter_seconds == 0 => {}
                Task::Research {
                    source_turn: None,
                    interval_seconds,
                    ..
                } => *interval_seconds = 0,
                _ => return None,
            }
            let rule = engine_rule(recurrence)?;
            plan.due_at = rule.first((*starts_at).max(after(now)?)).ok()?;
            plan.timezone.clone_from(&rule.timezone);
            plan.recurrence = Some(rule);
        }
        _ => return None,
    }
    plan.expires_at = timing.expires_at();
    Some(())
}

/// The plan and dates after a resume, without any change to the entry. None
/// if nothing could run, or if an expired schedule names no new end.
fn resumed(
    entry: &Entry,
    end: Option<Timestamp>,
    notes: &Notebook,
    now: Timestamp,
    limit: Timestamp,
) -> Option<(Plan, Course)> {
    let expired =
        entry.status == Status::Expired || (entry.status.active() && now >= entry.plan.expires_at);
    if !(expired || entry.status == Status::Paused) || (expired && end.is_none()) {
        return None;
    }
    let mut plan = entry.plan.clone();
    match (&plan.action, end) {
        (
            Task::Research {
                source_turn: Some(_),
                ..
            },
            _,
        ) => return None,
        (Task::Reminder | Task::Research { .. }, Some(end)) if end > now && end <= limit => {
            plan.expires_at = end;
        }
        // The approval of a local check, an anniversary or a wake has its own
        // end.
        (_, Some(_)) => return None,
        (_, None) => {}
    }
    let kept = kept(entry, now);
    let completed = entry.runs.len();
    let zone = match (&plan.recurrence, end) {
        (
            Some(Recurrence {
                end: RecurrenceEnd::Until { .. },
                timezone,
                ..
            }),
            Some(_),
        ) => TimeZone::get(timezone).ok()?,
        _ => {
            let course = course(&plan, kept, completed, notes, now, limit)?;
            return Some((plan, course));
        }
    };
    // The approval must end after the last date, so the rule may have to stop
    // one or two days before the new end.
    let mut last = zone.to_datetime(plan.expires_at).date();
    for _ in 0..3 {
        if let Some(rule) = &mut plan.recurrence {
            rule.end = RecurrenceEnd::Until { date: last };
        }
        if let Some(course) = course(&plan, kept, completed, notes, now, limit) {
            budget(&mut plan, course.total)?;
            return Some((plan, course));
        }
        last = last.yesterday().ok()?;
    }
    None
}

fn crowded(state: &State) -> bool {
    state
        .agenda
        .entries
        .iter()
        .filter(|row| row.status.active())
        .count()
        >= MAX_ACTIVE
}

/// Whether some resume could be accepted. If the stored end is not usable,
/// this tries a few near and late ones: A rule with a last date must not grow
/// too long, one with a number of runs needs room for all of them, and quiet
/// hours exclude part of each day.
fn resumable(state: &State, entry: &Entry, now: Timestamp, limit: Timestamp) -> bool {
    if !entry.status.active() && crowded(state) {
        return false;
    }
    let possible = |end| resumed(entry, end, &state.notes, now, limit).is_some();
    if possible(None) {
        return true;
    }
    let first = match &entry.plan.recurrence {
        Some(rule) => after(now).and_then(|from| {
            Recurrence {
                end: RecurrenceEnd::Count { runs: 2 },
                ..rule.clone()
            }
            .first(from)
            .ok()
        }),
        None => interval(&entry.plan)
            .and_then(|(seconds, _)| slot(entry.plan.due_at.min(now), now, seconds)),
    };
    let Some(latest) = now.checked_add(HORIZON).ok().map(|end| end.min(limit)) else {
        return false;
    };
    first.is_some_and(|first| {
        [0, 6, 12, 18].into_iter().any(|hours| {
            let near = first.checked_add(SignedDuration::from_hours(48 + hours));
            let late = latest.checked_sub(SignedDuration::from_hours(hours));
            near.is_ok_and(|end| possible(Some(end.min(latest))))
                || late.is_ok_and(|end| possible(Some(end)))
        })
    })
}

fn row(
    state: &State,
    entry: &Entry,
    access: &Access,
    now: Timestamp,
    limit: Timestamp,
) -> Result<Row, HostError> {
    let plan = &entry.plan;
    // The scheduler stores the end only with its next pass.
    let over = entry.status.active() && now >= plan.expires_at;
    let status = match entry.status {
        _ if over => Label::Expired,
        Status::Scheduled => Label::Scheduled,
        Status::Paused => Label::Paused,
        Status::Cancelled => Label::Cancelled,
        Status::Finished => Label::Finished,
        Status::Expired => Label::Expired,
        Status::SourceChanged if entry.source_forgotten(&state.notes) => Label::SourceForgotten,
        Status::SourceChanged => Label::SourceChanged,
        Status::Revoked => Label::Revoked,
    };
    let (kind, editable, notify_changes) = match &plan.action {
        Task::Reminder => (Kind::Reminder, true, None),
        Task::PersonaAnniversary { .. } => (Kind::PersonaAnniversary, false, None),
        Task::SetupHealth { notify_changes, .. } => {
            (Kind::SetupHealth, false, Some(*notify_changes))
        }
        Task::Research {
            source_turn,
            notify_changes,
            ..
        } => (Kind::Research, source_turn.is_none(), Some(*notify_changes)),
        // Its approval names the model and the data, so only the owner's own
        // command can change it.
        Task::Briefing { .. } => (Kind::Briefing, false, None),
        Task::Reflect {
            about: Question::Goal { .. },
            ..
        } => (Kind::GoalRevisit, false, None),
        Task::Reflect { .. } => (Kind::Reflect, false, None),
        // Its approval names the search service, the model and the data.
        Task::Survey { only_changes, .. } => (Kind::Survey, false, Some(*only_changes)),
    };
    let (url, term) = match &plan.action {
        Task::Research { url, term, .. } => (Some(url.clone()), Some(term.clone())),
        _ => (None, None),
    };
    let busy = busy(entry);
    let controlled = manages(access, &plan.action) && !busy;
    let last = entry.runs.last();
    let note = plan.source.id.as_str();
    // A requested run waits for its answers like a regular one.
    let pending_domains = if status == Label::Scheduled && !occupied(entry) {
        state
            .agenda
            .pending_domains(&plan.id)
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    Ok(Row {
        id: plan.id.as_str().to_owned(),
        revision: entry.revision,
        kind,
        status,
        timing: timing(plan).ok_or(HostError::Revoked)?,
        // A requested run moves no regular date.
        next_due: entry.regular_due().filter(|_| status.active()),
        runs: u16::try_from(entry.runs.len()).map_err(|_| HostError::Revoked)?,
        last_run_at: last.map(|run| run.completed_at),
        last_change: last.and_then(|run| match run.delta {
            Some(Delta::Changed | Delta::Appeared | Delta::Removed) => Some(true),
            Some(Delta::Unchanged) => Some(false),
            _ => None,
        }),
        skipped: last
            .and_then(|run| run.occurrence)
            .map(|occurrence| occurrence.skipped),
        source: (!note.starts_with("setup-")).then(|| AssistantAutomationSource {
            note: note.to_owned(),
            revision: plan.source.revision,
        }),
        url,
        term,
        notify_changes,
        busy,
        can_edit: controlled
            && editable
            && status.active()
            && (status == Label::Paused || entry.next_due.is_some_and(|due| due > now)),
        can_resume: controlled && resumable(state, entry, now, limit),
        pending_domains,
    })
}

fn page(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    access: &Access,
    offset: u16,
    now: Timestamp,
    limit: Timestamp,
) -> Result<Reply, HostError> {
    let mut entries = state
        .agenda
        .entries
        .iter()
        .filter(|entry| &entry.binding == binding)
        .skip(usize::from(offset));
    let mut rows = Vec::new();
    for entry in entries.by_ref().take(PAGE) {
        if entry.approval != standing_approval(scope, binding, &entry.plan)? {
            return Err(HostError::Revoked);
        }
        rows.push(row(state, entry, access, now, limit)?);
    }
    Ok(Reply::Schedules {
        rows,
        next_offset: entries.next().is_some().then_some(offset + PAGE as u16),
    })
}

/// The exact note revision that may supply a text. The own schedule may use
/// the note already, any other active use protects it.
fn reviewed(
    state: &State,
    own: &WorkId,
    wanted: &AssistantAutomationSource,
    message: bool,
) -> Result<NoteRef, RejectedChange> {
    let key = WorkId::try_from_str(&wanted.note).map_err(|_| RejectedChange::Protected)?;
    let note = state.notes.get(&key).ok_or(RejectedChange::Conflict)?;
    if notebook::setup_note(note)
        || note.current.archived
        || !matches!(note.current.author, Author::Owner)
        || note.current.content.as_ref().is_none_or(|body| {
            body.title.is_some() || !body.tags.is_empty() || !body.checklist.is_empty()
        })
        || state
            .agenda
            .linked(&note.id)
            .any(|entry| &entry.plan.id != own)
    {
        return Err(RejectedChange::Protected);
    }
    let source = note
        .source()
        .filter(|source| source.revision == wanted.revision)
        .ok_or(RejectedChange::Conflict)?;
    let body = state
        .notes
        .resolve(&source)
        .ok_or(RejectedChange::Conflict)?;
    if body.text.trim().is_empty()
        || harw_memory::facts::redact(&body.text) != body.text
        || (message && body.text.len() > MAX_REMINDER_BYTES)
    {
        return Err(RejectedChange::Protected);
    }
    Ok(source)
}

/// Every research change is a new approval of its network use.
fn approved_source(action: &Task, authorize: &dyn Fn(&str) -> bool) -> bool {
    match action {
        Task::Research { url, term, .. } => {
            harw_memory::facts::redact(term) == *term && authorize(url)
        }
        _ => true,
    }
}

/// The network use as the owner approves it. None for other kinds.
fn egress(plan: &Plan, course: &Course) -> Result<Option<AssistantResearchEgress>, RejectedChange> {
    let Task::Research {
        url,
        interval_seconds,
        ..
    } = &plan.action
    else {
        return Ok(None);
    };
    let (interval_seconds, daily) = match &plan.recurrence {
        // A delayed run can fall on the day of the next one.
        Some(rule) => {
            let start = i64::from(rule.wall_time.hour()) * 3600
                + i64::from(rule.wall_time.minute()) * 60
                + i64::from(rule.jitter_seconds);
            (None, if start >= i64::from(DAY_SECS) { 2 } else { 1 })
        }
        None => (
            Some(*interval_seconds),
            DAY_SECS.div_ceil((*interval_seconds).max(1)),
        ),
    };
    let count = |value: usize| {
        u16::try_from(value)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or(RejectedChange::Protected)
    };
    let daily = usize::try_from(daily).map_err(|_| RejectedChange::Protected)?;
    Ok(Some(AssistantResearchEgress {
        url: url.clone(),
        method: AssistantResearchMethod::Get,
        interval_seconds,
        daily_requests: count(daily.min(course.left).min(MAX_WEB_PER_DAY))?,
        daily_limit: count(MAX_WEB_PER_DAY)?,
        ends_at: plan.expires_at,
    }))
}

struct Staged {
    row: Row,
    /// The stored notebook has this change already. Nothing is saved again.
    replay: bool,
    next: Vec<Timestamp>,
    message: Option<String>,
    research: Option<AssistantResearchEgress>,
    /// Until then the same change leads to the same dates.
    deadline: Timestamp,
}

/// `access` was checked for the change itself. This checks the stored kind.
#[allow(clippy::too_many_arguments)]
fn stage(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    access: &Access,
    change: &Change,
    now: Timestamp,
    limit: Timestamp,
    authorize: &dyn Fn(&str) -> bool,
) -> Result<Staged, RejectedChange> {
    let id = WorkId::try_from_str(change.id()).map_err(|_| RejectedChange::Protected)?;
    let mut deadline = limit;
    let mut course = match change {
        Change::CreateReminder { source, timing, .. } => {
            let request = (source, timing, Task::Reminder);
            create(state, scope, binding, &id, request, now, limit, authorize)?
        }
        Change::CreateResearch {
            source,
            url,
            term,
            timing,
            notify_changes,
            ..
        } => {
            let action = Task::Research {
                url: url.clone(),
                term: term.clone(),
                source_turn: None,
                interval_seconds: 0,
                max_runs: 0,
                notify_changes: *notify_changes,
            };
            let request = (source, timing, action);
            create(state, scope, binding, &id, request, now, limit, authorize)?
        }
        Change::Edit { expected, edit, .. } => {
            let entry = current(state, scope, binding, access, &id, *expected)?;
            let status = entry.status;
            if !status.active() || now >= entry.plan.expires_at || entry.plan.expires_at > limit {
                return Err(RejectedChange::Protected);
            }
            deadline = deadline.min(entry.plan.expires_at);
            let (plan, course, renewed) = edited(state, entry, edit, now, limit, authorize)?;
            commit(state, scope, binding, plan, &course, status)?;
            if renewed && let Some(entry) = state.agenda.find_mut(&id) {
                // Findings about another source or term are not comparable.
                // `Entry::finish` compares only runs reserved since then, and
                // `Entry::runs_left` counts only those for a last date.
                entry.approved_at = now;
            }
            course
        }
        // Only `decided` and `run_now` answer these.
        Change::DecideDomain { .. } | Change::RunNow { .. } => {
            return Err(RejectedChange::Protected);
        }
        Change::Resume {
            expected,
            expires_at,
            ..
        } => {
            let entry = current(state, scope, binding, access, &id, *expected)?;
            if !entry.status.active() && crowded(state) {
                return Err(RejectedChange::Protected);
            }
            let (plan, course) = resumed(entry, *expires_at, &state.notes, now, limit)
                .filter(|(plan, _)| approved_source(&plan.action, authorize))
                .ok_or(RejectedChange::Protected)?;
            if expires_at.is_none() {
                deadline = deadline.min(plan.expires_at);
            }
            commit(state, scope, binding, plan, &course, Status::Scheduled)?;
            course
        }
    };
    deadline = course
        .next
        .first()
        .copied()
        .into_iter()
        .chain((course.anchor > now).then_some(course.anchor))
        .fold(deadline, Timestamp::min);
    let entry = state.agenda.find(&id).ok_or(RejectedChange::Conflict)?;
    // An earlier requested run took the place of the last date.
    if entry.requests.iter().any(|request| request.run.is_some()) {
        course.next.truncate(entry.runs_left().max(1));
    }
    let message = match &entry.plan.action {
        Task::Reminder => Some(
            state
                .notes
                .resolve(&entry.plan.source)
                .ok_or(RejectedChange::Conflict)?
                .text
                .clone(),
        ),
        _ => None,
    };
    Ok(Staged {
        row: row(state, entry, access, now, limit).map_err(|_| RejectedChange::Protected)?,
        replay: false,
        message,
        research: egress(&entry.plan, &course)?,
        next: course.next,
        deadline,
    })
}

/// One run of a stored schedule beside its regular dates, with the same
/// approval, budgets and scheduler as those. This only stores the request, the
/// next pass of the scheduler runs it. A known request is answered before
/// `current`, which refuses a schedule in use. Its review is not needed again,
/// because it starts nothing.
#[allow(clippy::too_many_arguments)]
fn run_now(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    access: &Access,
    change: &Change,
    apply: bool,
    now: Timestamp,
    limit: Timestamp,
    authorize: &dyn Fn(&str) -> bool,
) -> Result<Staged, RejectedChange> {
    let Change::RunNow {
        id,
        expected,
        request,
    } = change
    else {
        return Err(RejectedChange::Protected);
    };
    let id = WorkId::try_from_str(id).map_err(|_| RejectedChange::Protected)?;
    let request = WorkId::try_from_str(request).map_err(|_| RejectedChange::Protected)?;
    let entry = state
        .agenda
        .find(&id)
        .filter(|entry| &entry.binding == binding)
        .ok_or(RejectedChange::Protected)?;
    if !manages(access, &entry.plan.action)
        || entry.approval
            != standing_approval(scope, binding, &entry.plan)
                .map_err(|_| RejectedChange::Protected)?
    {
        return Err(RejectedChange::Protected);
    }
    if let Some(known) = entry.requests.iter().find(|known| known.id == request) {
        // A preview would announce a run that this ID can never start.
        if !apply || expected.checked_add(1) != Some(known.revision) {
            return Err(RejectedChange::Conflict);
        }
        return Ok(Staged {
            row: row(state, entry, access, now, limit).map_err(|_| RejectedChange::Protected)?,
            replay: true,
            next: Vec::new(),
            message: None,
            research: None,
            deadline: limit,
        });
    }
    let entry = current(state, scope, binding, access, &id, *expected)?;
    if entry.plan.expires_at > limit || !approved_source(&entry.plan.action, authorize) {
        return Err(RejectedChange::Protected);
    }
    state
        .agenda
        .request_run(&id, binding, &state.notes, &request, *expected, now)
        .map_err(|refusal| match refusal {
            RunRefusal::Conflict => RejectedChange::Conflict,
            RunRefusal::Refused(_) => RejectedChange::Protected,
        })?;
    let entry = state.agenda.find(&id).ok_or(RejectedChange::Conflict)?;
    let regular = entry.regular_due().ok_or(RejectedChange::Protected)?;
    let message = match &entry.plan.action {
        Task::Reminder => Some(
            entry
                .source_text(&state.notes)
                .filter(|text| text.len() <= MAX_REMINDER_BYTES)
                .ok_or(RejectedChange::Protected)?
                .to_owned(),
        ),
        _ => None,
    };
    let course = Course {
        anchor: regular,
        next: Vec::new(),
        left: entry.runs_left(),
        total: usize::from(entry.plan.max_runs()),
    };
    let mut research = egress(&entry.plan, &course)?;
    if let Some(network) = &mut research {
        // The requested check comes on top of the regular ones of a day.
        let daily = usize::from(network.daily_requests.get())
            .saturating_add(1)
            .min(course.left)
            .min(MAX_WEB_PER_DAY);
        network.daily_requests = u16::try_from(daily)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or(RejectedChange::Protected)?;
    }
    Ok(Staged {
        // The row names neither the request nor its time, because both
        // reviews must see the same one.
        row: row(state, entry, access, now, limit).map_err(|_| RejectedChange::Protected)?,
        replay: false,
        next: course.next,
        message,
        research,
        deadline: limit.min(entry.plan.expires_at).min(regular),
    })
}

type Request<'a> = (&'a AssistantAutomationSource, &'a Timing, Task);

#[allow(clippy::too_many_arguments)]
fn create(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    id: &WorkId,
    (source, timing, action): Request<'_>,
    now: Timestamp,
    limit: Timestamp,
    authorize: &dyn Fn(&str) -> bool,
) -> Result<Course, RejectedChange> {
    if let Some(entry) = state.agenda.find(id) {
        return Err(if &entry.binding == binding {
            RejectedChange::Conflict
        } else {
            RejectedChange::Protected
        });
    }
    let mut plan = Plan {
        id: id.clone(),
        source: reviewed(state, id, source, matches!(action, Task::Reminder))?,
        action,
        due_at: now,
        timezone: String::new(),
        expires_at: limit,
        recurrence: None,
        quiet_hours: None,
    };
    if !approved_source(&plan.action, authorize) {
        return Err(RejectedChange::Protected);
    }
    let course = retime(&mut plan, timing, None, now)
        .and_then(|()| course(&plan, None, 0, &state.notes, now, limit))
        .ok_or(RejectedChange::Protected)?;
    budget(&mut plan, course.total).ok_or(RejectedChange::Protected)?;
    let approval =
        standing_approval(scope, binding, &plan).map_err(|_| RejectedChange::Protected)?;
    // Only after every protection check has seen the unchanged agenda.
    state.make_room(1, now);
    if !state
        .agenda
        .register(plan, &state.notes, binding.clone(), approval, now, limit)
        .map_err(|_| RejectedChange::Protected)?
    {
        return Err(RejectedChange::Conflict);
    }
    list(state, binding, id)?;
    Ok(course)
}

/// The own schedule at the reviewed revision. A foreign ID and a missing one
/// give the same answer.
fn known<'a>(
    state: &'a State,
    scope: ContentDigest,
    binding: &Binding,
    access: &Access,
    id: &WorkId,
    expected: u64,
) -> Result<&'a Entry, RejectedChange> {
    let entry = state
        .agenda
        .find(id)
        .filter(|entry| &entry.binding == binding)
        .ok_or(RejectedChange::Protected)?;
    if entry.revision != expected {
        return Err(RejectedChange::Conflict);
    }
    if !manages(access, &entry.plan.action)
        || entry.approval
            != standing_approval(scope, binding, &entry.plan)
                .map_err(|_| RejectedChange::Protected)?
    {
        return Err(RejectedChange::Protected);
    }
    Ok(entry)
}

/// As `known`, for a change of the schedule itself. Reservations, jobs and
/// publications belong to the local scheduler, like an open requested run.
fn current<'a>(
    state: &'a State,
    scope: ContentDigest,
    binding: &Binding,
    access: &Access,
    id: &WorkId,
    expected: u64,
) -> Result<&'a Entry, RejectedChange> {
    let entry = known(state, scope, binding, access, id, expected)?;
    if busy(entry) {
        return Err(RejectedChange::Protected);
    }
    Ok(entry)
}

/// The edited plan, its dates and whether its runs count and compare anew.
fn edited(
    state: &State,
    entry: &Entry,
    edit: &AssistantAutomationEdit,
    now: Timestamp,
    limit: Timestamp,
    authorize: &dyn Fn(&str) -> bool,
) -> Result<(Plan, Course, bool), RejectedChange> {
    let mut plan = entry.plan.clone();
    let mut renewed = false;
    match &mut plan.action {
        Task::Reminder
            if edit.url.is_none() && edit.term.is_none() && edit.notify_changes.is_none() => {}
        Task::Research {
            source_turn: None,
            url,
            term,
            notify_changes,
            ..
        } => {
            for (stored, wanted) in [(url, &edit.url), (term, &edit.term)] {
                if let Some(wanted) = wanted.as_ref().filter(|wanted| *wanted != stored) {
                    stored.clone_from(wanted);
                    renewed = true;
                }
            }
            *notify_changes = edit.notify_changes.unwrap_or(*notify_changes);
        }
        _ => return Err(RejectedChange::Protected),
    }
    if let Some(source) = &edit.source {
        plan.source = reviewed(state, &plan.id, source, !plan.research())?;
    }
    if !approved_source(&plan.action, authorize) {
        return Err(RejectedChange::Protected);
    }
    let kept = if let Some(timing) = &edit.timing {
        let stored = interval(&entry.plan).map(|_| entry.plan.due_at);
        retime(&mut plan, timing, stored, now).ok_or(RejectedChange::Protected)?;
        None
    } else {
        let kept = kept(entry, now);
        if kept.is_none() && entry.status == Status::Scheduled {
            return Err(RejectedChange::Protected);
        }
        kept
    };
    let course = course(&plan, kept, entry.runs.len(), &state.notes, now, limit)
        .ok_or(RejectedChange::Protected)?;
    if edit.timing.is_some() {
        budget(&mut plan, course.total).ok_or(RejectedChange::Protected)?;
        // A reminder starts with the new dates. Only research has a stored
        // number, which includes its earlier runs.
        renewed |= !plan.research();
    }
    Ok((plan, course, renewed))
}

/// Replace the plan together with its approval. Runs are kept.
fn commit(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    plan: Plan,
    course: &Course,
    status: Status,
) -> Result<(), RejectedChange> {
    let approval =
        standing_approval(scope, binding, &plan).map_err(|_| RejectedChange::Protected)?;
    let id = plan.id.clone();
    let listed = matches!(plan.action, Task::Reminder | Task::Research { .. });
    let entry = state.agenda.find_mut(&id).ok_or(RejectedChange::Conflict)?;
    entry.revision = entry
        .revision
        .checked_add(1)
        .ok_or(RejectedChange::Protected)?;
    entry.next_due = course.next.first().copied();
    entry.anchor = plan.recurrence.is_some().then_some(course.anchor);
    entry.reservation = None;
    // The dates were checked against the live note.
    entry.detached = None;
    entry.approval = approval;
    entry.status = status;
    entry.plan = plan;
    // A resumed local check keeps its unchanged approval and is not listed.
    if listed {
        list(state, binding, &id)?;
    }
    Ok(())
}

/// Bind the schedule to this device grant, which revokes it when it ends.
fn list(state: &mut State, binding: &Binding, id: &WorkId) -> Result<(), RejectedChange> {
    let grant = state
        .scheduling
        .iter_mut()
        .find(|grant| &grant.binding == binding)
        .ok_or(RejectedChange::Protected)?;
    if !grant.reminders.contains(id) {
        grant.reminders.push(id.clone());
    }
    Ok(())
}

/// The owner's answer about one website that a topic research waits for. Also
/// a requested run waits for it, so only a running step or an unpublished
/// result excludes the answer. The row names no next date, because the run
/// goes on with the next pass and both reviews must see the same row.
#[allow(clippy::too_many_arguments)]
fn decided(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    access: &Access,
    change: &Change,
    now: Timestamp,
    limit: Timestamp,
    sources: &dyn Fn() -> Result<ContentDigest, HostError>,
) -> Result<Staged, RejectedChange> {
    let Change::DecideDomain {
        id,
        expected,
        host,
        allow,
    } = change
    else {
        return Err(RejectedChange::Protected);
    };
    let id = WorkId::try_from_str(id).map_err(|_| RejectedChange::Protected)?;
    let entry = known(state, scope, binding, access, &id, *expected)?;
    if occupied(entry) || entry.status != Status::Scheduled {
        return Err(RejectedChange::Protected);
    }
    let deadline = state
        .agenda
        .survey(&id)
        .and_then(|run| run.parked.as_ref())
        .map(|parked| parked.until.min(entry.plan.expires_at).min(limit))
        .ok_or(RejectedChange::Protected)?;
    let sources = sources().map_err(|_| RejectedChange::Protected)?;
    state
        .agenda
        .decide_domain(&id, host, *allow, sources, Some(binding.digest), now)
        .map_err(|_| RejectedChange::Protected)?;
    let entry = state.agenda.find(&id).ok_or(RejectedChange::Conflict)?;
    let mut row = row(state, entry, access, now, limit).map_err(|_| RejectedChange::Protected)?;
    row.next_due = None;
    Ok(Staged {
        row,
        replay: false,
        next: Vec::new(),
        message: None,
        research: None,
        deadline,
    })
}

impl Source {
    /// The source list that an answer about a website belongs to.
    fn sources(&self, record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
        let directory = open_private(&self.remote.join(STORE).join("catalog"))
            .map_err(|_| HostError::Revoked)?;
        let catalog = PersonalUiaCatalog::from_directory(directory)?;
        pipeline::sources_digest(&personal_uia_policy::current(&catalog, record))
    }

    fn automation(
        &self,
        opened: Opened<'_>,
        record: &PersonalUiaRecord,
        request: &AssistantAutomationRequest,
        expires_at: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        let Opened {
            mut session,
            mut snapshot,
            binding,
            scope,
        } = opened;
        let grant = session
            .state
            .scheduling
            .iter()
            .find(|grant| grant.binding == binding)
            .ok_or(HostError::Revoked)?;
        let checked_at = Timestamp::now();
        if request.instance != self.instance
            || request.config_revision != record.config_revision
            || request.definition != record.definition
            || !record.is_active()
            || checked_at >= expires_at
            || !grant.covers(record.config_revision)
            || request.grant_revision != binding.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != grant.revision)
            || !(grant.automation_reminders || grant.automation_research)
            || !attached()
        {
            return Err(HostError::Revoked);
        }
        // Notes belong to the notebook share, which has its own release.
        let share = session
            .state
            .sharing
            .iter()
            .find(|share| share.binding == binding)
            .ok_or(HostError::Revoked)?;
        let access = Access {
            reminders: grant.automation_reminders,
            research: grant.automation_research,
            save_results: share.writable,
        };
        let sharing_revision = grant.revision;
        let notebook_revision = grant.notebook_revision;
        let key = Zeroizing::new(grant.key);
        let mut until = expires_at;
        let result = match &request.action {
            Action::Page { offset } => page(
                &session.state,
                scope,
                &binding,
                &access,
                *offset,
                checked_at,
                expires_at,
            )?,
            Action::Runs { schedule, after } => {
                runs::page(&session.state, scope, &binding, schedule, after.as_ref())?
            }
            Action::SaveResult { .. } if !access.save_results => return Err(HostError::Revoked),
            Action::SaveResult { schedule, run } => runs::save(
                &mut session.state,
                scope,
                &binding,
                schedule,
                run,
                checked_at,
            )?,
            Action::Preview { change } | Action::Apply { change, .. } => {
                if !permitted(&access, change) {
                    return Err(HostError::Revoked);
                }
                let id = change.id().to_owned();
                let current_revision = session
                    .state
                    .agenda
                    .entries
                    .iter()
                    .find(|entry| entry.binding == binding && entry.plan.id.as_str() == id)
                    .map(|entry| entry.revision);
                let authorize = |url: &str| {
                    research::authorize(&self.home, &self.profile, url)
                        .is_ok_and(|checked| checked.as_url().as_str() == url)
                };
                let staged = match change {
                    Change::DecideDomain { .. } => decided(
                        &mut session.state,
                        scope,
                        &binding,
                        &access,
                        change,
                        checked_at,
                        expires_at,
                        &|| self.sources(record),
                    ),
                    Change::RunNow { .. } => run_now(
                        &mut session.state,
                        scope,
                        &binding,
                        &access,
                        change,
                        matches!(request.action, Action::Apply { .. }),
                        checked_at,
                        expires_at,
                        &authorize,
                    ),
                    _ => stage(
                        &mut session.state,
                        scope,
                        &binding,
                        &access,
                        change,
                        checked_at,
                        expires_at,
                        &authorize,
                    ),
                };
                match staged {
                    Err(RejectedChange::Protected) => Reply::Protected { id },
                    Err(RejectedChange::Conflict) => Reply::Conflict {
                        id,
                        current_revision,
                    },
                    Ok(staged) if staged.replay => Reply::Applied {
                        row: Box::new(staged.row),
                        replay: true,
                    },
                    Ok(staged) => {
                        let deadline = checked_at
                            .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
                            .map_err(|_| HostError::Revoked)?
                            .min(staged.deadline);
                        let approval = |until: Timestamp| -> Result<String, HostError> {
                            let approved = Zeroizing::new(
                                serde_json::to_vec(&(
                                    "harw.personal-uia.automation.review/v1",
                                    scope,
                                    &binding,
                                    &request.instance,
                                    &request.definition,
                                    request.config_revision,
                                    sharing_revision,
                                    notebook_revision,
                                    change,
                                    &staged.row,
                                    &staged.next,
                                    &staged.message,
                                    &staged.research,
                                    until,
                                ))
                                .map_err(|_| HostError::Revoked)?,
                            );
                            Ok(blake3::keyed_hash(&key, &approved).to_hex().to_string())
                        };
                        if let Action::Apply {
                            review,
                            review_until,
                            ..
                        } = &request.action
                        {
                            if *review_until <= checked_at
                                || *review_until > deadline
                                || !bool::from(
                                    review.as_bytes().ct_eq(approval(*review_until)?.as_bytes()),
                                )
                            {
                                return Err(HostError::Revoked);
                            }
                            Reply::Applied {
                                row: Box::new(staged.row),
                                replay: false,
                            }
                        } else {
                            until = deadline;
                            Reply::Review {
                                review: approval(until)?,
                                review_until: until,
                                next: staged.next,
                                message: staged.message,
                                research: staged.research,
                            }
                        }
                    }
                }
            }
        };
        let reply = AssistantAutomationReply {
            instance: self.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: binding.grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            access,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        // Every other answer leaves the stored notebook as it is.
        let deadline = match (&reply.result, &request.action) {
            (Reply::Applied { replay: true, .. }, Action::Apply { .. }) => None,
            (Reply::Applied { .. }, Action::Apply { review_until, .. }) => Some(*review_until),
            (Reply::Applied { .. }, _) => return Err(HostError::Revoked),
            (Reply::Saved { replay: false, .. }, _) => Some(expires_at),
            _ => None,
        };
        if let Some(deadline) = deadline {
            session.save_guarded(deadline, None, || {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            })?;
            snapshot = Snapshot::capture(&self.directory)?;
        }
        self.current()?;
        snapshot.confirm(&self.directory)?;
        if !attached() || Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok((
            reply,
            Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        ))
    }
}

#[cfg(test)]
pub(crate) fn automation_fixture(
    home: &std::path::Path,
    target: &crate::personal_uia_grant::Target,
    sharing_revision: Option<std::num::NonZeroU64>,
    action: harw_protocol::uia::AssistantAutomationAction,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
    super::super::authorized_owner(home, target, None, |owner| {
        let instance = AssistantInstanceRef {
            key: owner.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: owner.record.coordinator_node.clone(),
                key_fingerprint: owner.record.coordinator_key,
                epoch: owner.epoch,
            },
        };
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: instance.clone(),
            directory: std::sync::Arc::new(owner.dir.try_clone()?),
        };
        let request = AssistantAutomationRequest {
            instance,
            definition: owner.record.definition.clone(),
            config_revision: owner.record.config_revision,
            grant_revision: owner.grant.revision,
            sharing_revision,
            action,
        };
        let opened = source.open(
            owner.record,
            target.member(),
            owner.grant.revision,
            owner.grant.expires_at,
        )?;
        source.automation(
            opened,
            owner.record,
            &request,
            owner.grant.expires_at,
            attached,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::super::super::{commands::adjust, scheduling::Grant, store::Sharing};
    use super::*;
    use harw_knowledge::workbench::{
        assistant::{AssistantScope, NoteChange, NoteContent},
        topic::{TopicChange, TopicContent},
    };
    use harw_ops::workbench::agenda::{
        Agenda, Control, Gap, Notification, Observation, Parked, ResearchProgress, Reservation, Run,
    };
    use harw_types::DeviceId;
    use std::num::NonZeroU64;

    pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const PAGE_URL: &str = "https://example.org/news";
    const BOTH: Access = Access {
        reminders: true,
        research: true,
        save_results: false,
    };
    const REMINDERS: Access = Access {
        research: false,
        ..BOTH
    };
    const RESEARCH: Access = Access {
        reminders: false,
        ..BOTH
    };

    pub(super) struct Case {
        pub(super) state: State,
        pub(super) scope: ContentDigest,
        pub(super) binding: Binding,
        pub(super) now: Timestamp,
        pub(super) limit: Timestamp,
        access: Access,
        /// The network policy admits no source any more.
        revoked: bool,
    }

    pub(super) fn work(id: &str) -> TestResult<WorkId> {
        Ok(WorkId::try_from_str(id)?)
    }

    pub(super) fn at(text: &str) -> TestResult<Timestamp> {
        Ok(text.parse()?)
    }

    impl Case {
        pub(super) fn new() -> TestResult<Self> {
            let scope = ContentDigest::of(b"instance");
            let now = at("2027-03-01T10:30:00Z")?;
            let binding = Binding {
                device: DeviceId::try_from_str("phone")?,
                enrollment: 1,
                grant_revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"phone"),
            };
            let mut notes = Notebook::new(AssistantScope::from_catalog_digest(scope));
            for (id, text) in [("news", "Look for the strike."), ("trip", "Buy a ticket.")] {
                notes.apply(
                    &work(id)?,
                    0,
                    NoteChange::Create {
                        author: Author::Owner,
                        content: NoteContent {
                            title: None,
                            text: text.into(),
                            tags: Vec::new(),
                            checklist: Vec::new(),
                        },
                    },
                    now,
                )?;
            }
            let shared = NonZeroU64::new(2).ok_or("revision")?;
            Ok(Self {
                state: State {
                    notes,
                    setup_proposal: None,
                    setup_steps: Vec::new(),
                    agenda: Agenda::default(),
                    enrolled: vec![binding.clone()],
                    sharing: vec![Sharing {
                        binding: binding.clone(),
                        revision: shared,
                        writable: false,
                    }],
                    planning: Vec::new(),
                    scheduling: vec![Grant {
                        binding: binding.clone(),
                        revision: NonZeroU64::new(3).ok_or("revision")?,
                        config_revision: NonZeroU64::MIN,
                        notebook_revision: shared,
                        reminders: Vec::new(),
                        key: [7; 32],
                        automation_reminders: true,
                        automation_research: true,
                        automation_thinking: false,
                        watches: false,
                    }],
                    diagnosis: Default::default(),
                    watches: Vec::new(),
                },
                scope,
                binding,
                now,
                limit: at("2027-06-01T00:00:00Z")?,
                access: BOTH,
                revoked: false,
            })
        }

        fn stage(&mut self, change: &Change) -> Result<Staged, RejectedChange> {
            stage(
                &mut self.state,
                self.scope,
                &self.binding,
                &self.access,
                change,
                self.now,
                self.limit,
                &|url| url.starts_with("https://example.org/"),
            )
        }

        fn request(&mut self, change: &Change, apply: bool) -> Result<Staged, RejectedChange> {
            let revoked = self.revoked;
            run_now(
                &mut self.state,
                self.scope,
                &self.binding,
                &self.access,
                change,
                apply,
                self.now,
                self.limit,
                &|url| !revoked && url.starts_with("https://example.org/"),
            )
        }

        fn answer(&mut self, host: &str) -> Result<Staged, RejectedChange> {
            decided(
                &mut self.state,
                self.scope,
                &self.binding,
                &self.access,
                &Change::DecideDomain {
                    id: "offers".into(),
                    expected: 2,
                    host: host.into(),
                    allow: true,
                },
                self.now,
                self.limit,
                &|| Ok(ContentDigest::of(b"no list")),
            )
        }

        /// A daily topic research that the owner set up for this device.
        fn survey(&mut self) -> TestResult {
            let topic = work("offers")?;
            let content = TopicContent {
                title: "Offers".into(),
                objective: "Find the best one".into(),
                questions: Vec::new(),
                hypotheses: Vec::new(),
                baseline: None,
                gaps: Vec::new(),
                next_review_at: None,
                stopping: Vec::new(),
            };
            let save = TopicChange::Save { content };
            self.state.notes.change_topic(&topic, 0, save, self.now)?;
            let source = self
                .state
                .notes
                .get(&work("news")?)
                .and_then(|note| note.source())
                .ok_or("source")?;
            let plan = Plan {
                id: topic.clone(),
                source,
                action: Task::Survey {
                    topic,
                    search_host: "html.duckduckgo.com".into(),
                    processor: ContentDigest::of(b"route"),
                    only_changes: true,
                    records: Vec::new(),
                },
                due_at: at("2027-03-02T08:00:00Z")?,
                timezone: "UTC".into(),
                expires_at: at("2027-03-20T00:00:00Z")?,
                recurrence: Some(Recurrence {
                    rule: RecurrenceRule::Daily {},
                    wall_time: Time::new(8, 0, 0, 0)?,
                    timezone: "UTC".into(),
                    end: RecurrenceEnd::Count { runs: 4 },
                    jitter_seconds: 0,
                }),
                quiet_hours: None,
            };
            let approval = standing_approval(self.scope, &self.binding, &plan)?;
            self.state.agenda.register(
                plan,
                &self.state.notes,
                self.binding.clone(),
                approval,
                self.now,
                self.limit,
            )?;
            Ok(())
        }

        /// The research waits for the owner because of these websites.
        fn park(&mut self, hosts: &[&str]) -> TestResult {
            let id = work("offers")?;
            let until = self
                .state
                .agenda
                .park_limit(&id, self.now)
                .ok_or("no time to ask")?;
            let approval = self.entry("offers")?.approval;
            let mut progress = ResearchProgress::new(id.clone(), approval, self.now, self.now);
            progress.parked = Some(Parked {
                hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
                decided: Vec::new(),
                message: "May I read this?".into(),
                notice: work("notice")?,
                asked: false,
                created_at: self.now,
                until,
            });
            self.state.agenda.set_survey(progress)?;
            self.state.agenda.park(&id)?;
            Ok(())
        }

        pub(super) fn accept(&mut self, change: &Change) -> TestResult<Staged> {
            Ok(self.stage(change).map_err(|reason| match reason {
                RejectedChange::Conflict => "conflict",
                RejectedChange::Protected => "protected",
            })?)
        }

        fn protected(&mut self, change: &Change) -> bool {
            matches!(self.stage(change), Err(RejectedChange::Protected))
        }

        pub(super) fn entry(&mut self, id: &str) -> TestResult<&mut Entry> {
            Ok(self.state.agenda.find_mut(&work(id)?).ok_or("entry")?)
        }

        fn shown(&self, id: &str) -> TestResult<Row> {
            let entry = self.state.agenda.find(&work(id)?).ok_or("entry")?;
            Ok(row(&self.state, entry, &self.access, self.now, self.limit)?)
        }

        /// Runs completed so far. The next one stays as it is.
        pub(super) fn complete(&mut self, id: &str, runs: usize) -> TestResult {
            let completed_at = self.now;
            let entry = self.entry(id)?;
            for _ in 0..runs {
                let work_id = WorkId::try_from_str(format!("run-{}", entry.runs.len()))?;
                entry.runs.push(Run {
                    work_id,
                    reservation: Reservation {
                        due_at: completed_at,
                        reserved_at: completed_at,
                        revision: entry.revision,
                    },
                    completed_at,
                    observation: Observation::Unavailable(Gap::Interrupted),
                    compared_with: None,
                    delta: None,
                    inbox: Notification::Published,
                    occurrence: None,
                    notice_at: None,
                });
            }
            Ok(())
        }
    }

    fn source(note: &str) -> AssistantAutomationSource {
        AssistantAutomationSource {
            note: note.into(),
            revision: 1,
        }
    }

    fn daily(end: AssistantRecurrenceEnd, expires_at: &str) -> TestResult<Timing> {
        Ok(Timing::Calendar {
            recurrence: AssistantRecurrence {
                time_zone: "UTC".into(),
                rule: AssistantRecurrenceRule::Daily {},
                wall_minute: 8 * 60,
                end,
                jitter_seconds: 0,
            },
            starts_at: at("2027-03-01T10:00:00Z")?,
            expires_at: at(expires_at)?,
        })
    }

    pub(super) fn reminder(timing: Timing) -> Change {
        Change::CreateReminder {
            id: "one".into(),
            source: source("trip"),
            timing,
        }
    }

    pub(super) fn once() -> TestResult<Timing> {
        Ok(Timing::Once {
            due_at: at("2027-03-02T09:00:00Z")?,
            time_zone: "UTC".into(),
            expires_at: at("2027-03-03T09:00:00Z")?,
        })
    }

    pub(super) fn hourly(first_due: &str, max_runs: u16) -> TestResult<Timing> {
        Ok(Timing::Interval {
            first_due: at(first_due)?,
            time_zone: "UTC".into(),
            seconds: 3600,
            max_runs,
            expires_at: at("2027-03-10T00:00:00Z")?,
        })
    }

    pub(super) fn research(timing: Timing) -> Change {
        Change::CreateResearch {
            id: "watch".into(),
            source: source("news"),
            url: PAGE_URL.into(),
            term: "strike".into(),
            timing,
            notify_changes: true,
        }
    }

    const KEEP: AssistantAutomationEdit = AssistantAutomationEdit {
        timing: None,
        source: None,
        url: None,
        term: None,
        notify_changes: None,
    };

    fn edit(id: &str, expected: u64, edit: AssistantAutomationEdit) -> Change {
        Change::Edit {
            id: id.into(),
            expected,
            edit,
        }
    }

    fn resume(id: &str, expected: u64, expires_at: Option<Timestamp>) -> Change {
        Change::Resume {
            id: id.into(),
            expected,
            expires_at,
        }
    }

    const fn count(runs: u16) -> AssistantRecurrenceEnd {
        AssistantRecurrenceEnd::Count { runs }
    }

    fn run(id: &str, expected: u64, request: &str) -> Change {
        Change::RunNow {
            id: id.into(),
            expected,
            request: request.into(),
        }
    }

    #[test]
    fn a_requested_run_keeps_the_regular_date_and_starts_once() -> TestResult {
        let timing = daily(count(4), "2027-03-20T00:00:00Z")?;
        let mut preview = Case::new()?;
        let mut case = Case::new()?;
        for case in [&mut preview, &mut case] {
            case.accept(&reminder(timing.clone()))?;
        }
        let regular = at("2027-03-02T08:00:00Z")?;
        let change = run("one", 1, "first");
        let first = preview
            .request(&change, false)
            .map_err(|_| "preview refused")?;
        case.now = at("2027-03-01T10:31:00Z")?;
        let second = case.request(&change, true).map_err(|_| "run refused")?;
        assert!(first.row == second.row && !second.replay);
        assert_eq!(first.message.as_deref(), Some("Buy a ticket."));
        assert!(first.next.is_empty() && first.research.is_none());
        assert_eq!(second.deadline, regular);
        assert!(second.row.busy && !second.row.can_edit && !second.row.can_resume);
        assert_eq!(second.row.next_due, Some(regular));
        assert_eq!(second.row.revision, 2);
        let now = case.now.checked_add(SignedDuration::from_secs(1))?;
        let entry = case.entry("one")?;
        assert!(entry.due(now) && entry.anchor == entry.next_due);

        // The same ID is known at once and after the run.
        let stored = serde_json::to_vec(&case.state.agenda)?;
        let again = case.request(&change, true).map_err(|_| "replay refused")?;
        assert!(again.replay && again.row == second.row);
        for (change, apply) in [
            (run("one", 1, "first"), false),
            (run("one", 2, "first"), true),
            (run("one", 1, "second"), true),
        ] {
            assert!(matches!(
                case.request(&change, apply),
                Err(RejectedChange::Conflict)
            ));
        }
        // One request at a time.
        assert!(matches!(
            case.request(&run("one", 2, "second"), true),
            Err(RejectedChange::Protected)
        ));
        assert_eq!(serde_json::to_vec(&case.state.agenda)?, stored);

        let state = &mut case.state;
        let reservation = state
            .agenda
            .reserve(&work("one")?, &case.binding, &state.notes, now)?
            .ok_or("reservation")?;
        let entry = case.entry("one")?;
        entry.finish(reservation, work("run")?, now, Observation::Reminder, now)?;
        assert_eq!(entry.runs.len(), 1);
        assert_eq!(entry.next_due, Some(regular));
        assert_eq!(entry.anchor, Some(regular));
        for run in &mut entry.runs {
            run.inbox = Notification::Published;
        }
        let again = case.request(&change, true).map_err(|_| "replay refused")?;
        assert!(again.replay && !again.row.busy && again.row.revision == 3);
        assert_eq!(case.entry("one")?.runs.len(), 1);
        Ok(())
    }

    #[test]
    fn a_run_is_refused_unless_the_schedule_is_free_and_has_one_left() -> TestResult {
        let refused = |case: &mut Case, id: &str| {
            matches!(
                case.request(&run(id, 1, "first"), true),
                Err(RejectedChange::Protected)
            )
        };
        let series = || -> TestResult<Case> {
            let mut case = Case::new()?;
            case.accept(&reminder(daily(count(3), "2027-03-20T00:00:00Z")?))?;
            Ok(case)
        };
        let mut case = series()?;
        case.entry("one")?.status = Status::Paused;
        assert!(refused(&mut case, "one"));
        assert!(case.entry("one")?.requests.is_empty());

        let mut case = series()?;
        case.complete("one", 1)?;
        let entry = case.entry("one")?;
        entry.runs[0].inbox = Notification::Pending;
        assert!(refused(&mut case, "one"));

        // The run would take the place of the last regular one.
        let mut case = series()?;
        case.complete("one", 2)?;
        assert!(refused(&mut case, "one"));
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        assert!(refused(&mut case, "one"));

        let mut case = series()?;
        case.access = RESEARCH;
        assert!(refused(&mut case, "one"));
        case.access = BOTH;
        case.limit = at("2027-03-10T00:00:00Z")?;
        assert!(refused(&mut case, "one"));
        assert!(refused(&mut case, "none"));
        case.limit = at("2027-06-01T00:00:00Z")?;
        case.entry("one")?.binding.enrollment = 2;
        assert!(refused(&mut case, "one"));
        Ok(())
    }

    #[test]
    fn a_requested_research_shows_one_more_request() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&research(Timing::Interval {
            first_due: at("2027-03-01T11:00:00Z")?,
            time_zone: "UTC".into(),
            seconds: 86_400,
            max_runs: 5,
            expires_at: at("2027-03-20T00:00:00Z")?,
        }))?;
        let staged = case
            .request(&run("watch", 1, "first"), false)
            .map_err(|_| "run refused")?;
        let network = staged.research.ok_or("egress")?;
        assert_eq!(network.daily_requests.get(), 2);
        assert_eq!(network.url, PAGE_URL);
        assert!(staged.message.is_none());

        let mut case = Case::new()?;
        case.accept(&research(hourly("2027-03-01T11:00:00Z", 5)?))?;
        case.access = REMINDERS;
        assert!(matches!(
            case.request(&run("watch", 1, "first"), false),
            Err(RejectedChange::Protected)
        ));
        case.access = RESEARCH;
        case.revoked = true;
        assert!(matches!(
            case.request(&run("watch", 1, "first"), false),
            Err(RejectedChange::Protected)
        ));
        Ok(())
    }

    #[test]
    fn a_pause_withdraws_an_open_request_but_keeps_its_id() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(daily(count(4), "2027-03-20T00:00:00Z")?))?;
        let change = run("one", 1, "first");
        case.request(&change, true).map_err(|_| "run refused")?;
        let now = case.now;
        let entry = case.entry("one")?;
        entry.control(2, Control::Pause, now)?;
        assert_eq!(entry.next_due, Some(at("2027-03-02T08:00:00Z")?));
        assert!(!entry.run_requested());
        let again = case.request(&change, true).map_err(|_| "replay refused")?;
        assert!(again.replay && again.row.status == Label::Paused);
        assert!(case.entry("one")?.runs.is_empty());
        Ok(())
    }

    #[test]
    fn a_requested_topic_research_takes_answers_about_websites() -> TestResult {
        let mut case = Case::new()?;
        case.survey()?;
        case.request(&run("offers", 1, "first"), true)
            .map_err(|_| "run refused")?;
        assert!(case.shown("offers")?.pending_domains.is_empty());
        let hosts = ["a.example.org", "b.example.org"];
        case.park(&hosts)?;
        let regular = at("2027-03-02T08:00:00Z")?;
        let shown = case.shown("offers")?;
        assert!(shown.busy && !shown.can_edit && !shown.can_resume);
        assert_eq!(shown.pending_domains, hosts);
        assert_eq!(shown.next_due, Some(regular));

        // A running step still belongs to the scheduler alone.
        let now = case.now;
        case.entry("offers")?.reservation = Some(Reservation {
            due_at: now,
            reserved_at: now,
            revision: 2,
        });
        assert!(case.shown("offers")?.pending_domains.is_empty());
        assert!(matches!(
            case.answer(hosts[0]),
            Err(RejectedChange::Protected)
        ));
        case.entry("offers")?.reservation = None;

        for (host, open) in [(hosts[0], &hosts[1..]), (hosts[1], &hosts[2..])] {
            assert!(!case.entry("offers")?.due(now));
            let staged = case.answer(host).map_err(|_| "answer refused")?;
            assert!(staged.row.busy && !staged.replay);
            assert_eq!(staged.row.revision, 2);
            assert_eq!(staged.row.pending_domains, open);
        }
        // The same run goes on, and the regular date still waits behind it.
        let entry = case.entry("offers")?;
        assert!(entry.due(now) && entry.run_requested());
        assert_eq!(entry.regular_due(), Some(regular));
        // A requested run lets the device change nothing else.
        assert!(case.protected(&resume("offers", 2, None)));
        Ok(())
    }

    #[test]
    fn a_pause_drops_the_research_of_a_requested_run_before_the_regular_date() -> TestResult {
        let mut case = Case::new()?;
        case.survey()?;
        case.request(&run("offers", 1, "first"), true)
            .map_err(|_| "run refused")?;
        case.park(&["a.example.org", "b.example.org"])?;
        case.answer("a.example.org").map_err(|_| "answer refused")?;
        let (id, now) = (work("offers")?, case.now);
        let list = ContentDigest::of(b"no list");
        let regular = Some(at("2027-03-02T08:00:00Z")?);
        for (expected, operation) in [(2, Control::Pause), (3, Control::Resume)] {
            adjust(&mut case.state.agenda, &id, expected, operation, now)?;
            let agenda = &mut case.state.agenda;
            // The regular date starts a new run instead of the withdrawn one.
            assert!(agenda.survey(&id).is_none());
            assert!(agenda.pending_domains(&id).is_empty());
            assert!(
                agenda
                    .decide_domain(&id, "b.example.org", true, list, None, now)
                    .is_err()
            );
            // The first answer still counts for it.
            assert_eq!(agenda.domain_decisions(&id, list).count(), 1);
            let entry = case.entry("offers")?;
            assert!(!entry.run_requested() && !entry.due(now));
            assert_eq!((entry.next_due, entry.anchor), (regular, regular));
        }
        Ok(())
    }

    #[test]
    fn a_pause_keeps_the_research_of_a_regular_run() -> TestResult {
        let mut case = Case::new()?;
        case.survey()?;
        case.now = at("2027-03-02T08:00:00Z")?;
        case.park(&["a.example.org"])?;
        let (id, now) = (work("offers")?, case.now);
        adjust(&mut case.state.agenda, &id, 1, Control::Pause, now)?;
        assert_eq!(case.state.agenda.pending_domains(&id), ["a.example.org"]);
        Ok(())
    }

    #[test]
    fn a_requested_run_takes_the_place_of_the_last_date() -> TestResult {
        let until = |date: &str| -> TestResult<Timing> {
            let end = AssistantRecurrenceEnd::Until {
                date: date.parse()?,
            };
            daily(end, "2027-03-20T00:00:00Z")
        };
        let mut case = Case::new()?;
        // Three dates, from March 2 to March 4.
        case.accept(&reminder(until("2027-03-04")?))?;
        case.request(&run("one", 1, "first"), true)
            .map_err(|_| "run refused")?;
        case.now = case.now.checked_add(SignedDuration::from_secs(1))?;
        let now = case.now;
        let state = &mut case.state;
        let reservation = state
            .agenda
            .reserve(&work("one")?, &case.binding, &state.notes, now)?
            .ok_or("reservation")?;
        let entry = case.entry("one")?;
        entry.finish(reservation, work("run")?, now, Observation::Reminder, now)?;
        for run in &mut entry.runs {
            run.inbox = Notification::Published;
        }
        assert_eq!(entry.runs_left(), 2);
        // A change without new dates shows only the two that still run.
        let keep = AssistantAutomationEdit {
            source: Some(source("trip")),
            ..KEEP
        };
        let staged = case.accept(&edit("one", 3, keep))?;
        assert_eq!(
            staged.next,
            [at("2027-03-02T08:00:00Z")?, at("2027-03-03T08:00:00Z")?]
        );
        assert_eq!(case.entry("one")?.runs_left(), 2);
        // New dates are a new approval, which counts its own runs.
        case.now = case.now.checked_add(SignedDuration::from_secs(1))?;
        let retimed = AssistantAutomationEdit {
            timing: Some(until("2027-03-05")?),
            ..KEEP
        };
        let staged = case.accept(&edit("one", 4, retimed))?;
        assert_eq!(staged.next.len(), 3);
        assert_eq!(case.entry("one")?.runs_left(), 4);
        Ok(())
    }

    #[test]
    fn calendar_rules_keep_their_meaning_in_both_directions() -> TestResult {
        let expires_at = at("2027-05-01T00:00:00Z")?;
        for (rule, engine) in [
            (AssistantRecurrenceRule::Daily {}, RecurrenceRule::Daily {}),
            (
                AssistantRecurrenceRule::Weekdays {
                    days: vec![Weekday::Monday, Weekday::Friday, Weekday::Sunday],
                },
                RecurrenceRule::Weekly {
                    weekdays: vec![1, 5, 7],
                },
            ),
            (
                AssistantRecurrenceRule::MonthDay { day: 31 },
                RecurrenceRule::Monthly { day: 31 },
            ),
        ] {
            let wire = AssistantRecurrence {
                time_zone: "Europe/Berlin".into(),
                rule,
                wall_minute: 23 * 60 + 59,
                end: count(4),
                jitter_seconds: 300,
            };
            let stored = engine_rule(&wire).ok_or("rule")?;
            assert_eq!(stored.rule, engine);
            assert_eq!(stored.wall_time, Time::new(23, 59, 0, 0)?);
            assert!(wire_rule(&stored, expires_at) == Some(wire));
        }
        Ok(())
    }

    #[test]
    fn a_far_last_date_is_shown_within_the_approval() -> TestResult {
        let rule = Recurrence {
            rule: RecurrenceRule::Daily {},
            wall_time: Time::new(8, 0, 0, 0)?,
            timezone: "UTC".into(),
            end: RecurrenceEnd::Until {
                date: "2029-01-01".parse()?,
            },
            jitter_seconds: 0,
        };
        let shown = wire_rule(&rule, at("2027-05-01T00:00:00Z")?).ok_or("rule")?;
        assert!(
            shown.end
                == AssistantRecurrenceEnd::Until {
                    date: "2027-05-02".parse()?
                }
        );
        Ok(())
    }

    #[test]
    fn a_number_of_runs_is_the_total_over_an_edit() -> TestResult {
        let mut case = Case::new()?;
        let timing = daily(count(3), "2027-03-20T00:00:00Z")?;
        let staged = case.accept(&reminder(timing.clone()))?;
        assert_eq!(staged.next.len(), 3);
        assert_eq!(staged.message.as_deref(), Some("Buy a ticket."));
        let again = AssistantAutomationEdit {
            timing: Some(timing),
            ..KEEP
        };
        case.complete("one", 1)?;
        let staged = case.accept(&edit("one", 1, again.clone()))?;
        assert_eq!(staged.next.len(), 2);
        case.complete("one", 1)?;
        let staged = case.accept(&edit("one", 2, again.clone()))?;
        assert_eq!(staged.next, [at("2027-03-02T08:00:00Z")?]);
        case.complete("one", 1)?;
        assert!(case.protected(&edit("one", 3, again)));
        Ok(())
    }

    #[test]
    fn an_interval_keeps_its_first_date_and_skips_missed_slots() -> TestResult {
        let mut case = Case::new()?;
        let timing = hourly("2027-03-01T11:00:00Z", 5)?;
        case.accept(&research(timing))?;
        case.now = at("2027-03-01T13:30:00Z")?;
        case.complete("watch", 1)?;
        let longer = AssistantAutomationEdit {
            timing: Some(hourly("2027-03-01T11:00:00Z", 9)?),
            ..KEEP
        };
        let staged = case.accept(&edit("watch", 1, longer))?;
        assert_eq!(staged.next.first(), Some(&at("2027-03-01T14:00:00Z")?));
        assert_eq!(
            case.entry("watch")?.plan.due_at,
            at("2027-03-01T11:00:00Z")?
        );
        let moved = AssistantAutomationEdit {
            timing: Some(hourly("2027-03-01T12:00:00Z", 9)?),
            ..KEEP
        };
        assert!(case.protected(&edit("watch", 2, moved)));
        Ok(())
    }

    #[test]
    fn a_paused_schedule_stays_paused_when_it_is_edited() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        case.entry("one")?.status = Status::Paused;
        // The own schedule uses this note already.
        let change = AssistantAutomationEdit {
            source: Some(source("trip")),
            ..KEEP
        };
        let staged = case.accept(&edit("one", 1, change))?;
        assert!(staged.row.status == Label::Paused);
        assert_eq!(staged.row.revision, 2);
        Ok(())
    }

    #[test]
    fn a_resume_keeps_a_snooze_but_never_catches_up() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(daily(count(4), "2027-03-20T00:00:00Z")?))?;
        let snoozed = at("2027-03-02T11:00:00Z")?;
        let entry = case.entry("one")?;
        entry.status = Status::Paused;
        entry.next_due = Some(snoozed);
        case.now = at("2027-03-02T09:00:00Z")?;
        let staged = case.accept(&resume("one", 1, None))?;
        assert_eq!(staged.next.first(), Some(&snoozed));
        assert_eq!(case.entry("one")?.anchor, Some(at("2027-03-02T08:00:00Z")?));
        case.entry("one")?.status = Status::Paused;
        case.now = at("2027-03-05T09:00:00Z")?;
        let staged = case.accept(&resume("one", 2, None))?;
        assert_eq!(staged.next.first(), Some(&at("2027-03-06T08:00:00Z")?));
        Ok(())
    }

    #[test]
    fn a_snooze_beyond_the_next_date_absorbs_it() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(daily(count(4), "2027-03-20T00:00:00Z")?))?;
        let snoozed = at("2027-03-03T09:00:00Z")?;
        let entry = case.entry("one")?;
        entry.status = Status::Paused;
        entry.next_due = Some(snoozed);
        let staged = case.accept(&resume("one", 1, None))?;
        assert_eq!(
            staged.next,
            [
                snoozed,
                at("2027-03-04T08:00:00Z")?,
                at("2027-03-05T08:00:00Z")?
            ]
        );
        Ok(())
    }

    #[test]
    fn an_expired_schedule_needs_a_new_end() -> TestResult {
        let mut case = Case::new()?;
        let until = AssistantRecurrenceEnd::Until {
            date: "2027-03-04".parse()?,
        };
        case.accept(&reminder(daily(until, "2027-03-05T00:00:00Z")?))?;
        case.now = at("2027-03-08T09:00:00Z")?;
        let shown = case.shown("one")?;
        assert!(shown.status == Label::Expired && shown.next_due.is_none());
        assert!(shown.can_resume && !shown.can_edit);
        assert!(case.protected(&resume("one", 1, None)));
        let end = at("2027-03-11T00:00:00Z")?;
        let staged = case.accept(&resume("one", 1, Some(end)))?;
        assert_eq!(
            staged.next,
            [at("2027-03-09T08:00:00Z")?, at("2027-03-10T08:00:00Z")?]
        );
        assert!(staged.row.timing.expires_at() == end);
        Ok(())
    }

    #[test]
    fn an_expired_number_of_runs_is_resumable_with_enough_time() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(daily(count(9), "2027-03-20T00:00:00Z")?))?;
        case.now = at("2027-03-21T09:00:00Z")?;
        assert!(case.shown("one")?.can_resume);
        assert!(case.protected(&resume("one", 1, Some(at("2027-03-24T00:00:00Z")?))));
        case.accept(&resume("one", 1, Some(at("2027-04-05T00:00:00Z")?)))?;
        Ok(())
    }

    #[test]
    fn a_missed_one_shot_cannot_be_resumed() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        case.entry("one")?.status = Status::Paused;
        case.now = at("2027-03-02T10:00:00Z")?;
        assert!(!case.shown("one")?.can_resume);
        assert!(case.protected(&resume("one", 1, None)));
        assert!(case.protected(&resume("one", 1, Some(at("2027-03-05T00:00:00Z")?))));
        Ok(())
    }

    #[test]
    fn a_wake_is_listed_and_resumed_but_never_changed() -> TestResult {
        let processor = ContentDigest::of(b"route");
        let reflect = |about| Task::Reflect {
            about,
            memories: Vec::new(),
            processor,
        };
        for (action, kind) in [
            (Task::Briefing { processor }, Kind::Briefing),
            (reflect(Question::Note {}), Kind::Reflect),
            (
                reflect(Question::Goal {
                    watch: work("goal")?,
                    created: 1,
                }),
                Kind::GoalRevisit,
            ),
        ] {
            let mut case = Case::new()?;
            let plan = Plan {
                id: work("think")?,
                source: case
                    .state
                    .notes
                    .get(&work("trip")?)
                    .and_then(|note| note.source())
                    .ok_or("source")?,
                action,
                due_at: at("2027-03-02T08:00:00Z")?,
                timezone: "UTC".into(),
                expires_at: at("2027-03-20T00:00:00Z")?,
                recurrence: Some(Recurrence {
                    rule: RecurrenceRule::Daily {},
                    wall_time: jiff::civil::time(8, 0, 0, 0),
                    timezone: "UTC".into(),
                    end: RecurrenceEnd::Count { runs: 6 },
                    jitter_seconds: 0,
                }),
                quiet_hours: None,
            };
            let approval = standing_approval(case.scope, &case.binding, &plan)?;
            case.state.agenda.register(
                plan,
                &case.state.notes,
                case.binding.clone(),
                approval,
                case.now,
                case.limit,
            )?;
            let shown = case.shown("think")?;
            assert_eq!(shown.kind, kind);
            assert!(shown.notify_changes.is_none() && shown.url.is_none());
            assert!(!shown.can_edit && !shown.can_resume);
            assert!(case.protected(&edit("think", 1, KEEP)));

            case.entry("think")?.status = Status::Paused;
            case.access = RESEARCH;
            assert!(!case.shown("think")?.can_resume);
            case.access = REMINDERS;
            assert!(case.shown("think")?.can_resume);
            // A new end would be a new approval.
            let end = at("2027-03-25T00:00:00Z")?;
            assert!(case.protected(&resume("think", 1, Some(end))));
            case.now = at("2027-03-04T09:00:00Z")?;
            case.accept(&resume("think", 1, None))?;
            let entry = case.entry("think")?;
            assert_eq!(entry.status, Status::Scheduled);
            assert_eq!(entry.approval, approval);
        }
        Ok(())
    }

    #[test]
    fn neither_right_covers_the_other_kind() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        case.accept(&research(hourly("2027-03-01T11:00:00Z", 5)?))?;
        let quiet = AssistantAutomationEdit {
            notify_changes: Some(false),
            ..KEEP
        };
        case.access = REMINDERS;
        assert!(!permitted(
            &case.access,
            &research(hourly("2027-03-01T11:00:00Z", 5)?)
        ));
        assert!(case.protected(&edit("watch", 1, quiet)));
        assert!(!case.shown("watch")?.can_edit && case.shown("one")?.can_edit);
        case.access = RESEARCH;
        assert!(!permitted(&case.access, &reminder(once()?)));
        let later = AssistantAutomationEdit {
            timing: Some(once()?),
            ..KEEP
        };
        assert!(case.protected(&edit("one", 1, later)));
        Ok(())
    }

    #[test]
    fn a_reminder_never_gains_a_source_or_term() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        for change in [
            AssistantAutomationEdit {
                url: Some(PAGE_URL.into()),
                ..KEEP
            },
            AssistantAutomationEdit {
                term: Some("strike".into()),
                ..KEEP
            },
            AssistantAutomationEdit {
                timing: Some(hourly("2027-03-01T11:00:00Z", 5)?),
                ..KEEP
            },
        ] {
            assert!(case.protected(&edit("one", 1, change)));
        }
        Ok(())
    }

    #[test]
    fn a_changed_research_source_needs_a_current_egress_approval() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&research(hourly("2027-03-01T11:00:00Z", 5)?))?;
        let other = |url: &str| AssistantAutomationEdit {
            url: Some(url.into()),
            ..KEEP
        };
        assert!(case.protected(&edit("watch", 1, other("https://example.net/"))));
        case.now = at("2027-03-01T10:40:00Z")?;
        let next = "https://example.org/other";
        let staged = case.accept(&edit("watch", 1, other(next)))?;
        assert!(staged.message.is_none());
        assert_eq!(staged.research.ok_or("egress")?.url, next);
        let approved_at = case.now;
        let entry = case.entry("watch")?;
        assert_eq!(entry.approved_at, approved_at);
        let approval = entry.approval;
        let plan = entry.plan.clone();
        assert_eq!(
            approval,
            standing_approval(case.scope, &case.binding, &plan)?
        );
        Ok(())
    }

    #[test]
    fn a_foreign_schedule_looks_like_a_missing_one() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        case.entry("one")?.binding.enrollment = 2;
        assert!(case.protected(&resume("one", 1, None)));
        assert!(case.protected(&resume("none", 1, None)));
        assert!(case.protected(&reminder(once()?)));
        Ok(())
    }

    #[test]
    fn preview_and_apply_lead_to_the_same_schedule() -> TestResult {
        let mut preview = Case::new()?;
        let mut apply = Case::new()?;
        let change = research(hourly("2027-03-01T11:00:00Z", 5)?);
        let first = preview.accept(&change)?;
        apply.now = at("2027-03-01T10:32:00Z")?;
        let second = apply.accept(&change)?;
        assert!(first.row == second.row && first.next == second.next);
        assert!(first.research == second.research);
        assert!(matches!(
            apply.stage(&change),
            Err(RejectedChange::Conflict)
        ));
        Ok(())
    }

    #[test]
    fn the_shown_daily_use_never_exceeds_the_schedule() -> TestResult {
        let mut case = Case::new()?;
        let mut requests = |timing: Timing| -> TestResult<u16> {
            let staged = case.accept(&research(timing))?;
            case.state.agenda.entries.clear();
            for grant in &mut case.state.scheduling {
                grant.reminders.clear();
            }
            Ok(staged.research.ok_or("egress")?.daily_requests.get())
        };
        let every = |seconds, max_runs| -> TestResult<Timing> {
            Ok(Timing::Interval {
                first_due: at("2027-03-01T11:00:00Z")?,
                time_zone: "UTC".into(),
                seconds,
                max_runs,
                expires_at: at("2027-05-10T00:00:00Z")?,
            })
        };
        assert_eq!(requests(every(300, 64)?)?, 24);
        assert_eq!(requests(every(300, 5)?)?, 5);
        assert_eq!(requests(every(86_400, 5)?)?, 1);
        for (wall_minute, expected) in [(8 * 60, 1), (23 * 60 + 58, 2)] {
            assert_eq!(
                requests(Timing::Calendar {
                    recurrence: AssistantRecurrence {
                        time_zone: "UTC".into(),
                        rule: AssistantRecurrenceRule::Daily {},
                        wall_minute,
                        end: count(4),
                        jitter_seconds: 300,
                    },
                    starts_at: at("2027-03-01T10:00:00Z")?,
                    expires_at: at("2027-03-20T00:00:00Z")?,
                })?,
                expected
            );
        }
        Ok(())
    }
}
