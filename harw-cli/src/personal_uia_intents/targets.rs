//! One adapter for each target feature. The feature keeps its own right, its
//! own preview and its own commit, and nothing here goes around them.
//! [`preview`] never changes anything. [`apply`] sends each change at most
//! once with the review of that preview, and an answer that got lost is
//! uncertain, never a failure.
//!
//! No lock of the proposals may be held around a call: the features take their
//! own locks.

use std::num::NonZeroU64;

use harw_protocol::uia::{
    ASSISTANT_MEMORY_BYTES, ASSISTANT_REMINDER_BYTES, ASSISTANT_WATCH_MIN_POLL_SECS,
    AssistantAutomationAction, AssistantAutomationChange, AssistantAutomationReply,
    AssistantAutomationRequest, AssistantAutomationResult, AssistantAutomationSource,
    AssistantAutomationTiming, AssistantChecklistItem, AssistantInstanceKey,
    AssistantIntentBlock as Block, AssistantIntentBody as Body, AssistantIntentCondition,
    AssistantIntentEnd, AssistantIntentQuestion as Question, AssistantIntentRepeat as Repeat,
    AssistantIntentRule, AssistantIntentTarget as Target, AssistantIntentTargetKind as Kind,
    AssistantIntentWish as Wish, AssistantLearningControlAction, AssistantLearningControlChange,
    AssistantLearningControlReply, AssistantLearningControlRequest, AssistantLearningControlResult,
    AssistantLearningRefusal, AssistantMemoryAction, AssistantMemoryProfileAction,
    AssistantMemoryReply, AssistantMemoryRequest, AssistantMemoryResult, AssistantNoteContent,
    AssistantNotebook2Action, AssistantNotebook2Change, AssistantNotebook2Edit,
    AssistantNotebook2Reply, AssistantNotebook2Request, AssistantNotebook2Result,
    AssistantPersonaChange, AssistantPersonaEditorAction, AssistantPersonaEditorReply,
    AssistantPersonaEditorRequest, AssistantPersonaEditorResult, AssistantRecurrence,
    AssistantRecurrenceEnd, AssistantRecurrenceRule, AssistantScheduleChange,
    AssistantScheduleStatus, AssistantSchedulingAction, AssistantSchedulingReply,
    AssistantSchedulingRequest, AssistantSchedulingResult, AssistantWatchChange,
    AssistantWatchEvent, AssistantWatchField, AssistantWatchPredicate, AssistantWatchSource,
    AssistantWatchesAction, AssistantWatchesReply, AssistantWatchesRequest, AssistantWatchesResult,
    AssistantWeekday, AssistantWorkChange, AssistantWorkControlAction, AssistantWorkControlReply,
    AssistantWorkControlRequest, AssistantWorkControlResult, AssistantWorkOutcome,
    AssistantWorkReceipt,
};
use harw_session_host::{
    AssistantAdmission, HostError, PersistentUiaReviewTargets,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::ContentDigest;
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, Time},
    tz::TimeZone,
};
use serde::Serialize;

use super::{
    rules::{MAX_TOPIC_BYTES, includes},
    storage::{NoteStep, Row},
};

/// The horizon of every schedule. It starts with the proposal, so that a
/// second preview finds the same end.
const HORIZON: SignedDuration = SignedDuration::from_hours(366 * 24);
/// A reminder that could not be delivered on time is still useful for so long.
const LATE: SignedDuration = SignedDuration::from_hours(7 * 24);
const MAX_REMINDERS: usize = 366;
const MAX_RESEARCH: usize = 64;
/// More pages than any list of schedules has.
const MAX_PAGES: usize = 32;
const LABEL_CHARS: usize = 96;

/// Why a target feature gave no answer.
pub(super) enum Failure {
    /// The feature is not installed.
    Missing,
    /// The request does not fit the feature, so it was never sent.
    Unsent,
    Host(HostError),
}

type Asked<T> = Result<T, Failure>;

/// The review interfaces of the target features for one admitted device.
pub(super) trait Ports {
    fn persona(&self, action: AssistantPersonaEditorAction) -> Asked<AssistantPersonaEditorReply>;
    fn learning(
        &self,
        action: AssistantLearningControlAction,
    ) -> Asked<AssistantLearningControlReply>;
    fn memory(
        &self,
        sharing: Option<NonZeroU64>,
        action: AssistantMemoryAction,
    ) -> Asked<AssistantMemoryReply>;
    fn notebook(
        &self,
        sharing: Option<NonZeroU64>,
        action: AssistantNotebook2Action,
    ) -> Asked<AssistantNotebook2Reply>;
    fn automation(
        &self,
        sharing: Option<NonZeroU64>,
        action: AssistantAutomationAction,
    ) -> Asked<AssistantAutomationReply>;
    fn scheduling(
        &self,
        sharing: Option<NonZeroU64>,
        action: AssistantSchedulingAction,
    ) -> Asked<AssistantSchedulingReply>;
    fn work(&self, action: AssistantWorkControlAction) -> Asked<AssistantWorkControlReply>;
    fn watches(
        &self,
        sharing: Option<NonZeroU64>,
        action: AssistantWatchesAction,
    ) -> Asked<AssistantWatchesReply>;
    /// Whether the owner lets new work start now.
    fn admits_work(&self) -> bool;
}

/// The installed features, looked up at the moment of use, because some of
/// them are installed after this one.
pub(super) struct Reach<'a> {
    pub(super) targets: &'a PersistentUiaReviewTargets,
    pub(super) catalog: &'a PersonalUiaCatalog,
    pub(super) admission: &'a AssistantAdmission,
    pub(super) record: &'a PersonalUiaRecord,
    pub(super) attached: &'a dyn Fn() -> bool,
}

/// The same device, grant and configuration as for the proposal itself. Both
/// directions are checked, as the carrier would do it.
macro_rules! ask {
    ($reach:ident, $feature:ident, $request:ident { $($field:ident),* }) => {{
        let provider = $reach.targets.$feature().ok_or(Failure::Missing)?;
        let request = $request {
            instance: $reach.admission.instance().clone(),
            definition: $reach.record.definition.clone(),
            config_revision: $reach.record.config_revision,
            grant_revision: $reach.admission.grant_revision(),
            $($field),*
        };
        request.validate().map_err(|_| Failure::Unsent)?;
        let (reply, _) = provider
            .execute($reach.admission, $reach.record, &request, $reach.attached)
            .map_err(Failure::Host)?;
        reply
            .validate_for(&request)
            .map_err(|_| Failure::Host(HostError::Revoked))?;
        Ok(reply)
    }};
}

impl Ports for Reach<'_> {
    fn persona(&self, action: AssistantPersonaEditorAction) -> Asked<AssistantPersonaEditorReply> {
        ask!(
            self,
            persona_editor,
            AssistantPersonaEditorRequest { action }
        )
    }

    fn learning(
        &self,
        action: AssistantLearningControlAction,
    ) -> Asked<AssistantLearningControlReply> {
        ask!(
            self,
            learning_control,
            AssistantLearningControlRequest { action }
        )
    }

    fn memory(
        &self,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantMemoryAction,
    ) -> Asked<AssistantMemoryReply> {
        ask!(
            self,
            memory,
            AssistantMemoryRequest {
                sharing_revision,
                action
            }
        )
    }

    fn notebook(
        &self,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantNotebook2Action,
    ) -> Asked<AssistantNotebook2Reply> {
        ask!(
            self,
            notebook2,
            AssistantNotebook2Request {
                sharing_revision,
                action
            }
        )
    }

    fn automation(
        &self,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantAutomationAction,
    ) -> Asked<AssistantAutomationReply> {
        ask!(
            self,
            automation,
            AssistantAutomationRequest {
                sharing_revision,
                action
            }
        )
    }

    fn scheduling(
        &self,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantSchedulingAction,
    ) -> Asked<AssistantSchedulingReply> {
        ask!(
            self,
            scheduling,
            AssistantSchedulingRequest {
                sharing_revision,
                action
            }
        )
    }

    fn work(&self, action: AssistantWorkControlAction) -> Asked<AssistantWorkControlReply> {
        ask!(self, work_control, AssistantWorkControlRequest { action })
    }

    fn watches(
        &self,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantWatchesAction,
    ) -> Asked<AssistantWatchesReply> {
        ask!(
            self,
            watches,
            AssistantWatchesRequest {
                sharing_revision,
                action
            }
        )
    }

    fn admits_work(&self) -> bool {
        self.catalog.require_new_work(self.record).is_ok()
    }
}

/// Why there is nothing to confirm now.
#[derive(Debug, PartialEq)]
pub(super) enum Stop {
    Refused(Block),
    /// The target is not as the proposal says.
    Conflict,
    /// The proposal misses a part again, for example because its time passed.
    Ask(Question),
    Host(HostError),
}

/// Asking changed nothing, so every error is only an answer.
impl From<Failure> for Stop {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Missing | Failure::Unsent => Self::Refused(Block::NotSupported),
            Failure::Host(HostError::Revoked | HostError::Denied(_) | HostError::NotFound) => {
                Self::Refused(Block::NotEnrolled)
            }
            Failure::Host(error) => Self::Host(error),
        }
    }
}

/// The review of the target feature for exactly one change.
struct Reviewed {
    review: String,
    until: Timestamp,
}

enum Step {
    Persona {
        expected: u64,
        change: AssistantPersonaChange,
        reviewed: Reviewed,
        share_name: bool,
    },
    Learning {
        expected: u64,
        change: AssistantLearningControlChange,
        reviewed: Reviewed,
    },
    Memory {
        sharing: NonZeroU64,
        space: String,
        fact: String,
        expected: u64,
        text: String,
    },
    Note {
        sharing: NonZeroU64,
        change: AssistantNotebook2Change,
        reviewed: Reviewed,
    },
    /// First the note, then the schedule that names it.
    Schedule {
        sharing: NonZeroU64,
        change: AssistantNotebook2Change,
        reviewed: Reviewed,
        schedules: NonZeroU64,
        timing: AssistantAutomationTiming,
        /// Address and term. None for a reminder.
        source: Option<(String, String)>,
    },
    CancelSchedule {
        sharing: NonZeroU64,
        change: AssistantScheduleChange,
        reviewed: Reviewed,
    },
    Work {
        change: AssistantWorkChange,
        reviewed: Reviewed,
    },
    Watch {
        sharing: NonZeroU64,
        change: AssistantWatchChange,
        reviewed: Reviewed,
    },
}

/// A change as the target feature reviewed it.
pub(super) struct Plan {
    /// Everything the review shows without its token and its time, so that a
    /// second review can be compared with the first one.
    pub(super) substance: ContentDigest,
    /// None if the feature has no preview of its own.
    pub(super) until: Option<Timestamp>,
    step: Step,
}

impl Plan {
    fn new(substance: ContentDigest, step: Step) -> Self {
        let until = match &step {
            Step::Memory { .. } => None,
            Step::Persona { reviewed, .. }
            | Step::Learning { reviewed, .. }
            | Step::Note { reviewed, .. }
            | Step::Schedule { reviewed, .. }
            | Step::CancelSchedule { reviewed, .. }
            | Step::Work { reviewed, .. }
            | Step::Watch { reviewed, .. } => Some(reviewed.until),
        };
        Self {
            substance,
            until,
            step,
        }
    }
}

fn substance(shown: &impl Serialize) -> Result<ContentDigest, Stop> {
    digest(shown).ok_or(Stop::Host(HostError::Revoked))
}

fn digest(value: &impl Serialize) -> Option<ContentDigest> {
    serde_json::to_vec(value)
        .ok()
        .map(|bytes| ContentDigest::of(&bytes))
}

/// The ID of the new object in the target feature. It follows from the
/// proposal, so a second object for the same one cannot exist.
fn derived(row: &Row) -> String {
    format!("chat-{}", row.id.get(..40).unwrap_or(&row.id))
}

/// Names the change at features that keep the request.
pub(super) fn request_id(row: &Row) -> String {
    format!("intent-{}", row.id)
}

fn refused<T>(block: Block) -> Result<T, Stop> {
    Err(Stop::Refused(block))
}

/// Only reads and previews.
pub(super) fn preview(ports: &dyn Ports, row: &Row, now: Timestamp) -> Result<Plan, Stop> {
    match &row.body {
        Body::PersonaPatch { fields } => persona(
            ports,
            AssistantPersonaChange::Edit {
                fields: fields.clone(),
            },
        ),
        Body::LearningWish {
            wish: Wish::SkipConversation {},
        } => skip(ports),
        Body::LearningWish {
            wish:
                Wish::Remember {
                    text,
                    scope: None,
                    context,
                },
        } => {
            let text = context
                .as_ref()
                .map_or_else(|| text.clone(), |context| format!("{context}: {text}"));
            remember(ports, row, text)
        }
        Body::Correct { target, text } => correct(ports, target, text),
        Body::Note { text } => note(ports, row, plain(text)),
        Body::Checklist { title, items } => note(
            ports,
            row,
            AssistantNoteContent {
                title: title.clone(),
                text: title.clone().unwrap_or_else(|| items.join("\n")),
                tags: Vec::new(),
                checklist: items
                    .iter()
                    .map(|item| AssistantChecklistItem {
                        text: item.clone(),
                        done: false,
                    })
                    .collect(),
            },
        ),
        Body::Remind {
            text,
            due_at: Some(due_at),
            time_zone,
            repeat,
        } => {
            if text.len() > ASSISTANT_REMINDER_BYTES || !clear(text) {
                return refused(Block::NotSupported);
            }
            let when = (*due_at, time_zone.as_str(), repeat.as_ref());
            schedule(ports, row, text, when, None, now)
        }
        Body::Research {
            topic,
            url: Some(url),
            due_at: Some(due_at),
            time_zone,
            repeat: Some(repeat),
        } => {
            let term = topic.trim();
            // The schedule takes only a plain address. Its own preview needs the
            // note first, so everything known is checked before that.
            if term.len() > MAX_TOPIC_BYTES || !clear(term) || url.contains(['?', '#', '\\']) {
                return refused(Block::NotSupported);
            }
            let when = (*due_at, time_zone.as_str(), Some(repeat));
            let source = (url.clone(), term.to_owned());
            schedule(ports, row, term, when, Some(source), now)
        }
        Body::Cancel {
            target: Some(target),
        } if target.kind == Kind::Schedule => cancel_schedule(ports, target),
        Body::Cancel {
            target: Some(target),
        } if target.kind == Kind::Work => cancel_work(ports, target),
        Body::Execute {
            objective,
            workspace,
        } => execute(ports, row, objective, workspace.as_ref()),
        Body::Watch {
            target: Some(target),
            condition,
            expires_at,
        } if target.kind == Kind::Work => watch(ports, row, target, *condition, *expires_at),
        _ => refused(Block::NotSupported),
    }
}

fn plain(text: &str) -> AssistantNoteContent {
    AssistantNoteContent {
        title: None,
        text: text.to_owned(),
        tags: Vec::new(),
        checklist: Vec::new(),
    }
}

fn persona(ports: &dyn Ports, change: AssistantPersonaChange) -> Result<Plan, Stop> {
    use AssistantPersonaEditorResult as R;
    let shown = ports.persona(AssistantPersonaEditorAction::Show {})?;
    if !shown.writable {
        return refused(Block::NotEnrolled);
    }
    let expected = shown.persona_revision;
    let reply = ports.persona(AssistantPersonaEditorAction::Preview {
        expected,
        change: change.clone(),
    })?;
    match reply.result {
        R::Review {
            review,
            review_until,
            changes,
            learned_changes,
            name_becomes_visible,
            unmapped,
            unmapped_more,
        } => {
            let seen = substance(&(
                "persona",
                expected,
                changes,
                learned_changes,
                name_becomes_visible,
                unmapped,
                unmapped_more,
            ))?;
            Ok(Plan::new(
                seen,
                Step::Persona {
                    expected,
                    change,
                    reviewed: Reviewed {
                        review,
                        until: review_until,
                    },
                    share_name: name_becomes_visible,
                },
            ))
        }
        R::Protected {} => refused(Block::NotEnrolled),
        R::Refused { .. } => refused(Block::NotSupported),
        _ => Err(Stop::Conflict),
    }
}

fn skip(ports: &dyn Ports) -> Result<Plan, Stop> {
    use AssistantLearningControlResult as R;
    let shown = ports.learning(AssistantLearningControlAction::Status { thread: None })?;
    if !shown.writable {
        return refused(Block::NotEnrolled);
    }
    let expected = shown.generation;
    let change = AssistantLearningControlChange::Conversation {
        thread: None,
        remember: false,
    };
    let reply = ports.learning(AssistantLearningControlAction::Preview {
        expected,
        change: change.clone(),
    })?;
    match reply.result {
        R::Review {
            review,
            review_until,
            discards,
            preferences_removed,
        } => {
            let seen = substance(&("learning", expected, discards, preferences_removed))?;
            Ok(Plan::new(
                seen,
                Step::Learning {
                    expected,
                    change,
                    reviewed: Reviewed {
                        review,
                        until: review_until,
                    },
                },
            ))
        }
        R::Protected {}
        | R::Refused {
            reason: AssistantLearningRefusal::NotPermitted,
        } => refused(Block::NotEnrolled),
        R::Refused { .. } => refused(Block::NotSupported),
        _ => Err(Stop::Conflict),
    }
}

/// The only space in which this conversation may remember something. The
/// device selects it, and the pin of the conversation can close it. There is
/// no other store to fall back to.
fn own_space(ports: &dyn Ports) -> Result<(NonZeroU64, String, (u64, u64, u64)), Stop> {
    let shown = ports.memory(None, AssistantMemoryAction::Overview)?;
    let sharing = shown.sharing_revision;
    let AssistantMemoryResult::Overview {
        revision,
        write: Some(space),
        ..
    } = shown.result
    else {
        return refused(Block::NotEnrolled);
    };
    if !shown.writable || !shown.access.save {
        return refused(Block::NotEnrolled);
    }
    let action = AssistantMemoryAction::Profile {
        action: AssistantMemoryProfileAction::Inspect,
    };
    let AssistantMemoryResult::Profile { profile } = ports.memory(None, action)?.result else {
        return refused(Block::NotEnrolled);
    };
    if profile.write.as_ref() != Some(&space) {
        return refused(Block::NotEnrolled);
    }
    let seen = (revision, profile.revision, profile.selection_revision);
    Ok((sharing, space, seen))
}

/// Holds nothing that looks like a secret.
fn clear(text: &str) -> bool {
    harw_memory::facts::redact(text) == text
}

/// The memory answers another text with an error, after which nobody could tell
/// whether it was stored.
fn storable(text: &str) -> bool {
    text.len() <= ASSISTANT_MEMORY_BYTES && clear(text)
}

fn remember(ports: &dyn Ports, row: &Row, text: String) -> Result<Plan, Stop> {
    if !storable(&text) {
        return refused(Block::NotSupported);
    }
    let (sharing, space, seen) = own_space(ports)?;
    let fact = derived(row);
    let seen = substance(&("memory", &space, &fact, 0, &text, sharing, seen))?;
    Ok(Plan::new(
        seen,
        Step::Memory {
            sharing,
            space,
            fact,
            expected: 0,
            text,
        },
    ))
}

fn correct(ports: &dyn Ports, target: &Target, text: &str) -> Result<Plan, Stop> {
    let (Some((space, fact)), Some(expected)) = (target.id.split_once(':'), target.revision) else {
        return refused(Block::NotSupported);
    };
    if !storable(text) {
        return refused(Block::NotSupported);
    }
    let shown = ports.memory(None, AssistantMemoryAction::Overview)?;
    if !shown.writable || !shown.access.save {
        return refused(Block::NotEnrolled);
    }
    let sharing = shown.sharing_revision;
    let action = AssistantMemoryAction::Get {
        space: space.to_owned(),
        fact: fact.to_owned(),
    };
    let AssistantMemoryResult::Record { row, text: old } =
        ports.memory(Some(sharing), action)?.result
    else {
        return Err(Stop::Conflict);
    };
    if row.revision != expected {
        return Err(Stop::Conflict);
    }
    if !row.can_save {
        return refused(Block::NotEnrolled);
    }
    let seen = substance(&("memory", space, fact, expected, text, sharing, old))?;
    Ok(Plan::new(
        seen,
        Step::Memory {
            sharing,
            space: space.to_owned(),
            fact: fact.to_owned(),
            expected,
            text: text.to_owned(),
        },
    ))
}

/// The review of a new note, and the sharing revision it belongs to.
fn reviewed_note(
    ports: &dyn Ports,
    row: &Row,
    content: AssistantNoteContent,
) -> Result<(NonZeroU64, AssistantNotebook2Change, Reviewed), Stop> {
    use AssistantNotebook2Result as R;
    let shown = ports.notebook(None, first_notes())?;
    if !shown.writable {
        return refused(Block::NotEnrolled);
    }
    let sharing = shown.sharing_revision;
    let change = AssistantNotebook2Change {
        id: derived(row),
        expected: 0,
        edit: AssistantNotebook2Edit::Save { content },
        schedules: None,
    };
    let action = AssistantNotebook2Action::Preview {
        change: change.clone(),
    };
    match ports.notebook(Some(sharing), action)?.result {
        R::Review {
            review,
            review_until,
            ..
        } => Ok((
            sharing,
            change,
            Reviewed {
                review,
                until: review_until,
            },
        )),
        R::Protected { .. } => refused(Block::NotEnrolled),
        _ => Err(Stop::Conflict),
    }
}

fn first_notes() -> AssistantNotebook2Action {
    AssistantNotebook2Action::List {
        query: String::new(),
        archived: false,
        offset: 0,
    }
}

fn note(ports: &dyn Ports, row: &Row, content: AssistantNoteContent) -> Result<Plan, Stop> {
    let (sharing, change, reviewed) = reviewed_note(ports, row, content)?;
    let seen = substance(&("note", &change, sharing))?;
    Ok(Plan::new(
        seen,
        Step::Note {
            sharing,
            change,
            reviewed,
        },
    ))
}

/// The first run, its zone and the repetition.
type Wanted<'a> = (Timestamp, &'a str, Option<&'a Repeat>);

fn schedule(
    ports: &dyn Ports,
    row: &Row,
    text: &str,
    when: Wanted<'_>,
    source: Option<(String, String)>,
    now: Timestamp,
) -> Result<Plan, Stop> {
    let shown = ports.automation(None, AssistantAutomationAction::Page { offset: 0 })?;
    let allowed = if source.is_some() {
        shown.access.research
    } else {
        shown.access.reminders
    };
    if !allowed {
        return refused(Block::NotEnrolled);
    }
    let runs = if source.is_some() {
        MAX_RESEARCH
    } else {
        MAX_REMINDERS
    };
    let timing = timing(when, row.created_at, shown.expires_at, runs, now)?;
    if source.is_some() && matches!(timing, AssistantAutomationTiming::Once { .. }) {
        return refused(Block::NotSupported);
    }
    let (sharing, change, reviewed) = reviewed_note(ports, row, plain(text))?;
    let seen = substance(&(
        "schedule",
        &change,
        &timing,
        &source,
        sharing,
        shown.sharing_revision,
    ))?;
    Ok(Plan::new(
        seen,
        Step::Schedule {
            sharing,
            change,
            reviewed,
            schedules: shown.sharing_revision,
            timing,
            source,
        },
    ))
}

/// `granted` is the end of the device's right. No schedule outlives it.
fn timing(
    (due_at, zone, repeat): Wanted<'_>,
    created: Timestamp,
    granted: Timestamp,
    runs: usize,
    now: Timestamp,
) -> Result<AssistantAutomationTiming, Stop> {
    let ends = |at: Timestamp, after: SignedDuration| {
        at.checked_add(after)
            .map_err(|_| Stop::Refused(Block::NotSupported))
    };
    let limit = granted.min(ends(created, HORIZON)?);
    let several =
        |repeat: &&Repeat| !matches!(repeat.end, Some(AssistantIntentEnd::Count { runs: 1 }));
    let Some(repeat) = repeat.filter(several) else {
        if due_at <= now {
            return Err(Stop::Ask(Question::Time));
        }
        let expires_at = limit.min(ends(due_at, LATE)?);
        if due_at >= expires_at {
            return refused(Block::NotEnrolled);
        }
        return Ok(AssistantAutomationTiming::Once {
            due_at,
            time_zone: zone.to_owned(),
            expires_at,
        });
    };
    if due_at >= limit {
        return refused(Block::NotEnrolled);
    }
    let Ok(place) = TimeZone::get(zone) else {
        return refused(Block::NotSupported);
    };
    let first = place.to_datetime(due_at);
    let clock = first.time();
    let end = match &repeat.end {
        Some(AssistantIntentEnd::Count { runs: wanted }) => {
            if !(2..=runs).contains(&usize::from(*wanted)) {
                return refused(Block::NotSupported);
            }
            AssistantRecurrenceEnd::Count { runs: *wanted }
        }
        end => {
            let until = match end {
                Some(AssistantIntentEnd::Until { at }) => (*at).min(limit),
                _ => limit,
            };
            match last(&repeat.rule, (first.date(), clock), &place, until, runs) {
                Some(date) => AssistantRecurrenceEnd::Until { date },
                // One run or none is no repetition.
                None => return refused(Block::NotEnrolled),
            }
        }
    };
    let wall_minute = u16::try_from(i32::from(clock.hour()) * 60 + i32::from(clock.minute()))
        .map_err(|_| Stop::Refused(Block::NotSupported))?;
    Ok(AssistantAutomationTiming::Calendar {
        recurrence: AssistantRecurrence {
            time_zone: zone.to_owned(),
            rule: recurrence(&repeat.rule),
            wall_minute,
            end,
            jitter_seconds: 0,
        },
        starts_at: due_at,
        expires_at: limit,
    })
}

/// The last date whose run still lies before `until`, for at most `runs` runs.
fn last(
    rule: &AssistantIntentRule,
    (start, clock): (Date, Time),
    zone: &TimeZone,
    until: Timestamp,
    runs: usize,
) -> Option<Date> {
    let dates: Vec<Date> = std::iter::successors(Some(start), |date| date.tomorrow().ok())
        .take_while(|date| {
            zone.to_ambiguous_timestamp(date.to_datetime(clock))
                .compatible()
                .is_ok_and(|at| at < until)
        })
        .filter(|date| includes(rule, *date))
        .take(runs)
        .collect();
    if dates.len() < 2 {
        return None;
    }
    dates.last().copied()
}

fn recurrence(rule: &AssistantIntentRule) -> AssistantRecurrenceRule {
    match rule {
        AssistantIntentRule::Daily {} => AssistantRecurrenceRule::Daily {},
        AssistantIntentRule::MonthDay { day } => AssistantRecurrenceRule::MonthDay { day: *day },
        AssistantIntentRule::Weekdays { days } => AssistantRecurrenceRule::Weekdays {
            // The schedule knows only the order of the week.
            days: [
                AssistantWeekday::Monday,
                AssistantWeekday::Tuesday,
                AssistantWeekday::Wednesday,
                AssistantWeekday::Thursday,
                AssistantWeekday::Friday,
                AssistantWeekday::Saturday,
                AssistantWeekday::Sunday,
            ]
            .into_iter()
            .filter(|day| days.iter().any(|wanted| *wanted as u8 == *day as u8))
            .collect(),
        },
    }
}

fn cancel_schedule(ports: &dyn Ports, target: &Target) -> Result<Plan, Stop> {
    use AssistantSchedulingResult as R;
    let mut sharing = None;
    let mut offset = 0;
    let mut found = None;
    for _ in 0..MAX_PAGES {
        let shown = ports.scheduling(sharing, AssistantSchedulingAction::Inspect { offset })?;
        if !shown.writable {
            return refused(Block::NotEnrolled);
        }
        sharing = Some(shown.sharing_revision);
        let R::View {
            rows,
            busy,
            next_offset,
        } = shown.result
        else {
            return Err(Stop::Conflict);
        };
        if let Some(row) = rows.into_iter().find(|row| row.id == target.id) {
            if busy.contains(&row.id) {
                return Err(Stop::Host(HostError::Busy("Schedule is running".into())));
            }
            found = Some(row);
            break;
        }
        match next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    let (Some(sharing), Some(row)) = (sharing, found) else {
        return Err(Stop::Conflict);
    };
    if !matches!(
        row.status,
        AssistantScheduleStatus::Scheduled | AssistantScheduleStatus::Paused
    ) {
        return Err(Stop::Conflict);
    }
    let change = AssistantScheduleChange::Cancel {
        id: row.id.clone(),
        expected: row.revision,
    };
    let action = AssistantSchedulingAction::Preview {
        change: change.clone(),
    };
    match ports.scheduling(Some(sharing), action)?.result {
        R::Review {
            review,
            review_until,
            ..
        } => {
            let seen = substance(&("cancel_schedule", &row, sharing))?;
            Ok(Plan::new(
                seen,
                Step::CancelSchedule {
                    sharing,
                    change,
                    reviewed: Reviewed {
                        review,
                        until: review_until,
                    },
                },
            ))
        }
        R::Protected => refused(Block::NotEnrolled),
        _ => Err(Stop::Conflict),
    }
}

fn cancel_work(ports: &dyn Ports, target: &Target) -> Result<Plan, Stop> {
    let shown = ports.work(AssistantWorkControlAction::Inspect {
        work: Some(target.id.clone()),
    })?;
    if !shown.rights.cancel {
        return refused(Block::NotEnrolled);
    }
    let AssistantWorkControlResult::View {
        target: Some(work), ..
    } = shown.result
    else {
        return Err(Stop::Conflict);
    };
    if !work.can_cancel {
        return Err(Stop::Conflict);
    }
    reviewed_work(
        ports,
        AssistantWorkChange::Cancel {
            work: work.work.clone(),
            expected: work.revision,
            lease_epoch: work.lease_epoch,
        },
    )
}

fn execute(
    ports: &dyn Ports,
    row: &Row,
    objective: &str,
    workspace: Option<&String>,
) -> Result<Plan, Stop> {
    if !ports.admits_work() {
        return refused(Block::Paused);
    }
    reviewed_work(
        ports,
        AssistantWorkChange::Admit {
            source: row.message.clone(),
            source_digest: row.digest,
            thread: None,
            objective: objective.to_owned(),
            workspace: workspace.cloned(),
        },
    )
}

fn reviewed_work(ports: &dyn Ports, change: AssistantWorkChange) -> Result<Plan, Stop> {
    use AssistantWorkControlResult as R;
    let action = AssistantWorkControlAction::Preview {
        change: change.clone(),
    };
    match ports.work(action)?.result {
        R::Review {
            review,
            review_until,
            target,
            workspace,
        } => {
            let seen = substance(&("work", &change, target, workspace))?;
            Ok(Plan::new(
                seen,
                Step::Work {
                    change,
                    reviewed: Reviewed {
                        review,
                        until: review_until,
                    },
                },
            ))
        }
        R::Protected => refused(Block::NotEnrolled),
        _ => Err(Stop::Conflict),
    }
}

fn watch(
    ports: &dyn Ports,
    row: &Row,
    target: &Target,
    condition: AssistantIntentCondition,
    expires_at: Option<Timestamp>,
) -> Result<Plan, Stop> {
    use AssistantWatchesResult as R;
    let shown = ports.watches(None, first_watch())?;
    if !shown.writable {
        return refused(Block::NotEnrolled);
    }
    let sharing = shown.sharing_revision;
    let on = |event| AssistantWatchPredicate::Events { on: vec![event] };
    let change = AssistantWatchChange::Create {
        id: derived(row),
        source: AssistantWatchSource::Work {
            work: target.id.clone(),
        },
        predicate: match condition {
            AssistantIntentCondition::NeedsInput => on(AssistantWatchEvent::Waiting),
            AssistantIntentCondition::Completed => on(AssistantWatchEvent::Completed),
            AssistantIntentCondition::Failed => on(AssistantWatchEvent::Failed),
            AssistantIntentCondition::Stale => on(AssistantWatchEvent::Stale),
            AssistantIntentCondition::Changed => AssistantWatchPredicate::Change {
                fields: vec![AssistantWatchField::State],
                poll_seconds: ASSISTANT_WATCH_MIN_POLL_SECS,
            },
        },
        expires_at,
        max_events: None,
    };
    let action = AssistantWatchesAction::Preview {
        change: change.clone(),
    };
    match ports.watches(Some(sharing), action)?.result {
        R::Review {
            review,
            review_until,
            label,
        } => {
            let seen = substance(&("watch", &change, label, sharing))?;
            Ok(Plan::new(
                seen,
                Step::Watch {
                    sharing,
                    change,
                    reviewed: Reviewed {
                        review,
                        until: review_until,
                    },
                },
            ))
        }
        R::Protected => refused(Block::NotEnrolled),
        _ => Err(Stop::Conflict),
    }
}

fn first_watch() -> AssistantWatchesAction {
    AssistantWatchesAction::Page {
        after: None,
        limit: 1,
    }
}

/// The end of the one attempt.
pub(super) enum Done {
    /// The target feature recorded the change.
    Applied {
        target: Target,
        receipt: ContentDigest,
    },
    /// Certainly not carried out.
    Failed,
    /// Nobody knows. It is never tried again.
    Uncertain,
}

/// The answer of a feature, or how a missing one ends the attempt.
fn answered<T>(reply: Asked<T>) -> Result<T, Done> {
    reply.map_err(|failure| match failure {
        Failure::Missing | Failure::Unsent => Done::Failed,
        Failure::Host(_) => Done::Uncertain,
    })
}

/// Carries out exactly the reviewed change. The caller has stored before that
/// it starts, and calls this once. `noted` stores the first of two steps.
pub(super) fn apply(
    ports: &dyn Ports,
    key: &AssistantInstanceKey,
    row: &Row,
    plan: Plan,
    noted: &mut dyn FnMut(NoteStep) -> Result<(), HostError>,
) -> Done {
    let result = match plan.step {
        Step::Schedule {
            sharing,
            change,
            reviewed,
            schedules,
            timing,
            source,
        } => apply_schedule(
            ports,
            key,
            row,
            (sharing, change, reviewed),
            (schedules, timing, source),
            noted,
        ),
        step => apply_one(ports, key, row, step),
    };
    result.unwrap_or_else(|end| end)
}

fn apply_one(
    ports: &dyn Ports,
    key: &AssistantInstanceKey,
    row: &Row,
    step: Step,
) -> Result<Done, Done> {
    let done = |target: Target, receipt: Option<ContentDigest>| match receipt {
        Some(receipt) => Done::Applied { target, receipt },
        None => Done::Uncertain,
    };
    // The assistant itself is the object of these two changes.
    let own = |kind, revision| {
        let id = key.instance_id.as_str();
        target(kind, id, Some(revision), id)
    };
    Ok(match step {
        Step::Persona {
            expected,
            change,
            reviewed,
            share_name,
        } => {
            let reply = answered(ports.persona(AssistantPersonaEditorAction::Apply {
                expected,
                change,
                review: reviewed.review,
                review_until: reviewed.until,
                request_id: request_id(row),
                share_name,
            }))?;
            match reply.result {
                AssistantPersonaEditorResult::Applied {
                    revision, receipt, ..
                } => done(own(Kind::Persona, revision), Some(receipt)),
                _ => Done::Failed,
            }
        }
        Step::Learning {
            expected,
            change,
            reviewed,
        } => {
            let reply = answered(ports.learning(AssistantLearningControlAction::Apply {
                expected,
                change,
                review: reviewed.review,
                review_until: reviewed.until,
                request_id: request_id(row),
            }))?;
            match reply.result {
                AssistantLearningControlResult::Applied {
                    revision, receipt, ..
                } => done(own(Kind::Conversation, revision), Some(receipt)),
                _ => Done::Failed,
            }
        }
        Step::Memory {
            sharing,
            space,
            fact,
            expected,
            text,
        } => {
            let action = AssistantMemoryAction::Save {
                space: space.clone(),
                fact: fact.clone(),
                expected,
                text: text.clone(),
            };
            match answered(ports.memory(Some(sharing), action))?.result {
                AssistantMemoryResult::Changed { revision, .. } => {
                    let id = format!("{space}:{fact}");
                    let receipt = receipt("memory", key, &id, revision);
                    done(target(Kind::Memory, &id, Some(revision), &text), receipt)
                }
                _ => Done::Failed,
            }
        }
        Step::Note {
            sharing,
            change,
            reviewed,
        } => {
            let text = note_text(&change);
            let (id, revision, receipt) = apply_note(ports, sharing, change, reviewed)?;
            done(
                target(Kind::Note, &id, Some(revision), &text),
                Some(receipt),
            )
        }
        Step::CancelSchedule {
            sharing,
            change,
            reviewed,
        } => {
            let action = AssistantSchedulingAction::Apply {
                change,
                review: reviewed.review,
                review_until: reviewed.until,
            };
            match answered(ports.scheduling(Some(sharing), action))?.result {
                AssistantSchedulingResult::Applied { row: stored } => {
                    let receipt = receipt("schedule", key, &stored.id, stored.revision);
                    done(
                        named(row, Kind::Schedule, &stored.id, stored.revision),
                        receipt,
                    )
                }
                _ => Done::Failed,
            }
        }
        Step::Work { change, reviewed } => {
            let action = AssistantWorkControlAction::Apply {
                request_id: request_id(row),
                change,
                review: reviewed.review,
                review_until: reviewed.until,
            };
            match answered(ports.work(action)) {
                Ok(reply) => match reply.result {
                    AssistantWorkControlResult::Receipt { receipt } => {
                        from_receipt(key, row, &receipt)
                    }
                    AssistantWorkControlResult::Conflict
                    | AssistantWorkControlResult::Protected => Done::Failed,
                    _ => Done::Uncertain,
                },
                // The feature keeps a receipt from before its effect.
                Err(Done::Uncertain) => receipt_of(ports, key, row).unwrap_or(Done::Uncertain),
                Err(end) => end,
            }
        }
        Step::Watch {
            sharing,
            change,
            reviewed,
        } => {
            let action = AssistantWatchesAction::Apply {
                change,
                review: reviewed.review,
                review_until: reviewed.until,
            };
            match answered(ports.watches(Some(sharing), action))?.result {
                AssistantWatchesResult::Applied { row: stored } => {
                    let receipt = receipt("watch", key, &stored.id, stored.revision);
                    // The watch is named by the work that it follows.
                    let watched = match &row.body {
                        Body::Watch {
                            target: Some(target),
                            ..
                        } => target.id.as_str(),
                        _ => stored.id.as_str(),
                    };
                    let target = Target {
                        revision: None,
                        ..named(row, Kind::Work, watched, 0)
                    };
                    done(target, receipt)
                }
                _ => Done::Failed,
            }
        }
        Step::Schedule { .. } => Done::Failed,
    })
}

fn apply_note(
    ports: &dyn Ports,
    sharing: NonZeroU64,
    change: AssistantNotebook2Change,
    reviewed: Reviewed,
) -> Result<(String, u64, ContentDigest), Done> {
    let action = AssistantNotebook2Action::Apply {
        change,
        review: reviewed.review,
        review_until: reviewed.until,
    };
    match answered(ports.notebook(Some(sharing), action))?.result {
        AssistantNotebook2Result::Applied {
            id,
            revision,
            receipt,
            ..
        } => Ok((id, revision, receipt)),
        _ => Err(Done::Failed),
    }
}

/// If the second step is refused, the note stays. It is neither repeated nor
/// deleted.
fn apply_schedule(
    ports: &dyn Ports,
    key: &AssistantInstanceKey,
    row: &Row,
    (sharing, change, reviewed): (NonZeroU64, AssistantNotebook2Change, Reviewed),
    (schedules, timing, source): (
        NonZeroU64,
        AssistantAutomationTiming,
        Option<(String, String)>,
    ),
    noted: &mut dyn FnMut(NoteStep) -> Result<(), HostError>,
) -> Result<Done, Done> {
    let text = note_text(&change);
    let id = derived(row);
    let (note, revision, _) = apply_note(ports, sharing, change, reviewed)?;
    let step = NoteStep {
        id: note.clone(),
        revision,
    };
    // Without this record nobody could explain the note after a crash.
    noted(step).map_err(|_| Done::Failed)?;
    let origin = AssistantAutomationSource { note, revision };
    let change = match &source {
        None => AssistantAutomationChange::CreateReminder {
            id,
            source: origin,
            timing: timing.clone(),
        },
        Some((url, term)) => AssistantAutomationChange::CreateResearch {
            id,
            source: origin,
            url: url.clone(),
            term: term.clone(),
            timing: timing.clone(),
            notify_changes: true,
        },
    };
    let action = AssistantAutomationAction::Preview {
        change: change.clone(),
    };
    // A preview changes nothing, so a missing answer is a certain failure.
    let shown = ports
        .automation(Some(schedules), action)
        .map_err(|_| Done::Failed)?;
    let AssistantAutomationResult::Review {
        review,
        review_until,
        message,
        research,
        ..
    } = shown.result
    else {
        return Err(Done::Failed);
    };
    // The owner confirmed exactly this text or this address and end.
    let same = match &source {
        None => message.as_deref() == Some(text.as_str()) && research.is_none(),
        Some((url, _)) => {
            message.is_none()
                && research.is_some_and(|egress| {
                    egress.url == *url && egress.ends_at == timing.expires_at()
                })
        }
    };
    if !same {
        return Err(Done::Failed);
    }
    let action = AssistantAutomationAction::Apply {
        change,
        review,
        review_until,
    };
    Ok(
        match answered(ports.automation(Some(schedules), action))?.result {
            AssistantAutomationResult::Applied { row: stored, .. } => {
                match receipt("schedule", key, &stored.id, stored.revision) {
                    Some(receipt) => Done::Applied {
                        target: target(Kind::Schedule, &stored.id, Some(stored.revision), &text),
                        receipt,
                    },
                    None => Done::Uncertain,
                }
            }
            _ => Done::Failed,
        },
    )
}

/// The recorded outcome of a change of background work. None means that it is
/// still unknown.
pub(super) fn receipt_of(ports: &dyn Ports, key: &AssistantInstanceKey, row: &Row) -> Option<Done> {
    let action = AssistantWorkControlAction::Receipt {
        request_id: request_id(row),
    };
    match ports.work(action).ok()?.result {
        AssistantWorkControlResult::Receipt { receipt } => match from_receipt(key, row, &receipt) {
            Done::Uncertain => None,
            done => Some(done),
        },
        // The feature writes the receipt before it acts.
        AssistantWorkControlResult::NoReceipt => Some(Done::Failed),
        _ => None,
    }
}

/// Whether [`receipt_of`] can answer for this proposal.
pub(super) fn has_receipt(body: &Body) -> bool {
    match body {
        Body::Execute { .. } => true,
        Body::Cancel { target } => target
            .as_ref()
            .is_some_and(|target| target.kind == Kind::Work),
        _ => false,
    }
}

fn from_receipt(key: &AssistantInstanceKey, row: &Row, receipt: &AssistantWorkReceipt) -> Done {
    use AssistantWorkOutcome as O;
    match receipt.outcome {
        O::Admitted | O::Requested | O::Cancelled | O::AlreadyTerminal => {}
        O::Delivered | O::Paused | O::Resumed | O::Unconfirmed => return Done::Uncertain,
    }
    let Some(digest) = digest(&(
        "harw.personal-uia.intent.work/v1",
        key,
        &receipt.request_id,
        receipt.operation,
        &receipt.work,
        receipt.outcome,
        receipt.recorded_at,
    )) else {
        return Done::Uncertain;
    };
    let target = Target {
        revision: receipt.revision,
        ..named(row, Kind::Work, &receipt.work, 0)
    };
    Done::Applied {
        target,
        receipt: digest,
    }
}

/// A receipt for features that give none of their own.
fn receipt(
    kind: &str,
    key: &AssistantInstanceKey,
    id: &str,
    revision: u64,
) -> Option<ContentDigest> {
    let version = format!("harw.personal-uia.intent.{kind}/v1");
    digest(&(version, key, id, revision))
}

fn note_text(change: &AssistantNotebook2Change) -> String {
    match &change.edit {
        AssistantNotebook2Edit::Save { content } => content.text.clone(),
        _ => String::new(),
    }
}

/// The changed object, named as the proposal names it.
fn named(row: &Row, kind: Kind, id: &str, revision: u64) -> Target {
    let text = match &row.body {
        Body::Cancel {
            target: Some(target),
        }
        | Body::Watch {
            target: Some(target),
            ..
        } => &target.label,
        Body::Execute { objective, .. } => objective,
        _ => id,
    };
    target(kind, id, Some(revision), text)
}

/// A receipt must always fit the wire, or a finished change would look like an
/// unknown one. An ID that does not fit is named by its digest.
fn target(kind: Kind, id: &str, revision: Option<u64>, text: &str) -> Target {
    let named = |id: String| Target {
        label: label(text, &id),
        kind,
        id,
        revision,
    };
    let target = named(id.to_owned());
    if target.valid() {
        target
    } else {
        named(ContentDigest::of(id.as_bytes()).to_string())
    }
}

/// The start of the first line. The ID stands for a text that has none.
pub(crate) fn label(text: &str, id: &str) -> String {
    let short = |text: &str| -> String {
        let line: String = text
            .trim_start()
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|ch| {
                !ch.is_control()
                    && !matches!(*ch, '\u{61c}' | '\u{200e}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
            })
            .take(LABEL_CHARS)
            .collect();
        line.trim().to_owned()
    };
    let label = short(text);
    if label.is_empty() { short(id) } else { label }
}

/// Which feature a proposal needs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Port {
    Persona,
    Learning,
    Memory,
    Notebook,
    Automation,
    Scheduling,
    Work,
    Watches,
}

/// What a feature says about the device. The two rights are the same for a
/// feature with only one.
#[derive(Clone, Copy)]
enum Access {
    Rights(bool, bool),
    Blocked(Block),
    /// The feature is busy or cannot be read. That is no block.
    Unknown,
}

fn first((right, _): (bool, bool)) -> bool {
    right
}

fn second((_, right): (bool, bool)) -> bool {
    right
}

/// Asks each feature at most once.
pub(super) struct Probe<'a> {
    ports: &'a dyn Ports,
    seen: Vec<(Port, Access)>,
}

impl<'a> Probe<'a> {
    pub(super) fn new(ports: &'a dyn Ports) -> Self {
        Self {
            ports,
            seen: Vec::new(),
        }
    }

    /// Why this proposal could not be confirmed now, as far as known.
    pub(super) fn block(&mut self, row: &Row) -> Option<Block> {
        match &row.body {
            Body::PersonaPatch { .. } => self.missing(Port::Persona, first),
            Body::LearningWish {
                wish: Wish::SkipConversation {},
            } => self.missing(Port::Learning, first),
            Body::LearningWish {
                wish: Wish::Remember { scope: None, .. },
            } => self.missing(Port::Memory, first),
            // The space of the entry can differ from the one for new entries.
            Body::Correct { .. } => self.missing(Port::Memory, second),
            Body::Note { .. } | Body::Checklist { .. } => self.missing(Port::Notebook, first),
            Body::Remind { .. } => self
                .missing(Port::Automation, first)
                .or_else(|| self.missing(Port::Notebook, first)),
            Body::Research { .. } => self
                .missing(Port::Automation, second)
                .or_else(|| self.missing(Port::Notebook, first)),
            Body::Watch { .. } => self.missing(Port::Watches, first),
            Body::Execute { .. } => self
                .missing(Port::Work, first)
                .or_else(|| (!self.ports.admits_work()).then_some(Block::Paused)),
            Body::Cancel { .. } => match row.cancels() {
                Some(Kind::Schedule) | None => self.missing(Port::Scheduling, first),
                Some(Kind::Work) => self.missing(Port::Work, second),
                Some(_) => Some(Block::NotSupported),
            },
            Body::Plan { .. } | Body::LearningWish { .. } => Some(Block::NotSupported),
        }
    }

    fn missing(&mut self, port: Port, right: impl Fn((bool, bool)) -> bool) -> Option<Block> {
        match self.access(port) {
            Access::Rights(first, second) if right((first, second)) => None,
            Access::Rights(..) => Some(Block::NotEnrolled),
            Access::Blocked(block) => Some(block),
            Access::Unknown => None,
        }
    }

    fn access(&mut self, port: Port) -> Access {
        if let Some((_, access)) = self.seen.iter().find(|(seen, _)| *seen == port) {
            return *access;
        }
        let access = match self.ask(port) {
            Ok((first, second)) => Access::Rights(first, second),
            Err(failure) => match Stop::from(failure) {
                Stop::Refused(block) => Access::Blocked(block),
                _ => Access::Unknown,
            },
        };
        self.seen.push((port, access));
        access
    }

    fn ask(&self, port: Port) -> Asked<(bool, bool)> {
        let ports = self.ports;
        let both = |right: bool| (right, right);
        Ok(match port {
            Port::Persona => both(
                ports
                    .persona(AssistantPersonaEditorAction::Show {})?
                    .writable,
            ),
            Port::Learning => both(
                ports
                    .learning(AssistantLearningControlAction::Status { thread: None })?
                    .writable,
            ),
            Port::Memory => {
                let reply = ports.memory(None, AssistantMemoryAction::Overview)?;
                let save = reply.writable && reply.access.save;
                let space = matches!(
                    reply.result,
                    AssistantMemoryResult::Overview { write: Some(_), .. }
                );
                (save && space, save)
            }
            Port::Notebook => both(ports.notebook(None, first_notes())?.writable),
            Port::Automation => {
                let action = AssistantAutomationAction::Page { offset: 0 };
                let access = ports.automation(None, action)?.access;
                (access.reminders, access.research)
            }
            Port::Scheduling => {
                let action = AssistantSchedulingAction::Inspect { offset: 0 };
                both(ports.scheduling(None, action)?.writable)
            }
            Port::Work => {
                let action = AssistantWorkControlAction::Inspect { work: None };
                let rights = ports.work(action)?.rights;
                (rights.admit, rights.cancel)
            }
            Port::Watches => both(ports.watches(None, first_watch())?.writable),
        })
    }
}
