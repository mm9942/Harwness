//! Reviewed one-shot and calendar reminders, standing checks of one exact
//! public page, and their run history. No actor, owner, tenant, recipient,
//! capability, credential, request header or discovered target can enter a
//! request. Only a fresh review can approve egress, and the right to manage
//! reminders never implies it. A run that could not observe its source
//! reports a gap, which has no field that could claim an unchanged page.

use std::num::{NonZeroU16, NonZeroU64};

use harw_types::{ContentDigest, WorkId};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError, activity_work_id,
    notebook2::{digest_set, distinct, filled, fresh, page, token},
    scheduling::ASSISTANT_REMINDER_BYTES,
    workbench::id_valid,
};

pub const ASSISTANT_AUTOMATION_PAGE: usize = 10;
pub const ASSISTANT_RUNS_PAGE: usize = 6;
pub const ASSISTANT_OCCURRENCE_PREVIEW: usize = 3;
pub const ASSISTANT_JITTER_SECS: u32 = 3600;
const MAX_OFFSET: u16 = 128;
const URL_BYTES: usize = 2048;
const TERM_BYTES: usize = 128;
const EXCERPT_BYTES: usize = 640;
const FINDING_BYTES: usize = 512;

/// Shape of an IANA name. The host resolves the actual zone.
pub(super) fn zone(value: &str) -> bool {
    (1..=80).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'+'))
}

/// Shape of an exact public source. The host still applies its own egress
/// policy to the parsed URL.
pub(super) fn source_url(value: &str) -> bool {
    value.len() <= URL_BYTES
        && value.bytes().all(|b| b.is_ascii_graphic())
        && !value.contains(['?', '#', '\\'])
        && value
            .strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .is_some_and(|authority| !authority.is_empty() && !authority.contains('@'))
}

fn search_term(value: &str) -> bool {
    filled(value, TERM_BYTES, false) && value.trim() == value
}

/// One exact public host name.
fn domain(value: &str) -> bool {
    value.len() <= 253
        && value.contains('.')
        && value.split('.').all(|part| (1..=63).contains(&part.len()))
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

/// The first notebook version cannot represent the last four kinds. Its
/// peers refuse unknown values, so a host must leave such schedules out of
/// every `assistant.workbench` and `assistant.scheduling` reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAutomationKind {
    Reminder,
    Research,
    SetupHealth,
    PersonaAnniversary,
    Briefing,
    Reflect,
    GoalRevisit,
    /// A research of one topic over several sources.
    Survey,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantAutomationStatus {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    /// A linked source was forgotten, so its content is gone as well.
    SourceForgotten,
    Revoked,
}

impl AssistantAutomationStatus {
    #[must_use]
    pub fn active(self) -> bool {
        matches!(self, Self::Scheduled | Self::Paused)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWeekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantRecurrenceRule {
    Daily {},
    /// Ascending from Monday, so that one rule has exactly one form.
    Weekdays {
        days: Vec<AssistantWeekday>,
    },
    /// A shorter month uses its last day.
    MonthDay {
        day: u8,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantRecurrenceEnd {
    /// Last local date of the rule in its own zone, inclusive.
    Until { date: Date },
    /// Executed runs. Missed occurrences merged into one run count once.
    Count { runs: u16 },
}

/// One ongoing calendar rule at a local wall time in an IANA zone.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantRecurrence {
    pub time_zone: String,
    pub rule: AssistantRecurrenceRule,
    /// Local minutes after midnight.
    pub wall_minute: u16,
    pub end: AssistantRecurrenceEnd,
    /// Upper bound of the delay of background checks. Zero is exact.
    pub jitter_seconds: u32,
}

impl AssistantRecurrence {
    fn valid(&self) -> bool {
        zone(&self.time_zone)
            && self.wall_minute < 24 * 60
            && self.jitter_seconds <= ASSISTANT_JITTER_SECS
            && match &self.rule {
                AssistantRecurrenceRule::Daily {} => true,
                AssistantRecurrenceRule::Weekdays { days } => {
                    (1..=7).contains(&days.len())
                        && days.is_sorted_by(|a, b| (*a as u8) < (*b as u8))
                }
                AssistantRecurrenceRule::MonthDay { day } => (1..=31).contains(day),
            }
            && match &self.end {
                AssistantRecurrenceEnd::Until { .. } => true,
                AssistantRecurrenceEnd::Count { runs } => (2..=366).contains(runs),
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAutomationTiming {
    Once {
        due_at: Timestamp,
        time_zone: String,
        expires_at: Timestamp,
    },
    Interval {
        first_due: Timestamp,
        time_zone: String,
        seconds: u32,
        max_runs: u16,
        expires_at: Timestamp,
    },
    Calendar {
        recurrence: AssistantRecurrence,
        /// No occurrence before this instant. A host may answer with the
        /// first occurrence itself.
        starts_at: Timestamp,
        expires_at: Timestamp,
    },
}

impl AssistantAutomationTiming {
    #[must_use]
    pub fn expires_at(&self) -> Timestamp {
        match self {
            Self::Once { expires_at, .. }
            | Self::Interval { expires_at, .. }
            | Self::Calendar { expires_at, .. } => *expires_at,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Once {
                due_at,
                time_zone,
                expires_at,
            } => due_at < expires_at && zone(time_zone),
            Self::Interval {
                first_due,
                time_zone,
                seconds,
                max_runs,
                expires_at,
            } => {
                first_due < expires_at
                    && zone(time_zone)
                    && (300..=7_776_000).contains(seconds)
                    && (2..=64).contains(max_runs)
            }
            Self::Calendar {
                recurrence,
                starts_at,
                expires_at,
            } => {
                starts_at < expires_at
                    && recurrence.valid()
                    && match &recurrence.end {
                        // A local date is at most one day from the UTC date
                        // of the same instant. The host has the zone data.
                        AssistantRecurrenceEnd::Until { date } => {
                            let day = |at: &Timestamp| TimeZone::UTC.to_datetime(*at).date();
                            day(starts_at).yesterday().is_ok_and(|first| first <= *date)
                                && day(expires_at).tomorrow().is_ok_and(|last| *date <= last)
                        }
                        AssistantRecurrenceEnd::Count { .. } => true,
                    }
            }
        }
    }

    /// Reminders run once or by calendar and never with a random delay.
    fn exact(&self) -> bool {
        match self {
            Self::Once { .. } => true,
            Self::Interval { .. } => false,
            Self::Calendar { recurrence, .. } => recurrence.jitter_seconds == 0,
        }
    }

    /// Whether a stored timing carries out exactly the requested one.
    fn fulfils(&self, wanted: &Self) -> bool {
        match (self, wanted) {
            (
                Self::Calendar {
                    recurrence,
                    starts_at,
                    expires_at,
                },
                Self::Calendar {
                    recurrence: rule,
                    starts_at: earliest,
                    expires_at: end,
                },
            ) => recurrence == rule && starts_at >= earliest && expires_at == end,
            _ => self == wanted,
        }
    }
}

/// Exact note revision that supplies the text or the reason of a schedule.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAutomationSource {
    pub note: String,
    pub revision: u64,
}

impl AssistantAutomationSource {
    fn valid(&self) -> bool {
        id_valid(&self.note) && self.revision > 0
    }

    /// Setup receipts only serve their own local check.
    fn selectable(&self) -> bool {
        self.valid() && !self.note.starts_with("setup-")
    }
}

/// None leaves a part unchanged. At least one part must change.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAutomationEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<AssistantAutomationTiming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<AssistantAutomationSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_changes: Option<bool>,
}

impl AssistantAutomationEdit {
    fn valid(&self) -> bool {
        (self.timing.is_some()
            || self.source.is_some()
            || self.url.is_some()
            || self.term.is_some()
            || self.notify_changes.is_some())
            && self
                .timing
                .as_ref()
                .is_none_or(AssistantAutomationTiming::valid)
            && self
                .source
                .as_ref()
                .is_none_or(AssistantAutomationSource::selectable)
            && self.url.as_deref().is_none_or(source_url)
            && self.term.as_deref().is_none_or(search_term)
    }

    fn egress(&self) -> bool {
        self.url.is_some() || self.term.is_some()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAutomationChange {
    CreateReminder {
        id: String,
        source: AssistantAutomationSource,
        timing: AssistantAutomationTiming,
    },
    CreateResearch {
        id: String,
        source: AssistantAutomationSource,
        url: String,
        /// Matched on the coordinator, never sent to the source.
        term: String,
        timing: AssistantAutomationTiming,
        notify_changes: bool,
    },
    Edit {
        id: String,
        expected: u64,
        edit: AssistantAutomationEdit,
    },
    Resume {
        id: String,
        expected: u64,
        /// Required by the host for an expired schedule.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
    },
    /// Allow or refuse one website that a running topic research waits for.
    /// The schedule keeps its revision.
    DecideDomain {
        id: String,
        expected: u64,
        host: String,
        allow: bool,
    },
    /// Run a stored schedule once now, beside its regular dates. The same
    /// `request` never starts a second run. An older host refuses it.
    RunNow {
        id: String,
        expected: u64,
        request: String,
    },
}

impl AssistantAutomationChange {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::CreateReminder { id, .. }
            | Self::CreateResearch { id, .. }
            | Self::Edit { id, .. }
            | Self::Resume { id, .. }
            | Self::DecideDomain { id, .. }
            | Self::RunNow { id, .. } => id,
        }
    }

    fn valid(&self) -> bool {
        id_valid(self.id())
            && match self {
                Self::CreateReminder { source, timing, .. } => {
                    source.selectable() && timing.valid() && timing.exact()
                }
                Self::CreateResearch {
                    source,
                    url,
                    term,
                    timing,
                    ..
                } => {
                    source.selectable()
                        && source_url(url)
                        && search_term(term)
                        && timing.valid()
                        && !matches!(timing, AssistantAutomationTiming::Once { .. })
                }
                Self::Edit { expected, edit, .. } => {
                    (1..u64::MAX).contains(expected) && edit.valid()
                }
                Self::Resume { expected, .. } => (1..u64::MAX).contains(expected),
                Self::DecideDomain { expected, host, .. } => {
                    (1..u64::MAX).contains(expected) && domain(host)
                }
                Self::RunNow {
                    expected, request, ..
                } => (1..u64::MAX).contains(expected) && id_valid(request),
            }
    }

    fn timing(&self) -> Option<&AssistantAutomationTiming> {
        match self {
            Self::CreateReminder { timing, .. } | Self::CreateResearch { timing, .. } => {
                Some(timing)
            }
            Self::Edit { edit, .. } => edit.timing.as_ref(),
            Self::Resume { .. } | Self::DecideDomain { .. } | Self::RunNow { .. } => None,
        }
    }

    /// The new end, if this change names one.
    fn ends_at(&self) -> Option<Timestamp> {
        match self {
            Self::Resume { expires_at, .. } => *expires_at,
            _ => self.timing().map(AssistantAutomationTiming::expires_at),
        }
    }

    /// Revision written by this change. Call only on a validated request.
    fn target(&self) -> u64 {
        match self {
            Self::CreateReminder { .. } | Self::CreateResearch { .. } => 1,
            Self::Edit { expected, .. }
            | Self::Resume { expected, .. }
            | Self::RunNow { expected, .. } => expected.saturating_add(1),
            Self::DecideDomain { expected, .. } => *expected,
        }
    }

    /// Everything the reviewed change named is stored in the row.
    fn stored(&self, row: &AssistantAutomationRow) -> bool {
        use AssistantAutomationKind as Kind;
        match self {
            Self::CreateReminder { source, timing, .. } => {
                row.kind == Kind::Reminder
                    && row.source.as_ref() == Some(source)
                    && row.timing.fulfils(timing)
            }
            Self::CreateResearch {
                source,
                url,
                term,
                timing,
                notify_changes,
                ..
            } => {
                row.kind == Kind::Research
                    && row.source.as_ref() == Some(source)
                    && row.url.as_ref() == Some(url)
                    && row.term.as_ref() == Some(term)
                    && row.timing.fulfils(timing)
                    && row
                        .notify_changes
                        .is_none_or(|stored| stored == *notify_changes)
            }
            Self::Edit { edit, .. } => {
                edit.timing
                    .as_ref()
                    .is_none_or(|timing| row.timing.fulfils(timing))
                    && (edit.source.is_none() || edit.source == row.source)
                    && (edit.url.is_none() || edit.url == row.url)
                    && (edit.term.is_none() || edit.term == row.term)
                    && edit.notify_changes.is_none_or(|wanted| {
                        row.notify_changes.is_none_or(|stored| stored == wanted)
                    })
            }
            Self::Resume { expires_at, .. } => {
                expires_at.is_none_or(|end| row.timing.expires_at() == end)
            }
            Self::DecideDomain { host, .. } => {
                row.kind == Kind::Survey && !row.pending_domains.contains(host)
            }
            // Until its run ends, the request occupies the schedule.
            Self::RunNow { .. } => row.busy,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAutomationAction {
    Page {
        offset: u16,
    },
    /// Newest runs first. `after` is the last run of the previous page.
    Runs {
        schedule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<WorkId>,
    },
    Preview {
        change: AssistantAutomationChange,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantAutomationChange,
        review: String,
        review_until: Timestamp,
    },
    /// Keep one finished run as a working note, at most once per run.
    SaveResult {
        schedule: String,
        run: WorkId,
    },
}

impl AssistantAutomationAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. } | Self::SaveResult { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAutomationRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained on the first page, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantAutomationAction,
}

impl AssistantAutomationRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantAutomationAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = match &self.action {
            A::Page { offset } => *offset <= MAX_OFFSET && (*offset == 0 || bound),
            A::Runs { schedule, after } => {
                bound
                    && id_valid(schedule)
                    && after
                        .as_ref()
                        .is_none_or(|work| activity_work_id(work.as_str()))
            }
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
            A::SaveResult { schedule, run } => {
                bound && id_valid(schedule) && activity_work_id(run.as_str())
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Independent local enrollments. No field implies another one.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAutomationAccess {
    pub reminders: bool,
    pub research: bool,
    pub save_results: bool,
}

impl AssistantAutomationAccess {
    fn manages(&self, kind: AssistantAutomationKind) -> bool {
        if matches!(
            kind,
            AssistantAutomationKind::Research | AssistantAutomationKind::Survey
        ) {
            self.research
        } else {
            self.reminders
        }
    }

    /// An edit, a resume or a requested run does not name the kind. The
    /// answer has to.
    fn permits(&self, action: &AssistantAutomationAction) -> bool {
        use AssistantAutomationAction as A;
        use AssistantAutomationChange as C;
        match action {
            A::Page { .. } | A::Runs { .. } => true,
            A::SaveResult { .. } => self.save_results,
            A::Preview { change } | A::Apply { change, .. } => match change {
                C::CreateReminder { .. } => self.reminders,
                C::CreateResearch { .. } | C::DecideDomain { .. } => self.research,
                C::Edit { edit, .. } if edit.egress() => self.research,
                C::Edit { .. } | C::Resume { .. } | C::RunNow { .. } => {
                    self.reminders || self.research
                }
            },
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAutomationRow {
    pub id: String,
    pub revision: u64,
    pub kind: AssistantAutomationKind,
    pub status: AssistantAutomationStatus,
    pub timing: AssistantAutomationTiming,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due: Option<Timestamp>,
    pub runs: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<Timestamp>,
    /// None means no comparable conclusion. An unavailable source is not
    /// evidence of an unchanged page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change: Option<bool>,
    /// Missed occurrences merged into the last run. None if not recorded,
    /// which is distinct from zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<AssistantAutomationSource>,
    /// Only and always for research, like `term`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term: Option<String>,
    /// None if this kind has no such setting or the host did not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_changes: Option<bool>,
    /// A run is reserved, its publication is pending or a requested run is
    /// open. The last one may still wait for an answer about a website.
    pub busy: bool,
    pub can_edit: bool,
    pub can_resume: bool,
    /// Websites that a topic research may only read after an answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_domains: Vec<String>,
}

impl AssistantAutomationRow {
    fn valid(
        &self,
        checked_at: Timestamp,
        expires_at: Timestamp,
        access: &AssistantAutomationAccess,
    ) -> bool {
        use AssistantAutomationStatus as S;
        let research = self.kind == AssistantAutomationKind::Research;
        let controlled = access.manages(self.kind) && !self.busy;
        id_valid(&self.id)
            && self.revision > 0
            && self.timing.valid()
            && (self.kind != AssistantAutomationKind::Reminder || self.timing.exact())
            && (!self.status.active() || self.timing.expires_at() <= expires_at)
            && (self.status.active() || self.next_due.is_none())
            && self
                .next_due
                .is_none_or(|time| time < self.timing.expires_at())
            && (self.runs > 0) == self.last_run_at.is_some()
            && self.last_run_at.is_none_or(|time| time <= checked_at)
            && (self.last_change.is_none() || self.runs > 0)
            && self
                .source
                .as_ref()
                .is_none_or(AssistantAutomationSource::valid)
            && self.url.is_some() == research
            && self.term.is_some() == research
            && self.url.as_deref().is_none_or(source_url)
            && self.term.as_deref().is_none_or(search_term)
            && (!self.can_edit || (controlled && self.status.active()))
            && (!self.can_resume || (controlled && matches!(self.status, S::Paused | S::Expired)))
            && (self.pending_domains.is_empty()
                || (self.kind == AssistantAutomationKind::Survey
                    && self.status == S::Scheduled
                    && self.pending_domains.len() <= 4
                    && distinct(&self.pending_domains)
                    && self.pending_domains.iter().all(|host| domain(host))))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantResearchMethod {
    /// One plain read without redirects, cookies or a request body.
    Get,
}

/// The exact network use that the owner approves with this review.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResearchEgress {
    pub url: String,
    pub method: AssistantResearchMethod,
    /// None for a calendar rule, which has no fixed interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u32>,
    /// Highest number of requests of this schedule on one day.
    pub daily_requests: NonZeroU16,
    /// Shared daily limit of all personal research on this host.
    pub daily_limit: NonZeroU16,
    pub ends_at: Timestamp,
}

impl AssistantResearchEgress {
    fn valid(&self, checked_at: Timestamp, expires_at: Timestamp) -> bool {
        source_url(&self.url)
            && self
                .interval_seconds
                .is_none_or(|seconds| (300..=7_776_000).contains(&seconds))
            && self.daily_requests <= self.daily_limit
            && self.ends_at > checked_at
            && self.ends_at <= expires_at
    }

    /// The approved source and interval are those of the change.
    fn covers(&self, url: Option<&String>, timing: Option<&AssistantAutomationTiming>) -> bool {
        url.is_none_or(|url| *url == self.url)
            && timing.is_none_or(|timing| {
                self.ends_at <= timing.expires_at()
                    && self.interval_seconds
                        == match timing {
                            AssistantAutomationTiming::Interval { seconds, .. } => Some(*seconds),
                            _ => None,
                        }
            })
    }
}

/// Why nothing could be concluded. A gap is never an unchanged page.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantRunGap {
    Refused,
    Redirect,
    Gone,
    Unreachable,
    Timeout,
    Unsupported,
    TooLarge,
    Stale,
    Untrusted,
    Interrupted,
    BudgetExhausted,
    /// A source on a domain the owner has not approved yet.
    PendingDomain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantRunChange {
    Baseline,
    NoMatch,
    Unchanged,
    Appeared,
    Removed,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantEvidenceState {
    Available,
    Withdrawn,
    Expired,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantRunOutcome {
    /// A notification without an observation, such as a reminder.
    Delivered {},
    /// A successful observation of the exact source.
    Measured {
        url: String,
        observed_at: Timestamp,
        change: AssistantRunChange,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compared_with: Option<WorkId>,
        digest: ContentDigest,
        evidence: AssistantEvidenceState,
        /// Untrusted page text, only while the evidence is available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        excerpt: Option<String>,
    },
    /// A local check without a network source.
    Checked {
        observed_at: Timestamp,
        change: AssistantRunChange,
    },
    Unavailable {
        gap: AssistantRunGap,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResearchFinding {
    pub text: String,
    /// Digests of the evidence that supports this statement.
    pub evidence: Vec<ContentDigest>,
}

/// Model-written summary of one run. It is data and starts nothing.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantResearchReport {
    /// Part of the intended sources could not be used.
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<AssistantResearchFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<AssistantRunGap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl AssistantResearchReport {
    fn valid(&self) -> bool {
        self.findings.len() <= 4
            && self.findings.iter().all(|finding| {
                filled(&finding.text, FINDING_BYTES, true)
                    && (1..=4).contains(&finding.evidence.len())
                    && finding.evidence.iter().all(digest_set)
                    && distinct(&finding.evidence)
            })
            && self.gaps.len() <= 8
            && self
                .next_step
                .as_deref()
                .is_none_or(|text| filled(text, FINDING_BYTES, true))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantRunRow {
    pub work: WorkId,
    pub due_at: Timestamp,
    pub completed_at: Timestamp,
    pub outcome: AssistantRunOutcome,
    /// None if no report was written, which is not an empty report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<AssistantResearchReport>,
    /// Working note already created from this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_note: Option<String>,
}

impl AssistantRunRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantRunOutcome as O;
        activity_work_id(self.work.as_str())
            && self.due_at <= self.completed_at
            && self.completed_at <= checked_at
            && self
                .report
                .as_ref()
                .is_none_or(AssistantResearchReport::valid)
            && self.saved_note.as_deref().is_none_or(id_valid)
            && match &self.outcome {
                O::Delivered {} | O::Unavailable { .. } => true,
                O::Checked { observed_at, .. } => *observed_at <= self.completed_at,
                O::Measured {
                    url,
                    observed_at,
                    compared_with,
                    digest,
                    evidence,
                    excerpt,
                    ..
                } => {
                    source_url(url)
                        && *observed_at <= self.completed_at
                        && compared_with.as_ref().is_none_or(|work| {
                            *work != self.work && activity_work_id(work.as_str())
                        })
                        && digest_set(digest)
                        && excerpt.as_deref().is_none_or(|text| {
                            *evidence == AssistantEvidenceState::Available
                                && filled(text, EXCERPT_BYTES, true)
                        })
                }
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantAutomationResult {
    Schedules {
        rows: Vec<AssistantAutomationRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Runs {
        schedule: String,
        rows: Vec<AssistantRunRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<WorkId>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// The next occurrences, shown in the zone of the schedule.
        next: Vec<Timestamp>,
        /// Exact text a reminder will deliver.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Present for every change of a research schedule.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        research: Option<AssistantResearchEgress>,
    },
    Applied {
        row: Box<AssistantAutomationRow>,
        replay: bool,
    },
    Saved {
        schedule: String,
        run: WorkId,
        note: String,
        revision: u64,
        replay: bool,
    },
    Conflict {
        id: String,
        /// None if the schedule does not exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
    },
    Protected {
        id: String,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAutomationReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of the current grant, not of this reply.
    pub expires_at: Timestamp,
    pub access: AssistantAutomationAccess,
    pub result: AssistantAutomationResult,
}

impl AssistantAutomationReply {
    pub fn validate_for(
        &self,
        request: &AssistantAutomationRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantAutomationAction as A;
        use AssistantAutomationResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
            || !self.access.permits(&request.action)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (A::Page { offset }, R::Schedules { rows, next_offset }) => {
                page(
                    *offset,
                    rows.len(),
                    *next_offset,
                    ASSISTANT_AUTOMATION_PAGE,
                    MAX_OFFSET,
                ) && rows.iter().enumerate().all(|(index, row)| {
                    row.valid(self.checked_at, self.expires_at, &self.access)
                        && !rows[..index].iter().any(|other| other.id == row.id)
                })
            }
            (
                A::Runs { schedule, after },
                R::Runs {
                    schedule: found,
                    rows,
                    next,
                },
            ) => {
                found == schedule
                    && rows.len() <= ASSISTANT_RUNS_PAGE
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid(self.checked_at)
                            && after.as_ref() != Some(&row.work)
                            && !rows[..index].iter().any(|other| other.work == row.work)
                    })
                    && rows.is_sorted_by(|a, b| a.completed_at >= b.completed_at)
                    && next.as_ref().is_none_or(|work| {
                        rows.len() == ASSISTANT_RUNS_PAGE
                            && rows.last().is_some_and(|row| row.work == *work)
                    })
            }
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    next,
                    message,
                    research,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
                    && change
                        .ends_at()
                        .is_none_or(|end| self.checked_at < end && end <= self.expires_at)
                    && self.occurrences(change, *review_until, next)
                    && self.disclosed(change, message.as_deref(), research.as_ref())
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { row, replay },
            ) => {
                let revision = change.target();
                let scheduled = row.status == AssistantAutomationStatus::Scheduled
                    || (row.status == AssistantAutomationStatus::Paused
                        && matches!(change, AssistantAutomationChange::Edit { .. }));
                // An old receipt comes with the current row, which shows what
                // happened to the schedule since.
                let later = *replay && row.revision > revision;
                row.id == change.id()
                    && row.valid(self.checked_at, self.expires_at, &self.access)
                    && self.access.manages(row.kind)
                    && (later || (row.revision == revision && scheduled && change.stored(row)))
                    && (*replay
                        || (fresh(*review_until, self.checked_at)
                            && row.timing.expires_at() > self.checked_at))
            }
            (
                A::SaveResult { schedule, run },
                R::Saved {
                    schedule: found,
                    run: saved,
                    note,
                    revision,
                    ..
                },
            ) => found == schedule && saved == run && id_valid(note) && *revision > 0,
            (
                A::Preview { change } | A::Apply { change, .. },
                R::Conflict {
                    id,
                    current_revision,
                },
            ) => id == change.id() && current_revision.is_none_or(|revision| revision > 0),
            (A::Preview { change } | A::Apply { change, .. }, R::Protected { id }) => {
                id == change.id()
            }
            (
                A::SaveResult { schedule, .. },
                R::Conflict {
                    id,
                    current_revision,
                },
            ) => id == schedule && current_revision.is_none_or(|revision| revision > 0),
            (A::SaveResult { schedule, .. }, R::Protected { id }) => id == schedule,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }

    /// Between one and three future times that fit the reviewed change.
    fn occurrences(
        &self,
        change: &AssistantAutomationChange,
        review_until: Timestamp,
        next: &[Timestamp],
    ) -> bool {
        // The run goes on or starts at once. No date changes.
        if matches!(
            change,
            AssistantAutomationChange::DecideDomain { .. }
                | AssistantAutomationChange::RunNow { .. }
        ) {
            return next.is_empty();
        }
        (1..=ASSISTANT_OCCURRENCE_PREVIEW).contains(&next.len())
            && next.is_sorted_by(|a, b| a < b)
            && next
                .first()
                .is_some_and(|first| self.checked_at < *first && review_until <= *first)
            && next
                .last()
                .is_some_and(|last| change.ends_at().is_none_or(|end| *last < end))
            && match change.timing() {
                Some(AssistantAutomationTiming::Once { due_at, .. }) => next == [*due_at],
                _ => true,
            }
    }

    /// The review shows the reminder text or the network use, never both.
    fn disclosed(
        &self,
        change: &AssistantAutomationChange,
        message: Option<&str>,
        research: Option<&AssistantResearchEgress>,
    ) -> bool {
        use AssistantAutomationChange as C;
        let readable = message.is_none_or(|text| filled(text, ASSISTANT_REMINDER_BYTES, true));
        let approved = |url: Option<&String>| {
            research.is_none_or(|egress| {
                egress.valid(self.checked_at, self.expires_at)
                    && egress.covers(url, change.timing())
            })
        };
        // Without a disclosed network use this can only be a local schedule.
        // Only a requested topic research has its network use in its approval,
        // and the host requires the research right for it.
        let entitled = if research.is_some() || matches!(change, C::DecideDomain { .. }) {
            self.access.research
        } else if matches!(change, C::RunNow { .. }) {
            self.access.reminders || self.access.research
        } else {
            self.access.reminders
        };
        readable
            && entitled
            && (message.is_none() || research.is_none())
            && match change {
                C::CreateReminder { .. } => message.is_some() && research.is_none(),
                C::CreateResearch { url, .. } => research.is_some() && approved(Some(url)),
                C::Edit { edit, .. } => {
                    (research.is_some() || !edit.egress()) && approved(edit.url.as_ref())
                }
                C::Resume { expires_at, .. } => {
                    approved(None)
                        && research
                            .is_none_or(|egress| expires_at.is_none_or(|end| egress.ends_at <= end))
                }
                C::DecideDomain { .. } => message.is_none() && research.is_none(),
                C::RunNow { .. } => approved(None),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn select(action: AssistantAutomationAction) -> TestResult<AssistantAutomationRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7, "action":action
        }))?)
    }

    fn result(
        request: &AssistantAutomationRequest,
        result: AssistantAutomationResult,
    ) -> TestResult<AssistantAutomationReply> {
        Ok(AssistantAutomationReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(9_000_000)?,
            access: AssistantAutomationAccess {
                reminders: true,
                research: true,
                save_results: true,
            },
            result,
        })
    }

    fn source() -> AssistantAutomationSource {
        AssistantAutomationSource {
            note: "ticket".into(),
            revision: 1,
        }
    }

    /// Fridays at nine, from the epoch until the end of January 1970.
    fn fridays(jitter_seconds: u32) -> TestResult<AssistantAutomationTiming> {
        Ok(serde_json::from_value(json!({
            "kind":"calendar",
            "recurrence":{
                "time_zone":"Europe/Berlin",
                "rule":{"kind":"weekdays","days":["friday"]},
                "wall_minute":540,
                "end":{"kind":"until","date":"1970-01-30"},
                "jitter_seconds":jitter_seconds
            },
            "starts_at":at(300)?,
            "expires_at":at(3_000_000)?
        }))?)
    }

    fn interval() -> TestResult<AssistantAutomationTiming> {
        Ok(AssistantAutomationTiming::Interval {
            first_due: at(300)?,
            time_zone: "UTC".into(),
            seconds: 3600,
            max_runs: 4,
            expires_at: at(20_000)?,
        })
    }

    fn reminder(timing: AssistantAutomationTiming) -> AssistantAutomationChange {
        AssistantAutomationChange::CreateReminder {
            id: "trip".into(),
            source: source(),
            timing,
        }
    }

    fn research(timing: AssistantAutomationTiming) -> AssistantAutomationChange {
        AssistantAutomationChange::CreateResearch {
            id: "trip".into(),
            source: source(),
            url: "https://example.org/news".into(),
            term: "strike".into(),
            timing,
            notify_changes: true,
        }
    }

    fn egress() -> TestResult<AssistantResearchEgress> {
        Ok(AssistantResearchEgress {
            url: "https://example.org/news".into(),
            method: AssistantResearchMethod::Get,
            interval_seconds: Some(3600),
            daily_requests: NonZeroU16::new(4).ok_or("count")?,
            daily_limit: NonZeroU16::new(24).ok_or("count")?,
            ends_at: at(20_000)?,
        })
    }

    fn row(change: &AssistantAutomationChange) -> TestResult<AssistantAutomationRow> {
        let (kind, url, term) = match change {
            AssistantAutomationChange::CreateResearch { url, term, .. } => (
                AssistantAutomationKind::Research,
                Some(url.clone()),
                Some(term.clone()),
            ),
            _ => (AssistantAutomationKind::Reminder, None, None),
        };
        Ok(AssistantAutomationRow {
            id: change.id().into(),
            revision: 1,
            kind,
            status: AssistantAutomationStatus::Scheduled,
            timing: change.timing().ok_or("timing")?.clone(),
            next_due: None,
            runs: 0,
            last_run_at: None,
            last_change: None,
            skipped: None,
            source: Some(source()),
            url,
            term,
            notify_changes: None,
            busy: false,
            can_edit: true,
            can_resume: false,
            pending_domains: Vec::new(),
        })
    }

    fn review(
        next: &[i64],
        message: Option<&str>,
        research: Option<AssistantResearchEgress>,
    ) -> TestResult<AssistantAutomationResult> {
        Ok(AssistantAutomationResult::Review {
            review: "cd".repeat(32),
            review_until: at(90)?,
            next: next
                .iter()
                .map(|second| at(*second))
                .collect::<TestResult<Vec<_>>>()?,
            message: message.map(str::to_owned),
            research,
        })
    }

    fn apply(change: AssistantAutomationChange) -> TestResult<AssistantAutomationRequest> {
        select(AssistantAutomationAction::Apply {
            change,
            review: "cd".repeat(32),
            review_until: at(90)?,
        })
    }

    #[test]
    fn applied_schedule_is_bound_to_scope_revisions_and_review() -> TestResult {
        let change = reminder(fridays(0)?);
        let request = apply(change.clone())?;
        let applied = |row, replay| {
            result(
                &request,
                AssistantAutomationResult::Applied {
                    row: Box::new(row),
                    replay,
                },
            )
        };
        let answer = applied(row(&change)?, false)?;
        answer.validate_for(&request)?;
        let copy: AssistantAutomationRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantAutomationReply =
            serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in [
                "",
                "/action",
                "/action/change",
                "/action/change/source",
                "/action/change/timing",
                "/action/change/timing/recurrence/rule",
            ] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantAutomationRequest>(injected).is_err());
            }
        }
        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantAutomationReply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantAutomationAction::Apply {
                change: change.clone(),
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }

        // The host may answer with the first real occurrence as the start.
        let mut started = row(&change)?;
        if let AssistantAutomationTiming::Calendar { starts_at, .. } = &mut started.timing {
            *starts_at = at(115_200)?;
        }
        applied(started, false)?.validate_for(&request)?;
        let mut moved = row(&change)?;
        moved.timing = fridays(60)?;
        assert!(applied(moved, false)?.validate_for(&request).is_err());

        let mut late = answer.clone();
        late.checked_at = at(500)?;
        assert!(late.validate_for(&request).is_err());
        let mut since = row(&change)?;
        since.revision = 3;
        since.status = AssistantAutomationStatus::Cancelled;
        since.can_edit = false;
        late.result = AssistantAutomationResult::Applied {
            row: Box::new(since.clone()),
            replay: true,
        };
        late.validate_for(&request)?;
        assert!(applied(since, false)?.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn reminder_access_never_accepts_research() -> TestResult {
        let egress = egress()?;
        let create = research(interval()?);
        let edit = AssistantAutomationChange::Edit {
            id: "trip".into(),
            expected: 1,
            edit: AssistantAutomationEdit {
                timing: None,
                source: None,
                url: None,
                term: Some("delay".into()),
                notify_changes: None,
            },
        };
        let resume = AssistantAutomationChange::Resume {
            id: "trip".into(),
            expected: 1,
            expires_at: None,
        };
        for change in [create.clone(), edit.clone(), resume.clone()] {
            let request = select(AssistantAutomationAction::Preview { change })?;
            let mut answer = result(&request, review(&[300], None, Some(egress.clone()))?)?;
            answer.validate_for(&request)?;
            answer.access.research = false;
            assert!(answer.validate_for(&request).is_err());
        }
        for (change, revision) in [(create.clone(), 1), (resume, 2)] {
            let request = apply(change)?;
            let mut stored = row(&create)?;
            stored.revision = revision;
            let mut answer = result(
                &request,
                AssistantAutomationResult::Applied {
                    row: Box::new(stored.clone()),
                    replay: false,
                },
            )?;
            answer.validate_for(&request)?;
            answer.access.research = false;
            stored.can_edit = false;
            answer.result = AssistantAutomationResult::Applied {
                row: Box::new(stored),
                replay: false,
            };
            assert!(answer.validate_for(&request).is_err());
        }

        // A changed source always discloses the new network use.
        let request = select(AssistantAutomationAction::Preview { change: edit })?;
        assert!(
            result(&request, review(&[300], None, None)?)?
                .validate_for(&request)
                .is_err()
        );
        let request = select(AssistantAutomationAction::Preview { change: create })?;
        let mut other = egress.clone();
        other.url = "https://example.org/other".into();
        let mut faster = egress.clone();
        faster.interval_seconds = Some(300);
        let mut excessive = egress.clone();
        excessive.daily_requests = NonZeroU16::new(25).ok_or("count")?;
        for wrong in [None, Some(other), Some(faster), Some(excessive)] {
            assert!(
                result(&request, review(&[300], None, wrong)?)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        assert!(
            result(&request, review(&[300], Some("text"), Some(egress))?)?
                .validate_for(&request)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reviews_show_ordered_bounded_occurrences_and_the_text() -> TestResult {
        let request = select(AssistantAutomationAction::Preview {
            change: reminder(fridays(0)?),
        })?;
        let valid = |next: &[i64], message: Option<&str>| -> TestResult<bool> {
            Ok(result(&request, review(next, message, None)?)?
                .validate_for(&request)
                .is_ok())
        };
        assert!(valid(&[300, 400, 500], Some("ticket"))?);
        assert!(!valid(&[], Some("ticket"))?);
        assert!(!valid(&[300, 400, 500, 600], Some("ticket"))?);
        assert!(!valid(&[400, 300], Some("ticket"))?);
        assert!(!valid(&[300, 300], Some("ticket"))?);
        assert!(!valid(&[80], Some("ticket"))?);
        assert!(!valid(&[3_000_000], Some("ticket"))?);
        assert!(!valid(&[300], None)?);
        assert!(!valid(&[300], Some(" "))?);
        let long = "a".repeat(ASSISTANT_REMINDER_BYTES + 1);
        assert!(!valid(&[300], Some(&long))?);
        let mut slow = result(&request, review(&[300], Some("ticket"), None)?)?;
        if let AssistantAutomationResult::Review { review_until, .. } = &mut slow.result {
            *review_until = at(91)?;
        }
        assert!(slow.validate_for(&request).is_err());

        let once = AssistantAutomationTiming::Once {
            due_at: at(300)?,
            time_zone: "UTC".into(),
            expires_at: at(900)?,
        };
        let request = select(AssistantAutomationAction::Preview {
            change: reminder(once),
        })?;
        result(&request, review(&[300], Some("ticket"), None)?)?.validate_for(&request)?;
        assert!(
            result(&request, review(&[301], Some("ticket"), None)?)?
                .validate_for(&request)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn schedule_requests_are_bounded() -> TestResult {
        let accepted = |change| -> TestResult<bool> {
            Ok(select(AssistantAutomationAction::Preview { change })?
                .validate()
                .is_ok())
        };
        assert!(accepted(reminder(fridays(0)?))?);
        assert!(accepted(research(fridays(3600)?))?);
        assert!(!accepted(research(fridays(3601)?))?);
        assert!(!accepted(reminder(fridays(1)?))?);
        assert!(!accepted(reminder(interval()?))?);
        for (pointer, value) in [
            ("/recurrence/rule/days", json!([])),
            ("/recurrence/rule/days", json!(["friday", "friday"])),
            ("/recurrence/rule/days", json!(["friday", "monday"])),
            ("/recurrence/wall_minute", json!(1440)),
            ("/recurrence/time_zone", json!("Europe/../etc passwd")),
            ("/recurrence/end", json!({"kind":"count","runs":1})),
            ("/recurrence/end", json!({"kind":"count","runs":367})),
            ("/recurrence/end/date", json!("1971-01-01")),
            ("/recurrence/end/date", json!("1969-12-01")),
            ("/recurrence/rule", json!({"kind":"month_day","day":32})),
        ] {
            let mut timing = json!(fridays(0)?);
            *timing.pointer_mut(pointer).ok_or("field")? = value;
            assert!(
                !accepted(reminder(serde_json::from_value(timing)?))?,
                "{pointer}"
            );
        }
        for url in [
            "http://example.org/",
            "https://",
            "https:///path",
            "https://user@example.org/",
            "https://example.org/?q=1",
            "https://example.org/#part",
            "https://example.org/a b",
        ] {
            let mut change = research(interval()?);
            if let AssistantAutomationChange::CreateResearch { url: target, .. } = &mut change {
                *target = url.into();
            }
            assert!(!accepted(change)?, "{url}");
        }
        assert!(!accepted(AssistantAutomationChange::Edit {
            id: "trip".into(),
            expected: 1,
            edit: serde_json::from_value(json!({}))?,
        })?);
        for expected in [0, u64::MAX] {
            assert!(!accepted(AssistantAutomationChange::Resume {
                id: "trip".into(),
                expected,
                expires_at: None,
            })?);
        }

        let request = select(AssistantAutomationAction::Page { offset: 0 })?;
        let rows = (0..=ASSISTANT_AUTOMATION_PAGE)
            .map(|index| -> TestResult<AssistantAutomationRow> {
                let mut entry = row(&reminder(fridays(0)?))?;
                entry.id = format!("n{index}");
                Ok(entry)
            })
            .collect::<TestResult<Vec<_>>>()?;
        let page = |rows: &[AssistantAutomationRow], next_offset| {
            result(
                &request,
                AssistantAutomationResult::Schedules {
                    rows: rows.to_vec(),
                    next_offset,
                },
            )
        };
        page(&rows[..10], Some(10))?.validate_for(&request)?;
        assert!(page(&rows, None)?.validate_for(&request).is_err());
        assert!(
            page(&[rows[0].clone(), rows[0].clone()], None)?
                .validate_for(&request)
                .is_err()
        );
        let mut busy = rows[0].clone();
        busy.busy = true;
        assert!(page(&[busy], None)?.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_gap_is_never_an_unchanged_page() -> TestResult {
        let gap = json!({"kind":"unavailable","gap":"unreachable"});
        assert!(serde_json::from_value::<AssistantRunOutcome>(gap.clone()).is_ok());
        let mut injected = gap;
        injected["change"] = json!("unchanged");
        assert!(serde_json::from_value::<AssistantRunOutcome>(injected).is_err());

        let request = select(AssistantAutomationAction::Runs {
            schedule: "trip".into(),
            after: Some(WorkId::try_from_str("work:9")?),
        })?;
        let run = |work: &str, evidence, excerpt: Option<&str>| -> TestResult<AssistantRunRow> {
            Ok(AssistantRunRow {
                work: WorkId::try_from_str(work)?,
                due_at: Timestamp::UNIX_EPOCH,
                completed_at: Timestamp::UNIX_EPOCH,
                outcome: AssistantRunOutcome::Measured {
                    url: "https://example.org/news".into(),
                    observed_at: Timestamp::UNIX_EPOCH,
                    change: AssistantRunChange::Unchanged,
                    compared_with: Some(WorkId::try_from_str("work:1")?),
                    digest: ContentDigest::of(b"page"),
                    evidence,
                    excerpt: excerpt.map(str::to_owned),
                },
                report: Some(AssistantResearchReport {
                    partial: true,
                    findings: vec![AssistantResearchFinding {
                        text: "No strike".into(),
                        evidence: vec![ContentDigest::of(b"page")],
                    }],
                    gaps: vec![AssistantRunGap::Timeout],
                    next_step: None,
                }),
                saved_note: None,
            })
        };
        let runs = |rows, next: Option<&str>| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantAutomationResult::Runs {
                    schedule: "trip".into(),
                    rows,
                    next: next.map(WorkId::try_from_str).transpose()?,
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        let state = AssistantEvidenceState::Available;
        assert!(runs(vec![run("work:8", state, Some("text"))?], None)?);
        assert!(runs(
            vec![run("work:8", AssistantEvidenceState::Withdrawn, None)?],
            None
        )?);
        assert!(!runs(
            vec![run(
                "work:8",
                AssistantEvidenceState::Withdrawn,
                Some("text")
            )?],
            None
        )?);
        assert!(!runs(vec![run("work:9", state, None)?], None)?);
        assert!(!runs(vec![run("a/b", state, None)?], None)?);
        assert!(!runs(
            vec![run("work:8", state, None)?, run("work:8", state, None)?],
            None
        )?);
        let full = (2..8)
            .map(|index| run(&format!("work:{index}"), state, None))
            .collect::<TestResult<Vec<_>>>()?;
        assert!(runs(full.clone(), Some("work:7"))?);
        assert!(!runs(full.clone(), Some("work:2"))?);
        assert!(!runs(full[..2].to_vec(), Some("work:3"))?);
        let mut twice = run("work:8", state, None)?;
        if let Some(report) = &mut twice.report {
            report.findings[0].evidence = vec![ContentDigest::of(b"page"); 2];
        }
        assert!(!runs(vec![twice], None)?);
        Ok(())
    }

    fn run_now(request: &str) -> AssistantAutomationChange {
        AssistantAutomationChange::RunNow {
            id: "trip".into(),
            expected: 3,
            request: request.into(),
        }
    }

    #[test]
    fn a_requested_run_names_one_revision_and_one_request() -> TestResult {
        let accepted = |change| -> TestResult<bool> {
            Ok(select(AssistantAutomationAction::Preview { change })?
                .validate()
                .is_ok())
        };
        assert!(accepted(run_now("run-3"))?);
        for request in ["", "-run", "a b", "../run"] {
            assert!(!accepted(run_now(request))?, "{request}");
        }
        for expected in [0, u64::MAX] {
            assert!(!accepted(AssistantAutomationChange::RunNow {
                id: "trip".into(),
                expected,
                request: "run-3".into(),
            })?);
        }
        let wire = json!({"kind":"run_now","id":"trip","expected":3,"request":"run-3"});
        assert_eq!(json!(run_now("run-3")), wire);
        for field in ["owner", "due_at", "url"] {
            let mut injected = wire.clone();
            injected[field] = json!("other");
            assert!(serde_json::from_value::<AssistantAutomationChange>(injected).is_err());
        }
        // The older changes keep their exact form.
        assert_eq!(
            json!(AssistantAutomationChange::Resume {
                id: "trip".into(),
                expected: 3,
                expires_at: None,
            }),
            json!({"kind":"resume","id":"trip","expected":3})
        );
        Ok(())
    }

    #[test]
    fn a_requested_run_shows_its_network_use_and_moves_no_date() -> TestResult {
        let request = select(AssistantAutomationAction::Preview {
            change: run_now("run-3"),
        })?;
        let valid = |reminders, research, answer| -> TestResult<bool> {
            let mut answer = result(&request, answer)?;
            answer.access.reminders = reminders;
            answer.access.research = research;
            Ok(answer.validate_for(&request).is_ok())
        };
        let text = || review(&[], Some("ticket"), None);
        let network = || -> TestResult<_> { review(&[], None, Some(egress()?)) };
        assert!(valid(true, false, text()?)?);
        assert!(valid(false, true, network()?)?);
        assert!(!valid(true, false, network()?)?);
        assert!(!valid(false, false, text()?)?);
        assert!(valid(false, true, review(&[], None, None)?)?);
        assert!(!valid(true, true, review(&[300], Some("ticket"), None)?)?);
        assert!(!valid(
            true,
            true,
            review(&[], Some("ticket"), Some(egress()?))?
        )?);

        let request = apply(run_now("run-3"))?;
        let applied = |row: &AssistantAutomationRow, replay| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantAutomationResult::Applied {
                    row: Box::new(row.clone()),
                    replay,
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        let mut stored = row(&research(interval()?))?;
        stored.revision = 4;
        stored.can_edit = false;
        assert!(!applied(&stored, false)?);
        stored.busy = true;
        assert!(applied(&stored, false)?);
        assert!(applied(&stored, true)?);
        // A requested topic research can wait for an answer meanwhile.
        let mut parked = stored.clone();
        parked.kind = AssistantAutomationKind::Survey;
        (parked.url, parked.term) = (None, None);
        parked.pending_domains = vec!["example.org".into()];
        assert!(applied(&parked, false)?);
        // A finished run or a pause has written a later revision.
        stored.revision = 5;
        stored.busy = false;
        stored.status = AssistantAutomationStatus::Paused;
        assert!(applied(&stored, true)?);
        assert!(!applied(&stored, false)?);
        stored.revision = 3;
        assert!(!applied(&stored, true)?);
        Ok(())
    }

    #[test]
    fn saving_a_result_needs_its_own_access_and_names_the_exact_run() -> TestResult {
        let request = select(AssistantAutomationAction::SaveResult {
            schedule: "trip".into(),
            run: WorkId::try_from_str("work:1")?,
        })?;
        assert!(request.action.writes());
        let saved = |run: &str| {
            result(
                &request,
                AssistantAutomationResult::Saved {
                    schedule: "trip".into(),
                    run: WorkId::try_from_str(run)?,
                    note: "result-1".into(),
                    revision: 1,
                    replay: true,
                },
            )
        };
        let mut answer = saved("work:1")?;
        answer.validate_for(&request)?;
        answer.access.save_results = false;
        assert!(answer.validate_for(&request).is_err());
        assert!(saved("work:2")?.validate_for(&request).is_err());
        Ok(())
    }
}
