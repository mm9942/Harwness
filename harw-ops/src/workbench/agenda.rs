//! Owner-reviewed personal workbench operations.
//!
//! The encrypted notebook transaction owns the calendar and evidence only.
//! A reservation is an intent, never proof that a job ran. The coordinator
//! hands off every occurrence through TriggerAdmissionStore and JobStore.
//! There is no model, transport, identity lookup or ambient clock here.

use harw_knowledge::workbench::{
    assistant::{Author, NoteRef, Notebook, valid_id, valid_text},
    topic::TopicState,
};
use harw_memory::routing::federation::WorkRecordRef;
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};

mod evidence;
mod recurrence;
mod survey;
pub use evidence::{
    Delta, ExpiryBucket, ExtendedHealth, Gap, HealthCheck, HealthReason, HealthRow, HealthState,
    MAX_FETCHES, MAX_FINDINGS, MAX_HIT_BYTES, MAX_HITS, MAX_OPEN_POINTS, MAX_PASSAGE_BYTES,
    MAX_QUERIES, MAX_UPDATES, Measurement, Observation, ResearchAnswer, ResearchFinding,
    ResearchGap, ResearchQuery, ResearchRun, ResearchSource, ResearchState, ResearchStep,
    ResearchUpdate, SetupHealth, SetupScope, measure, passages,
};
pub use recurrence::{
    MAX_JITTER_SECS, MAX_OCCURRENCES, QuietHours, Recurrence, RecurrenceEnd, RecurrenceRule,
};
pub use survey::{
    CandidateState, DomainDecision, MAX_ASKED, MAX_CANDIDATES, Parked, ReadSource,
    ResearchCandidate, ResearchProgress, StepCharge, StepKind, StepSlot,
};

pub const MAX_SCHEDULES: usize = 128;
pub const MAX_ACTIVE: usize = 32;
pub const MAX_WEB_PER_DAY: usize = 24;
pub const MAX_WEB_BYTES: usize = 256 * 1024;
pub const WEB_TIMEOUT_SECS: u64 = 12;
pub const MAX_REMINDER_BYTES: usize = 4096;
/// Model calls of all wakes within 24 hours, unless the owner set a limit.
pub const MAX_WAKES_PER_DAY: usize = 4;
pub const MAX_WAKE_MEMORIES: usize = 8;
/// Notebook space kept free for each remaining wake.
pub const MAX_WAKE_BYTES: usize = 8192;
/// Notebook space kept free for each remaining run of a topic research.
pub const MAX_SURVEY_BYTES: usize = 16 * 1024;
/// Planned dates of one recurring wake or topic research.
const MAX_WAKE_RUNS: usize = 64;
const WAKE_CALENDAR: &str =
    "Ein wiederkehrender Überblick oder Denkauftrag benötigt 2 bis 64 Termine ohne Streuung.";
const SURVEY_CALENDAR: &str =
    "Eine wiederkehrende Themenrecherche benötigt 2 bis 64 Termine ohne Streuung.";
const DAY: SignedDuration = SignedDuration::from_secs(86400);
/// Bounded replay evidence. An older replay with a choice becomes a conflict.
const MAX_LINK_RECEIPTS: usize = 64;
/// Requested runs that one schedule remembers. An ID is never dropped, so it
/// can never start a second run.
pub const MAX_RUN_REQUESTS: usize = 64;
const MAX_HORIZON: SignedDuration = SignedDuration::from_secs(366 * 86400);

/// Only a digest of a host-resolved enrollment and a stable device ID.
/// The host independently holds the live authority for every operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub device: DeviceId,
    pub enrollment: u64,
    pub grant_revision: std::num::NonZeroU64,
    pub digest: ContentDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Notify with exactly the body of the reviewed note.
    Reminder,
    /// One explicitly requested, owner-authored anniversary notification.
    /// The host revalidates the private calendar and contact policy at use.
    PersonaAnniversary {
        calendar_year: i32,
        anchor: ContentDigest,
        persona_revision: u64,
        quiet_from: jiff::civil::Time,
        quiet_until: jiff::civil::Time,
    },
    /// Local status of an explicitly handed-off bootstrap receipt. Never
    /// contacts a provider, starts services or performs repairs.
    SetupHealth {
        receipt: ContentDigest,
        /// Further read-only checks, approved on their own. Omitting it
        /// preserves the exact approval bytes of a schedule without them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<SetupScope>,
        interval_seconds: u32,
        max_runs: u16,
        notify_changes: bool,
    },
    /// Exact URL, single GET, no redirects, no inference or discovered targets.
    /// The term is matched locally and never leaves the coordinator.
    Research {
        url: String,
        term: String,
        /// Commitment to a verified completed turn for a single owner-reviewed
        /// check. Omitting it preserves the exact recurring approval bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_turn: Option<ContentDigest>,
        interval_seconds: u32,
        max_runs: u16,
        notify_changes: bool,
    },
    /// One bounded model call over authorized results since the last
    /// briefing. The note names the focus.
    Briefing { processor: ContentDigest },
    /// One bounded model call about the reviewed question in the note.
    Reflect {
        about: Question,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        memories: Vec<MemoryPick>,
        processor: ContentDigest,
    },
    /// Research of one topic over several sources. The note holds the reviewed
    /// question. The model plans the searches and writes the findings, but it
    /// has no tools, and only the owner admits a further website.
    Survey {
        topic: WorkId,
        /// The one host that receives the search queries.
        search_host: String,
        processor: ContentDigest,
        /// Notify only about a first or a changed result.
        only_changes: bool,
        /// Released memories by revision, never their text. Only the request
        /// that writes the findings reads them. Omitting them preserves the
        /// exact approval bytes of a schedule without them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        records: Vec<WorkRecordRef>,
    },
}

/// What a scheduled reflection looks at besides its note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "on", rename_all = "snake_case", deny_unknown_fields)]
pub enum Question {
    // The braces make serde refuse unknown fields here as well.
    Note {},
    Topic {
        id: WorkId,
    },
    /// Only while the goal of this exact watch has a blocked step.
    Goal {
        watch: WorkId,
        created: u64,
    },
}

/// The name of one stored memory, never its content. Its own release for this
/// model decides at every wake whether it may be used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryPick {
    pub space: String,
    pub fact: String,
}

/// The stored result of one wake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wake {
    /// End of the period this wake covers.
    pub until: Timestamp,
    /// Exact inbox text. None means nothing to say, or removed with a source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Only for a reflection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
    /// At most 24. A result is only used while all of them still stand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<WakeSource>,
    /// Measured tokens. None is unknown, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

impl Wake {
    /// Remove everything that was derived from a source. The covered period
    /// and the charge stay.
    pub fn forget(&mut self) {
        self.message = None;
        self.checkpoint = None;
    }
}

/// Where the next reflection about the same question continues.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub revision: u64,
    pub progress: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WakeSource {
    Memory {
        space: String,
        fact: String,
        revision: u64,
        digest: ContentDigest,
        grant_revision: std::num::NonZeroU64,
        processor: ContentDigest,
    },
    Topic {
        id: WorkId,
        revision: u64,
    },
    Run {
        schedule: WorkId,
        work: WorkId,
    },
    Watch {
        id: WorkId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: WorkId,
    pub source: NoteRef,
    pub action: Action,
    /// An unambiguous UTC instant, also the fixed-interval anchor and the
    /// first calendar anchor of a recurrence. The zone also determines the
    /// approved local day of an anniversary. A DST change never duplicates
    /// or skips an occurrence.
    pub due_at: Timestamp,
    pub timezone: String,
    pub expires_at: Timestamp,
    /// Omitting it preserves the exact approval bytes of older schedules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<Recurrence>,
    /// Only for notices without an exact time (source and setup checks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
}

impl Plan {
    pub fn validate(
        &self,
        notes: &Notebook,
        now: Timestamp,
        grant_expiry: Timestamp,
    ) -> Result<(), &'static str> {
        if !valid_id(&self.id) || !valid_id(&self.source.id) {
            return Err("Ungültige Termin- oder Notiz-ID.");
        }
        let source = notes
            .resolve(&self.source)
            .ok_or("Die Notizrevision ist nicht mehr aktiv.")?;
        if notes.source_forgotten(&self.source.id) {
            return Err(
                "Eine Quelle dieser Notiz wurde entfernt. Zuerst die Verknüpfung prüfen oder lösen.",
            );
        }
        if !valid_text(&self.timezone, 80, false)
            || TimeZone::get(&self.timezone).is_err()
            || self.expires_at <= now
            || self.due_at >= self.expires_at
            || self.expires_at > grant_expiry
            || self.expires_at.duration_since(now) > MAX_HORIZON
            || now.duration_since(self.due_at) > SignedDuration::from_secs(86400)
        {
            return Err("Zeitzone, Termin oder Freigabefrist ist ungültig.");
        }
        match &self.action {
            Action::Reminder | Action::PersonaAnniversary { .. }
                if source.text.len() > MAX_REMINDER_BYTES =>
            {
                return Err("Die bestätigte Erinnerung darf höchstens 4096 Bytes enthalten.");
            }
            Action::SetupHealth {
                receipt,
                interval_seconds,
                max_runs,
                ..
            } => {
                if self.source.id.as_str() != format!("setup-{receipt}")
                    || self.source.revision != 1
                    || !notes.get(&self.source.id).is_some_and(|note| {
                        note.current.author == (Author::Setup { receipt: *receipt })
                    })
                    || !(3600..=90 * 86400).contains(interval_seconds)
                    || !(2..=32).contains(max_runs)
                {
                    return Err(
                        "Lokale Prüfung benötigt den unveränderten Übergabebeleg, mindestens eine Stunde Abstand und 2 bis 32 Läufe.",
                    );
                }
            }
            Action::Research {
                url,
                term,
                source_turn,
                interval_seconds,
                max_runs,
                notify_changes,
            } => {
                let valid_budget = if source_turn.is_some() {
                    *max_runs == 1 && *interval_seconds == 0 && !*notify_changes
                } else if self.recurrence.is_some() {
                    // The calendar rule replaces the interval. Its budget is
                    // checked in validate_calendar.
                    true
                } else {
                    (300..=90 * 86400).contains(interval_seconds) && (2..=64).contains(max_runs)
                };
                if !valid_text(url, 2048, false)
                    || !valid_text(term, 128, false)
                    || term.trim() != term
                    || !valid_budget
                {
                    return Err(
                        "Recherche erfordert einen Suchbegriff und entweder einen einzelnen Gesprächsauftrag oder 2 bis 64 Prüfungen mit 300 bis 7776000 Sekunden Abstand.",
                    );
                }
            }
            Action::PersonaAnniversary {
                calendar_year,
                quiet_from,
                quiet_until,
                ..
            } => {
                let zone = TimeZone::get(&self.timezone).map_err(|_| "Ungültige Zeitzone.")?;
                let local = zone.to_datetime(self.due_at);
                let from = *quiet_from;
                let until = *quiet_until;
                let quiet = QuietHours { from, until }.contains(local.time());
                if !(1..=9999).contains(calendar_year)
                    || i32::from(local.year()) != *calendar_year
                    || local.date() != zone.to_datetime(self.expires_at).date()
                    || quiet
                    || [from, until]
                        .iter()
                        .any(|time| time.second() != 0 || time.subsec_nanosecond() != 0)
                    || !notes
                        .get(&self.source.id)
                        .is_some_and(|note| note.current.author == Author::Owner)
                {
                    return Err(
                        "Für den Jahrestag werden eine eigene Notiz und ein Termin außerhalb der Ruhezeit am bestätigten Tag benötigt.",
                    );
                }
            }
            Action::Briefing { .. } | Action::Reflect { .. } => {
                self.validate_wake(notes, &source.text)?;
            }
            Action::Survey {
                topic,
                search_host,
                records,
                ..
            } => {
                if source.text.trim().is_empty() || source.text.len() > MAX_REMINDER_BYTES {
                    return Err(
                        "Die bestätigte Forschungsfrage darf nicht leer sein und höchstens 4096 Bytes enthalten.",
                    );
                }
                if !notes
                    .topics()
                    .get(topic)
                    .is_some_and(|topic| topic.state != TopicState::Closed)
                {
                    return Err("Das Forschungsthema fehlt oder ist geschlossen.");
                }
                if !canonical_host(search_host) {
                    return Err("Der bestätigte Suchdienst ist ungültig.");
                }
                if !records.is_empty() && !WorkRecordRef::valid_set(records) {
                    return Err("Höchstens acht verschiedene, gültige Erinnerungen sind möglich.");
                }
            }
            Action::Reminder => {}
        }
        self.validate_calendar()
    }

    fn validate_wake(&self, notes: &Notebook, text: &str) -> Result<(), &'static str> {
        if text.trim().is_empty() || text.len() > MAX_REMINDER_BYTES {
            return Err(
                "Die bestätigte Frage oder der Schwerpunkt darf nicht leer sein und höchstens 4096 Bytes enthalten.",
            );
        }
        let Action::Reflect {
            about, memories, ..
        } = &self.action
        else {
            return Ok(());
        };
        if memories.len() > MAX_WAKE_MEMORIES
            || memories.iter().enumerate().any(|(index, pick)| {
                !valid_text(&pick.space, 128, false)
                    || !valid_text(&pick.fact, 128, false)
                    || memories.iter().take(index).any(|other| other == pick)
            })
        {
            return Err("Höchstens acht verschiedene, gültige Erinnerungen sind möglich.");
        }
        let valid = match about {
            Question::Note {} => true,
            Question::Topic { id } => notes
                .topics()
                .get(id)
                .is_some_and(|topic| topic.state != TopicState::Closed),
            Question::Goal { watch, created } => valid_id(watch) && *created > 0,
        };
        if !valid {
            return Err(
                "Das Forschungsthema fehlt oder ist geschlossen, oder die Zielbeobachtung ist ungültig.",
            );
        }
        Ok(())
    }

    fn validate_calendar(&self) -> Result<(), &'static str> {
        if self
            .quiet_hours
            .is_some_and(|quiet| self.exact() || !quiet.valid())
        {
            return Err(
                "Eine Ruhezeit gilt nur für Prüfungen und benötigt zwei verschiedene Uhrzeiten in vollen Minuten.",
            );
        }
        // The scheduler drops a held notice once the approval has expired. A
        // window reaching the expiry would swallow a change found late, also
        // by an interval check or a merged run without a fixed last instant.
        if self.quiet_hours.is_some()
            && self
                .expires_at
                .checked_sub(SignedDuration::from_nanos(1))
                .ok()
                .is_none_or(|last| self.quiet_until(last).is_some())
        {
            return Err(
                "Die Freigabefrist darf weder in der Ruhezeit noch genau an deren Ende liegen, sonst ginge eine zurückgehaltene Meldung verloren.",
            );
        }
        let Some(recurrence) = &self.recurrence else {
            return Ok(());
        };
        let budget = match &self.action {
            Action::Reminder
            | Action::Briefing { .. }
            | Action::Reflect { .. }
            | Action::Survey { .. }
                if recurrence.jitter_seconds == 0 =>
            {
                None
            }
            Action::Research {
                source_turn: None,
                interval_seconds: 0,
                max_runs,
                ..
            } if (2..=64).contains(max_runs) => Some(usize::from(*max_runs)),
            _ if self.thinks() => return Err(WAKE_CALENDAR),
            _ if self.surveys() => return Err(SURVEY_CALENDAR),
            _ => {
                return Err(
                    "Eine Kalenderregel gilt nur für Erinnerungen ohne Streuung und für Recherchen mit 2 bis 64 Prüfungen ohne festen Abstand.",
                );
            }
        };
        let planned = recurrence.occurrences(self.due_at)?;
        if self.thinks() && !(2..=MAX_WAKE_RUNS).contains(&planned.len()) {
            return Err(WAKE_CALENDAR);
        }
        if self.surveys() && !(2..=MAX_WAKE_RUNS).contains(&planned.len()) {
            return Err(SURVEY_CALENDAR);
        }
        if recurrence.timezone != self.timezone
            || planned.first() != Some(&self.due_at)
            || budget.is_some_and(|runs| runs != planned.len())
        {
            return Err("Zeitzone, erster Termin oder Anzahl passt nicht zur Kalenderregel.");
        }
        let end = planned
            .last()
            .and_then(|last| {
                last.checked_add(SignedDuration::from_secs(i64::from(
                    recurrence.jitter_seconds,
                )))
                .ok()
            })
            .map(|last| self.quiet_until(last).unwrap_or(last));
        if end.is_none_or(|end| end >= self.expires_at) {
            return Err("Die Freigabefrist muss nach dem letzten Termin der Kalenderregel liegen.");
        }
        Ok(())
    }

    #[must_use]
    pub fn research(&self) -> bool {
        matches!(self.action, Action::Research { .. })
    }

    /// A setup check that the owner approved with the further checks.
    #[must_use]
    pub fn extended_setup(&self) -> bool {
        matches!(self.action, Action::SetupHealth { scope: Some(_), .. })
    }

    /// An extended setup check that asks the update service once per run.
    #[must_use]
    pub fn requests_update(&self) -> bool {
        matches!(
            &self.action,
            Action::SetupHealth {
                scope: Some(scope),
                ..
            } if scope.online_update_check
        )
    }

    /// One bounded model call at each occurrence.
    #[must_use]
    pub fn thinks(&self) -> bool {
        matches!(
            self.action,
            Action::Briefing { .. } | Action::Reflect { .. }
        )
    }

    /// A research of one topic over several sources. It has web requests and
    /// model calls, so neither [`Self::research`] nor [`Self::thinks`] covers
    /// it.
    #[must_use]
    pub fn surveys(&self) -> bool {
        matches!(self.action, Action::Survey { .. })
    }

    /// The owner chose the exact time, so quiet hours never hold the notice.
    #[must_use]
    pub fn exact(&self) -> bool {
        matches!(
            self.action,
            Action::Reminder | Action::PersonaAnniversary { .. }
        )
    }

    /// Upper bound of the results this schedule can still record.
    #[must_use]
    pub fn max_runs(&self) -> u16 {
        match (&self.action, &self.recurrence) {
            (Action::Research { max_runs, .. } | Action::SetupHealth { max_runs, .. }, _) => {
                *max_runs
            }
            (
                Action::Reminder
                | Action::Briefing { .. }
                | Action::Reflect { .. }
                | Action::Survey { .. },
                Some(recurrence),
            ) => {
                let planned = recurrence
                    .occurrences(self.due_at)
                    .map_or(MAX_OCCURRENCES, |planned| planned.len());
                u16::try_from(planned).unwrap_or(u16::MAX)
            }
            (
                Action::Reminder
                | Action::PersonaAnniversary { .. }
                | Action::Briefing { .. }
                | Action::Reflect { .. }
                | Action::Survey { .. },
                _,
            ) => 1,
        }
    }

    /// First execution, including the bounded delay of a recurring check.
    #[must_use]
    pub fn first_due(&self) -> Timestamp {
        self.due_for(self.due_at)
    }

    fn due_for(&self, anchor: Timestamp) -> Timestamp {
        self.recurrence
            .as_ref()
            .and_then(|rule| anchor.checked_add(rule.delay(&self.id, anchor)).ok())
            .unwrap_or(anchor)
    }

    /// Earliest publication of a notice that falls into quiet hours. Without
    /// a computable end it is held until the approval expires, never leaked.
    #[must_use]
    pub fn quiet_until(&self, at: Timestamp) -> Option<Timestamp> {
        let quiet = self.quiet_hours?;
        let Ok(zone) = TimeZone::get(&self.timezone) else {
            return Some(self.expires_at);
        };
        if !quiet.contains(zone.to_datetime(at).time()) {
            return None;
        }
        Some(quiet.end_after(&zone, at).unwrap_or(self.expires_at))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    Revoked,
}

impl Status {
    #[must_use]
    pub fn active(self) -> bool {
        matches!(self, Self::Scheduled | Self::Paused)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub due_at: Timestamp,
    pub reserved_at: Timestamp,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notification {
    None,
    Pending,
    Published,
    Withdrawn,
    Suppressed,
}

/// The calendar occurrence a run belongs to. `skipped` counts later misses
/// that were merged into the same run instead of being caught up one by one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Occurrence {
    pub anchor: Timestamp,
    pub skipped: u32,
}

/// Stable identity of a reserved occurrence. It excludes the revision, the
/// due time and the delay, none of which make it a different occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct OccurrenceKey<'a> {
    schedule: &'a WorkId,
    anchor: Timestamp,
}

/// Historical evidence with a link to the authoritative completed occurrence.
/// Failures never replace the last comparable measurement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub work_id: WorkId,
    pub reservation: Reservation,
    pub completed_at: Timestamp,
    pub observation: Observation,
    pub compared_with: Option<WorkId>,
    pub delta: Option<Delta>,
    /// Publication to the durable inbox is independent of handset delivery.
    pub inbox: Notification,
    /// Absent without a recurrence, which is distinct from zero misses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<Occurrence>,
    /// Earliest publication of a notice held during quiet hours. Stored, so
    /// that the wake time never depends on the installed zone data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_at: Option<Timestamp>,
}

impl Run {
    fn publication(&self) -> Option<Timestamp> {
        (self.inbox == Notification::Pending).then(|| self.notice_at.unwrap_or(self.completed_at))
    }
}

/// What the owner decided for the schedules that use a changed note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkChoice {
    /// End every linked schedule together with the change.
    Cancel,
    /// Keep them on the reviewed note revision. The approved plan, its target,
    /// interval and end stay exactly as they were.
    Detach,
}

/// The reviewed source of a schedule that outlives its note revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detached {
    pub at: Timestamp,
    /// Exact reviewed text, only for actions that deliver or think about it.
    /// Deleting the note removes its whole history, so nothing else could
    /// supply it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

/// One owner decision for the schedules of a changed note. It answers a
/// repeated command without stopping or keeping anything a second time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkReceipt {
    pub note: WorkId,
    pub revision: u64,
    pub choice: LinkChoice,
    pub schedules: Vec<WorkId>,
    pub receipt: ContentDigest,
}

/// The regular date that waits behind a requested run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Regular {
    pub next_due: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Timestamp>,
}

/// One run the owner asked for beside the regular dates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    pub id: WorkId,
    /// Schedule revision written by this request.
    pub revision: u64,
    pub at: Timestamp,
    /// Only while the request is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regular: Option<Regular>,
    /// The run it became. None while open and after a pause or an end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<WorkId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunRefusal {
    /// Another revision is current, or the ID belongs to another request.
    Conflict,
    Refused(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub plan: Plan,
    pub binding: Binding,
    pub approval: ContentDigest,
    pub approved_at: Timestamp,
    pub revision: u64,
    pub status: Status,
    pub next_due: Option<Timestamp>,
    pub reservation: Option<Reservation>,
    pub runs: Vec<Run>,
    /// Calendar anchor of `next_due`, only for a recurrence. The delay and a
    /// snooze move `next_due` but never the anchor, so neither causes drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Timestamp>,
    /// Set only by the owner's choice to keep this schedule after a change of
    /// its note. `plan.source` still names the reviewed revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached: Option<Detached>,
    /// Every requested run, also a finished or withdrawn one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RunRequest>,
}

#[derive(Clone, Copy)]
pub enum Control {
    Pause,
    Resume,
    Cancel,
    Snooze(Timestamp),
}

impl Entry {
    #[must_use]
    pub fn due(&self, now: Timestamp) -> bool {
        self.status == Status::Scheduled && self.next_due.is_some_and(|due| due <= now)
    }

    /// Whether a requested run waits or is running.
    #[must_use]
    pub fn run_requested(&self) -> bool {
        self.requests
            .iter()
            .any(|request| request.regular.is_some())
    }

    /// The next regular date, also while a requested run stands before it.
    #[must_use]
    pub fn regular_due(&self) -> Option<Timestamp> {
        self.requests
            .iter()
            .find_map(|request| request.regular)
            .map_or(self.next_due, |regular| Some(regular.next_due))
    }

    /// Runs that the present approval still admits. Research stores their
    /// number over all edits, and so does a rule that counts runs. An edited
    /// last date counts its own dates anew, so there only runs since the
    /// approval are used up.
    #[must_use]
    pub fn runs_left(&self) -> usize {
        let dated = self
            .plan
            .recurrence
            .as_ref()
            .is_some_and(|rule| matches!(rule.end, RecurrenceEnd::Until { .. }));
        let used = if dated && !self.plan.research() {
            self.runs
                .iter()
                .filter(|run| run.reservation.reserved_at >= self.approved_at)
                .count()
        } else {
            self.runs.len()
        };
        usize::from(self.plan.max_runs()).saturating_sub(used)
    }

    /// Put the regular date back. The ID of the request stays used.
    fn withdraw_request(&mut self) {
        if let Some(regular) = self
            .requests
            .iter_mut()
            .find_map(|request| request.regular.take())
        {
            self.next_due = Some(regular.next_due);
            self.anchor = regular.anchor;
        }
    }

    #[must_use]
    pub fn wake(&self) -> Option<Timestamp> {
        let publication = self.runs.iter().find_map(Run::publication);
        let execution = self.next_due.filter(|_| self.status == Status::Scheduled);
        publication.into_iter().chain(execution).min()
    }

    /// Whether the pending notice may be published now. A held notice does
    /// not block the next check.
    #[must_use]
    pub fn notice_due(&self, now: Timestamp) -> bool {
        self.runs
            .iter()
            .find_map(Run::publication)
            .is_some_and(|at| at <= now)
    }

    /// The newest wake which reached the inbox or had nothing to say. A failed
    /// or suppressed one covers no period.
    #[must_use]
    pub fn last_wake(&self) -> Option<&Wake> {
        self.runs
            .iter()
            .rev()
            .find_map(|run| match &run.observation {
                Observation::Wake(wake) if run.inbox != Notification::Suppressed => Some(wake),
                _ => None,
            })
    }

    /// Start of the period which the next wake covers.
    #[must_use]
    pub fn wake_since(&self) -> Timestamp {
        self.last_wake().map_or(self.approved_at, |wake| wake.until)
    }

    /// Hold a pending notice that would be published inside quiet hours, for
    /// example after downtime. Return true if the entry must be saved. This
    /// is no owner change, so an active reservation keeps its revision.
    pub fn defer_notice(&mut self, now: Timestamp) -> bool {
        let Some(end) = self.plan.quiet_until(now) else {
            return false;
        };
        let Some(run) = self
            .runs
            .iter_mut()
            .find(|run| run.inbox == Notification::Pending)
        else {
            return false;
        };
        if run.notice_at.is_some_and(|at| at >= end) {
            return false;
        }
        run.notice_at = Some(end);
        true
    }

    /// The reserved calendar occurrence. None without a recurrence.
    #[must_use]
    pub fn occurrence_key(&self) -> Option<OccurrenceKey<'_>> {
        self.reservation?;
        Some(OccurrenceKey {
            schedule: &self.plan.id,
            anchor: self.anchor?,
        })
    }

    /// A snooze may not reach the next calendar occurrence.
    fn before_next_anchor(&self, at: Timestamp, now: Timestamp) -> bool {
        match (&self.plan.recurrence, self.anchor) {
            (None, None) => true,
            (Some(recurrence), Some(anchor)) => recurrence
                .following(anchor, now, self.runs.len().saturating_add(1))
                .is_ok_and(|following| following.next.is_none_or(|next| at < next)),
            _ => false,
        }
    }

    /// Whether the reviewed source may still be used. A removed basis of the
    /// note also stops a detached schedule.
    #[must_use]
    pub fn source_live(&self, notes: &Notebook) -> bool {
        (self.detached.is_some() || notes.resolve(&self.plan.source).is_some())
            && !notes.source_forgotten(&self.plan.source.id)
    }

    /// Whether the schedule stops or stopped because a source of its note was
    /// removed, and not because the note was edited.
    #[must_use]
    pub fn source_forgotten(&self, notes: &Notebook) -> bool {
        let source = &self.plan.source;
        notes.source_forgotten(&source.id)
            && (self.status == Status::SourceChanged || self.status.active())
            && (self.detached.is_some()
                || notes
                    .get(&source.id)
                    .is_some_and(|note| note.current.receipt == source.receipt))
    }

    /// The exact reviewed text. None for a detached schedule that never
    /// uses it, or once the source is gone.
    #[must_use]
    pub fn source_text<'a>(&'a self, notes: &'a Notebook) -> Option<&'a str> {
        if !self.source_live(notes) {
            return None;
        }
        match &self.detached {
            Some(detached) => detached.text.as_deref(),
            None => notes
                .resolve(&self.plan.source)
                .map(|content| content.text.as_str()),
        }
    }

    /// Forget the pinned text once nothing can deliver it any more. A caller
    /// that settles the last pending notice calls this before its save.
    pub fn release_source(&mut self) {
        if self.status.active() || self.wake().is_some() || self.reservation.is_some() {
            return;
        }
        if let Some(detached) = &mut self.detached {
            detached.text = None;
        }
    }

    /// Whether a change of this note affects the schedule.
    fn follows(&self, note: &WorkId) -> bool {
        &self.plan.source.id == note
            && self.detached.is_none()
            && (self.status.active() || self.wake().is_some() || self.reservation.is_some())
    }

    pub fn suppress_pending(&mut self) {
        for run in &mut self.runs {
            if run.inbox == Notification::Pending {
                run.inbox = Notification::Suppressed;
            }
        }
    }

    /// The caller fences any active JobStore record before invalidating an
    /// in-flight reservation. Terminal schedules cannot be resurrected.
    pub fn stop(&mut self, status: Status) {
        if self.status.active() && !status.active() {
            self.status = status;
            self.next_due = None;
            self.reservation = None;
            self.anchor = None;
            for request in &mut self.requests {
                request.regular = None;
            }
            self.revision = self.revision.saturating_add(1);
        }
        self.release_source();
        if matches!(status, Status::SourceChanged | Status::Revoked) {
            for run in &mut self.runs {
                match &mut run.observation {
                    Observation::Wake(wake) => wake.forget(),
                    Observation::Research(research) => research.forget(),
                    _ => {}
                }
            }
        }
    }

    pub fn control(
        &mut self,
        expected: u64,
        control: Control,
        now: Timestamp,
    ) -> Result<(), &'static str> {
        if expected != self.revision || !self.status.active() {
            return Err("Der Termin wurde geändert oder ist beendet.");
        }
        if matches!(control, Control::Cancel) {
            self.stop(Status::Cancelled);
            return Ok(());
        }
        if self.reservation.is_some() || now >= self.plan.expires_at {
            return Err("Der Termin wird bereits verarbeitet oder ist abgelaufen.");
        }
        match control {
            Control::Pause if self.status == Status::Scheduled => {
                self.withdraw_request();
                self.status = Status::Paused;
            }
            Control::Resume if self.status == Status::Paused => self.status = Status::Scheduled,
            Control::Snooze(at)
                if matches!(self.plan.action, Action::Reminder)
                    && !self.run_requested()
                    && at > now
                    && at < self.plan.expires_at
                    && self.next_due.is_some_and(|due| at > due)
                    && self.before_next_anchor(at, now) =>
            {
                self.next_due = Some(at);
            }
            _ => return Err("Unzulässige Terminänderung."),
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    /// Apply one authenticated result. The subsequent due time is the first
    /// scheduled anchor strictly after completion, never completion + interval.
    /// Calendar occurrences missed until then are merged into this run.
    pub fn finish(
        &mut self,
        reservation: Reservation,
        work_id: WorkId,
        completed_at: Timestamp,
        observation: Observation,
        now: Timestamp,
    ) -> Result<&Run, &'static str> {
        if self.status != Status::Scheduled
            || self.reservation != Some(reservation)
            || self.revision != reservation.revision
            || self.next_due != Some(reservation.due_at)
            || completed_at < reservation.reserved_at
            || completed_at > now
            || now >= self.plan.expires_at
            || self.runs.iter().any(|row| row.work_id == work_id)
        {
            return Err("Die Terminbestätigung ist veraltet.");
        }
        let (compared_with, delta, inbox) = match (&self.plan.action, &observation) {
            (Action::Reminder | Action::PersonaAnniversary { .. }, Observation::Reminder) => {
                (None, None, true)
            }
            (
                Action::SetupHealth {
                    receipt,
                    scope,
                    notify_changes,
                    ..
                },
                Observation::Setup(snapshot),
            ) if &snapshot.receipt == receipt
                && snapshot.observed_at >= reservation.reserved_at
                && snapshot.observed_at <= completed_at
                && scope.is_some() == snapshot.extended.is_some()
                && snapshot.extended.as_ref().is_none_or(ExtendedHealth::valid) =>
            {
                let notable = scope.is_none()
                    || snapshot.notable(self.runs.iter().filter_map(
                        |run| match &run.observation {
                            Observation::Setup(value) => Some(value),
                            _ => None,
                        },
                    ));
                let previous = self
                    .runs
                    .iter()
                    .rev()
                    .find_map(|run| match &run.observation {
                        Observation::Setup(value) => Some((&run.work_id, value)),
                        _ => None,
                    });
                let change = snapshot.delta(previous.map(|(_, v)| v));
                (
                    previous.map(|(work, _)| work.clone()),
                    Some(change),
                    *notify_changes && change.material() && notable,
                )
            }
            (
                Action::Research {
                    url,
                    notify_changes,
                    ..
                },
                Observation::Measured(measurement),
            ) if &measurement.url == url
                && measurement.observed_at >= reservation.reserved_at
                && measurement.observed_at <= completed_at =>
            {
                // An edit of URL or term renews the approval. Earlier runs
                // observed something else and are no baseline.
                let previous = self
                    .runs
                    .iter()
                    .rev()
                    .filter(|run| run.reservation.reserved_at >= self.approved_at)
                    .find_map(|run| match &run.observation {
                        Observation::Measured(value) => Some((&run.work_id, value)),
                        _ => None,
                    });
                let change = measurement.delta(previous.map(|(_, m)| m));
                (
                    previous.map(|(work, _)| work.clone()),
                    Some(change),
                    *notify_changes && change.material(),
                )
            }
            (Action::Briefing { .. } | Action::Reflect { .. }, Observation::Wake(wake))
                if wake.until <= completed_at =>
            {
                (None, None, wake.message.is_some())
            }
            (Action::Survey { only_changes, .. }, Observation::Research(run)) if run.valid() => {
                let previous = self.last_research();
                let change = run.delta(previous.map(|(_, value)| value));
                (
                    previous.map(|(run, _)| run.work_id.clone()),
                    change,
                    run.message.is_some()
                        && (!*only_changes
                            || change.is_none_or(|change| {
                                change == Delta::Baseline || change.material()
                            })),
                )
            }
            (_, Observation::Unavailable(_)) => (None, None, false),
            _ => return Err("Die Beobachtung gehört nicht zum genehmigten Termin."),
        };
        // The next wake covers the period of a failed one, so only a refusal
        // needs the owner. The next research starts anew as well. A withdrawn
        // memory never stands again in this exact revision and release.
        let pause = if self.plan.thinks() || self.plan.surveys() {
            matches!(
                observation,
                Observation::Unavailable(Gap::Refused | Gap::SourceWithdrawn)
            )
        } else {
            matches!(
                observation,
                Observation::Unavailable(
                    Gap::Refused | Gap::Redirect | Gap::Untrusted | Gap::Interrupted
                )
            )
        };
        // Everything fallible happens before the first change to the entry.
        let requested = self.run_requested();
        let following = match (&self.plan.recurrence, self.anchor) {
            (None, None) => None,
            // The regular date waits unchanged, so this run merges nothing.
            (Some(_), Some(anchor)) if requested => Some((
                anchor,
                recurrence::Following {
                    next: None,
                    skipped: 0,
                },
            )),
            (Some(recurrence), Some(anchor)) => {
                let completed = self.runs.len().saturating_add(1);
                Some((anchor, recurrence.following(anchor, now, completed)?))
            }
            _ => return Err("Der Termin passt nicht zu seiner Kalenderregel."),
        };
        let notice_at = if inbox && self.plan.quiet_hours.is_some() {
            // The newer notice replaces a held one, so no burst follows.
            self.suppress_pending();
            self.plan.quiet_until(now)
        } else {
            None
        };
        let finished = work_id.clone();
        self.runs.push(Run {
            work_id,
            reservation,
            completed_at,
            observation,
            compared_with,
            delta,
            inbox: if inbox {
                Notification::Pending
            } else {
                Notification::None
            },
            occurrence: following.as_ref().map(|(anchor, following)| Occurrence {
                anchor: *anchor,
                skipped: following.skipped,
            }),
            notice_at,
        });
        self.reservation = None;
        self.revision = self.revision.saturating_add(1);
        let regular = self.requests.iter_mut().find_map(|request| {
            let regular = request.regular.take()?;
            request.run = Some(finished.clone());
            Some(regular)
        });
        if let Some(regular) = regular {
            self.next_due = Some(regular.next_due);
            self.anchor = regular.anchor;
        } else if let Some((_, following)) = following {
            // A rule with a last date knows no number of runs. After a
            // requested run its last date would be one run too many.
            let spent =
                self.requests.iter().any(|request| request.run.is_some()) && self.runs_left() == 0;
            let next = following.next.filter(|_| !spent);
            self.next_due = next
                .map(|next| self.plan.due_for(next))
                .filter(|due| *due < self.plan.expires_at);
            self.anchor = next.filter(|_| self.next_due.is_some());
        } else {
            self.next_due = match &self.plan.action {
                Action::SetupHealth {
                    interval_seconds,
                    max_runs,
                    ..
                }
                | Action::Research {
                    interval_seconds,
                    max_runs,
                    ..
                } if self.runs.len() < usize::from(*max_runs) => {
                    next_anchor(reservation.due_at, now, *interval_seconds)
                        .filter(|next| *next < self.plan.expires_at)
                }
                _ => None,
            };
        }
        if self.next_due.is_none() {
            self.status = Status::Finished;
        } else if pause {
            self.status = Status::Paused;
        }
        self.release_source();
        self.runs.last().ok_or("Fehlender Ergebnisbeleg.")
    }
}

/// A lowercase name or an address, without scheme, port, path or spaces.
fn canonical_host(host: &str) -> bool {
    let address = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok());
    address
        || (host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.bytes().all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || matches!(byte, b'-' | b'_')
                    })
            }))
}

fn next_anchor(anchor: Timestamp, now: Timestamp, interval_seconds: u32) -> Option<Timestamp> {
    let interval = i64::from(interval_seconds);
    let elapsed = now.duration_since(anchor).as_secs();
    let slots = elapsed.checked_div(interval)?.checked_add(1)?;
    anchor
        .checked_add(SignedDuration::from_secs(interval.checked_mul(slots)?))
        .ok()
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agenda {
    pub entries: Vec<Entry>,
    // Independent of the mutable rows. Cancelling an admitted check cannot
    // refund its charge, even if a process died before recording the result.
    web_reservations: Vec<Timestamp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    link_receipts: Vec<LinkReceipt>,
    /// As for `web_reservations`, a cancelled wake keeps its charge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    wake_reservations: Vec<Timestamp>,
    /// At most one running topic research for each schedule.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    surveys: Vec<ResearchProgress>,
    /// The owner's answers about websites outside the approved list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    domains: Vec<DomainDecision>,
}

impl Agenda {
    #[must_use]
    pub fn find(&self, id: &WorkId) -> Option<&Entry> {
        self.entries.iter().find(|row| &row.plan.id == id)
    }

    pub fn find_mut(&mut self, id: &WorkId) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|row| &row.plan.id == id)
    }

    /// Schedules that a change of this note would affect.
    pub fn linked(&self, note: &WorkId) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |row| row.follows(note))
    }

    #[must_use]
    pub fn link_receipt(&self, note: &WorkId, revision: u64) -> Option<&LinkReceipt> {
        self.link_receipts
            .iter()
            .find(|row| &row.note == note && row.revision == revision)
    }

    /// Apply one owner decision to every schedule linked to the changed note.
    /// `reviewed` is the revision and text before the change. An error leaves
    /// the agenda unchanged. The caller fences the jobs of a cancelled
    /// reservation first and saves note, schedules and receipt together.
    pub fn resolve_links(
        &mut self,
        reviewed: Option<(&NoteRef, &str)>,
        changed: &NoteRef,
        choice: LinkChoice,
        now: Timestamp,
    ) -> Result<LinkReceipt, &'static str> {
        let schedules = self
            .linked(&changed.id)
            .map(|row| row.plan.id.clone())
            .collect::<Vec<_>>();
        if choice == LinkChoice::Detach
            && self
                .linked(&changed.id)
                .any(|row| reviewed.is_none_or(|(source, _)| &row.plan.source != source))
        {
            return Err("Ein verknüpfter Termin verwendet nicht die geprüfte Notizrevision.");
        }
        let bytes =
            serde_json::to_vec(&("harw.assistant.note-links/v1", changed, choice, &schedules))
                .map_err(|_| "Der Beleg der Terminentscheidung ist nicht verfügbar.")?;
        for row in &mut self.entries {
            if !row.follows(&changed.id) {
                continue;
            }
            match choice {
                LinkChoice::Cancel => {
                    row.suppress_pending();
                    row.stop(Status::SourceChanged);
                }
                // The approval covers the plan, and an active reservation
                // compares the entry revision. Both stay untouched.
                LinkChoice::Detach => {
                    row.detached = Some(Detached {
                        at: now,
                        text: reviewed
                            .filter(|_| row.plan.exact() || row.plan.thinks() || row.plan.surveys())
                            .map(|(_, text)| text.to_owned()),
                    });
                }
            }
        }
        let receipt = LinkReceipt {
            note: changed.id.clone(),
            revision: changed.revision,
            choice,
            schedules,
            receipt: ContentDigest::of(&bytes),
        };
        if self.link_receipts.len() >= MAX_LINK_RECEIPTS {
            self.link_receipts.remove(0);
        }
        self.link_receipts.push(receipt.clone());
        Ok(receipt)
    }

    /// The logical occurrence belongs to the entire instance. A second
    /// device or a changed anchor cannot replay a consumed year.
    #[must_use]
    pub fn has_anniversary(&self, year: i32) -> bool {
        self.entries.iter().any(|entry| {
            matches!(&entry.plan.action, Action::PersonaAnniversary { calendar_year, .. } if *calendar_year == year)
                && (entry.status.active() || entry.reservation.is_some() || !entry.runs.is_empty())
        })
    }

    /// Return false for the same reviewed command after an uncertain ACK.
    /// Neither the next anchor nor consumed budgets are reset by a replay.
    pub fn register(
        &mut self,
        plan: Plan,
        notes: &Notebook,
        binding: Binding,
        approval: ContentDigest,
        now: Timestamp,
        grant_expiry: Timestamp,
    ) -> Result<bool, &'static str> {
        if let Some(previous) = self.find(&plan.id) {
            return if previous.plan == plan
                && previous.binding == binding
                && previous.approval == approval
            {
                Ok(false)
            } else {
                Err("Diese Termin-ID ist bereits vergeben.")
            };
        }
        plan.validate(notes, now, grant_expiry)?;
        if let Action::PersonaAnniversary { calendar_year, .. } = &plan.action
            && self.has_anniversary(*calendar_year)
        {
            return Err("Für diesen Jahrestag besteht bereits ein Termin oder ein Ergebnis.");
        }
        if self.entries.len() >= MAX_SCHEDULES
            || self
                .entries
                .iter()
                .filter(|row| row.status.active())
                .count()
                >= MAX_ACTIVE
        {
            return Err("Die Terminobergrenze dieses Notizbuchs wurde erreicht.");
        }
        self.entries.push(Entry {
            next_due: Some(plan.first_due()),
            anchor: plan.recurrence.is_some().then_some(plan.due_at),
            plan,
            binding,
            approval,
            approved_at: now,
            revision: 1,
            status: Status::Scheduled,
            reservation: None,
            runs: Vec::new(),
            detached: None,
            requests: Vec::new(),
        });
        Ok(true)
    }

    /// Make one more run due now and park the regular date behind it. True for
    /// a new request, false for one that is already accepted. An error leaves
    /// the agenda unchanged. The run uses one approved run and always leaves
    /// the next regular one. It passes the same reservation, budgets and quiet
    /// hours as every other run.
    pub fn request_run(
        &mut self,
        id: &WorkId,
        binding: &Binding,
        notes: &Notebook,
        request: &WorkId,
        expected: u64,
        now: Timestamp,
    ) -> Result<bool, RunRefusal> {
        let row = self
            .find(id)
            .filter(|row| &row.binding == binding)
            .ok_or(RunRefusal::Refused("Termin nicht gefunden."))?;
        if let Some(known) = row.requests.iter().find(|known| &known.id == request) {
            return if expected.checked_add(1) == Some(known.revision) {
                Ok(false)
            } else {
                Err(RunRefusal::Conflict)
            };
        }
        if row.revision != expected {
            return Err(RunRefusal::Conflict);
        }
        if row.status != Status::Scheduled {
            return Err(RunRefusal::Refused(
                "Nur ein aktiver, nicht pausierter Termin kann jetzt laufen.",
            ));
        }
        if row.reservation.is_some()
            || row.run_requested()
            || self.survey(id).is_some()
            || row
                .runs
                .iter()
                .any(|run| run.inbox == Notification::Pending)
        {
            return Err(RunRefusal::Refused(
                "Ein Lauf dieses Termins ist noch offen. Zuerst abwarten.",
            ));
        }
        if now < row.approved_at || now >= row.plan.expires_at || !row.source_live(notes) {
            return Err(RunRefusal::Refused(
                "Die Terminfreigabe ist nicht mehr aktuell.",
            ));
        }
        let next_due = row
            .next_due
            .filter(|due| *due > now)
            .ok_or(RunRefusal::Refused(
                "Der reguläre Termin ist bereits fällig.",
            ))?;
        if row.runs_left() < 2 {
            return Err(RunRefusal::Refused(
                "Ein zusätzlicher Lauf zählt zur genehmigten Anzahl. Danach muss noch ein regulärer Lauf übrig sein.",
            ));
        }
        if row.requests.len() >= MAX_RUN_REQUESTS {
            return Err(RunRefusal::Refused(
                "Dieser Termin nimmt keine weiteren zusätzlichen Läufe an.",
            ));
        }
        // Never the instant of a calendar date, which are whole seconds. Both
        // runs therefore stay different occurrences.
        let at = if now.subsec_nanosecond() == 0 {
            now.checked_add(SignedDuration::from_nanos(1))
                .map_err(|_| RunRefusal::Refused("Termin ohne Zeitpunkt."))?
        } else {
            now
        };
        let revision = row
            .revision
            .checked_add(1)
            .ok_or(RunRefusal::Refused("Unzulässige Terminänderung."))?;
        let row = self
            .find_mut(id)
            .ok_or(RunRefusal::Refused("Termin nicht gefunden."))?;
        let regular = Regular {
            next_due,
            anchor: row.anchor,
        };
        row.next_due = Some(at);
        row.anchor = row.plan.recurrence.is_some().then_some(at);
        row.revision = revision;
        row.requests.push(RunRequest {
            id: request.clone(),
            revision,
            at,
            regular: Some(regular),
            run: None,
        });
        Ok(true)
    }

    /// Whether the default daily limit still admits a wake. The caller checks
    /// it before [`Self::reserve`], because an owner limit replaces it.
    #[must_use]
    pub fn wake_free(&self, now: Timestamp) -> bool {
        self.wake_reservations
            .iter()
            .filter(|at| now.duration_since(**at) < DAY)
            .count()
            < MAX_WAKES_PER_DAY
    }

    /// Reserve before any external work. A lost worker still consumes the
    /// slot. Rolling 24-hour accounting includes in-flight reservations.
    pub fn reserve(
        &mut self,
        id: &WorkId,
        binding: &Binding,
        notes: &Notebook,
        now: Timestamp,
    ) -> Result<Option<Reservation>, &'static str> {
        let row = self.find(id).ok_or("Termin nicht gefunden.")?;
        if &row.binding != binding || now >= row.plan.expires_at || !row.source_live(notes) {
            return Err("Die Terminfreigabe ist nicht mehr aktuell.");
        }
        if !row.due(now) || now < row.approved_at {
            return Ok(None);
        }
        if let Some(reservation) = row.reservation {
            return Ok((now >= reservation.reserved_at).then_some(reservation));
        }
        let reservation = Reservation {
            due_at: row.next_due.ok_or("Termin ohne Zeitpunkt.")?,
            reserved_at: now,
            revision: row.revision,
        };
        let thinks = row.plan.thinks();
        if row.plan.surveys() {
            return Err("Eine Themenrecherche reserviert jeden Schritt einzeln.");
        }
        if row.plan.research() {
            if self.entries.iter().any(|other| {
                (other.plan.research() || other.plan.surveys())
                    && other.reservation.is_some_and(|active| {
                        now.duration_since(active.reserved_at) < SignedDuration::from_secs(60)
                    })
            }) {
                return Ok(None);
            }
            self.web_reservations
                .retain(|at| now.duration_since(*at) < SignedDuration::from_secs(86400));
            if self.web_reservations.len() >= MAX_WEB_PER_DAY {
                return Ok(None);
            }
            self.web_reservations.push(now);
        }
        if thinks {
            self.wake_reservations
                .retain(|at| now.duration_since(*at) < DAY);
            self.wake_reservations.push(now);
        }
        self.find_mut(id)
            .ok_or("Termin nicht gefunden.")?
            .reservation = Some(reservation);
        Ok(Some(reservation))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod link_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_knowledge::workbench::assistant::{
        AssistantScope, NoteChange, NoteContent,
        link::{Standing, Target},
    };

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_secs(seconds)
    }

    fn binding() -> Binding {
        Binding {
            device: DeviceId::from_str("owner"),
            enrollment: 1,
            grant_revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"grant"),
        }
    }

    fn content(text: &str) -> NoteContent {
        NoteContent {
            title: None,
            text: text.into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        }
    }

    struct Fixture {
        notes: Notebook,
        agenda: Agenda,
        note: WorkId,
        id: WorkId,
        reviewed: NoteRef,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
            let mut notes = Notebook::new(scope);
            let note = WorkId::from_str("trip");
            let reviewed = notes
                .apply(
                    &note,
                    0,
                    NoteChange::Create {
                        author: Author::Owner,
                        content: content("Buy the ticket"),
                    },
                    at(0),
                )
                .map_err(ctx("note"))?
                .note;
            let id = WorkId::from_str("one");
            let plan = Plan {
                id: id.clone(),
                source: reviewed.clone(),
                action: Action::Reminder,
                due_at: at(10),
                timezone: "UTC".into(),
                expires_at: at(86400),
                recurrence: None,
                quiet_hours: None,
            };
            let mut agenda = Agenda::default();
            agenda
                .register(
                    plan,
                    &notes,
                    binding(),
                    ContentDigest::of(b"owner confirm"),
                    at(0),
                    at(86400),
                )
                .map_err(ctx("register"))?;
            Ok(Self {
                notes,
                agenda,
                note,
                id,
                reviewed,
            })
        }

        fn change(&mut self, expected: u64, change: NoteChange) -> TestResult<NoteRef> {
            Ok(self
                .notes
                .apply(&self.note, expected, change, at(1))
                .map_err(ctx("change"))?
                .note)
        }

        fn entry(&self) -> TestResult<&Entry> {
            self.agenda
                .find(&self.id)
                .ok_or(TestError::Missing("entry"))
        }
    }

    #[test]
    fn cancel_ends_the_schedule_and_leaves_one_receipt() -> TestResult {
        let mut row = Fixture::new()?;
        let changed = row.change(1, NoteChange::Delete)?;
        let receipt = row
            .agenda
            .resolve_links(None, &changed, LinkChoice::Cancel, at(1))
            .map_err(ctx("cancel"))?;
        assert_eq!(receipt.schedules, [row.id.clone()]);
        assert_eq!(row.agenda.link_receipt(&row.note, 2), Some(&receipt));
        assert_eq!(row.entry()?.status, Status::SourceChanged);
        assert_eq!(row.entry()?.wake(), None);
        assert_eq!(row.agenda.linked(&row.note).count(), 0);
        Ok(())
    }

    #[test]
    fn a_detached_reminder_survives_edit_and_deletion_until_its_last_notice() -> TestResult {
        let mut row = Fixture::new()?;
        let changed = row.change(
            1,
            NoteChange::Replace {
                content: content("Something else"),
            },
        )?;
        let before = row.entry()?.clone();
        let reviewed = row.reviewed.clone();
        row.agenda
            .resolve_links(
                Some((&reviewed, "Buy the ticket")),
                &changed,
                LinkChoice::Detach,
                at(1),
            )
            .map_err(ctx("detach"))?;
        let kept = row.entry()?;
        assert_eq!(kept.plan, before.plan);
        assert_eq!(kept.approval, before.approval);
        assert_eq!(kept.revision, before.revision);
        assert_eq!(row.agenda.linked(&row.note).count(), 0);
        row.change(2, NoteChange::Delete)?;
        assert_eq!(row.entry()?.source_text(&row.notes), Some("Buy the ticket"));
        let reservation = row
            .agenda
            .reserve(&row.id, &binding(), &row.notes, at(10))
            .map_err(ctx("reserve"))?
            .ok_or(TestError::Missing("reservation"))?;
        let entry = row
            .agenda
            .find_mut(&row.id)
            .ok_or(TestError::Missing("entry"))?;
        entry
            .finish(
                reservation,
                WorkId::from_str("work"),
                at(11),
                Observation::Reminder,
                at(11),
            )
            .map_err(ctx("finish"))?;
        // The finished run still owes its notice.
        assert_eq!(entry.status, Status::Finished);
        assert_eq!(entry.source_text(&row.notes), Some("Buy the ticket"));
        for run in &mut entry.runs {
            run.inbox = Notification::Published;
        }
        entry.release_source();
        assert_eq!(entry.source_text(&row.notes), None);
        assert!(entry.detached.is_some());
        Ok(())
    }

    /// A linked fact that the lookup reports as removed for good.
    fn forget(row: &mut Fixture, basis: bool) -> TestResult<NoteRef> {
        let linked = row.change(
            1,
            NoteChange::Link {
                target: Target::Memory {
                    space: "home".into(),
                    fact: "train".into(),
                },
                basis,
                revision: 1,
                pin: None,
            },
        )?;
        assert!(row.notes.settle_links(|_| Standing::Gone));
        Ok(linked)
    }

    fn again(row: &Fixture, source: NoteRef) -> TestResult<Plan> {
        Ok(Plan {
            id: WorkId::from_str("two"),
            source,
            ..row.entry()?.plan.clone()
        })
    }

    #[test]
    fn a_forgotten_basis_stops_a_plain_schedule_and_a_new_one() -> TestResult {
        let mut row = Fixture::new()?;
        row.agenda = Agenda::default();
        let linked = row.change(
            1,
            NoteChange::Link {
                target: Target::Memory {
                    space: "home".into(),
                    fact: "train".into(),
                },
                basis: true,
                revision: 1,
                pin: None,
            },
        )?;
        let plan = Plan {
            id: row.id.clone(),
            source: linked,
            action: Action::Reminder,
            due_at: at(10),
            timezone: "UTC".into(),
            expires_at: at(86400),
            recurrence: None,
            quiet_hours: None,
        };
        let register = |agenda: &mut Agenda, notes: &Notebook, plan: Plan| {
            let approval = ContentDigest::of(b"owner confirm");
            agenda.register(plan, notes, binding(), approval, at(1), at(86400))
        };
        register(&mut row.agenda, &row.notes, plan.clone()).map_err(ctx("register"))?;
        assert!(row.entry()?.source_live(&row.notes));
        assert!(!row.entry()?.source_forgotten(&row.notes));
        // A changed source is only shown and stops nothing.
        assert!(row.notes.settle_links(|_| Standing::Live(2)));
        assert!(row.entry()?.source_live(&row.notes));
        assert!(row.notes.settle_links(|_| Standing::Gone));
        assert!(!row.entry()?.source_live(&row.notes));
        assert!(row.entry()?.source_forgotten(&row.notes));
        assert_eq!(row.entry()?.source_text(&row.notes), None);
        assert!(
            row.agenda
                .reserve(&row.id, &binding(), &row.notes, at(10))
                .is_err()
        );
        let mut other = plan;
        other.id = WorkId::from_str("two");
        assert!(register(&mut row.agenda, &row.notes, other.clone()).is_err());
        // Without the lost basis new schedules are possible again.
        other.source = row.change(2, NoteChange::Unlink { index: 0 })?;
        assert!(register(&mut row.agenda, &row.notes, other).is_ok());
        assert!(!row.entry()?.source_live(&row.notes));
        assert!(!row.entry()?.source_forgotten(&row.notes));
        Ok(())
    }

    #[test]
    fn a_forgotten_basis_also_stops_a_detached_schedule() -> TestResult {
        for basis in [true, false] {
            let mut row = Fixture::new()?;
            let linked = forget(&mut row, basis)?;
            let reviewed = row.reviewed.clone();
            row.agenda
                .resolve_links(
                    Some((&reviewed, "Buy the ticket")),
                    &linked,
                    LinkChoice::Detach,
                    at(1),
                )
                .map_err(ctx("detach"))?;
            assert_eq!(row.entry()?.source_live(&row.notes), !basis);
            assert_eq!(row.entry()?.source_forgotten(&row.notes), basis);
            assert_eq!(row.entry()?.source_text(&row.notes).is_some(), !basis);
            let plan = again(&row, linked)?;
            assert_eq!(plan.validate(&row.notes, at(1), at(86400)).is_ok(), !basis);
            // A deletion of the note itself was decided with the detachment.
            row.change(2, NoteChange::Delete)?;
            assert!(row.entry()?.source_live(&row.notes));
        }
        Ok(())
    }

    #[test]
    fn an_edited_note_is_not_reported_as_a_forgotten_source() -> TestResult {
        let mut row = Fixture::new()?;
        let linked = forget(&mut row, true)?;
        row.agenda
            .resolve_links(None, &linked, LinkChoice::Cancel, at(1))
            .map_err(ctx("cancel"))?;
        assert_eq!(row.entry()?.status, Status::SourceChanged);
        // The schedule used the revision before the link.
        assert!(!row.entry()?.source_forgotten(&row.notes));
        Ok(())
    }

    #[test]
    fn a_wrong_reviewed_revision_detaches_nothing() -> TestResult {
        let mut row = Fixture::new()?;
        let changed = row.change(1, NoteChange::Pin { pinned: true })?;
        let before = row.entry()?.clone();
        for reviewed in [None, Some((&changed, "Buy the ticket"))] {
            assert!(
                row.agenda
                    .resolve_links(reviewed, &changed, LinkChoice::Detach, at(1))
                    .is_err()
            );
        }
        assert_eq!(row.entry()?, &before);
        assert_eq!(row.agenda.link_receipt(&row.note, 2), None);
        Ok(())
    }

    #[test]
    fn an_agenda_without_the_new_fields_keeps_its_exact_bytes() -> TestResult {
        let row = Fixture::new()?;
        let stored = serde_json::to_string(&row.agenda).map_err(ctx("write"))?;
        assert!(!stored.contains("detached") && !stored.contains("link_receipts"));
        let loaded: Agenda = serde_json::from_str(&stored).map_err(ctx("read"))?;
        assert_eq!(
            serde_json::to_string(&loaded).map_err(ctx("write"))?,
            stored
        );
        Ok(())
    }

    #[test]
    fn link_receipts_are_bounded_and_drop_the_oldest() -> TestResult {
        let mut row = Fixture::new()?;
        for revision in 1..=MAX_LINK_RECEIPTS as u64 + 1 {
            let changed = NoteRef {
                id: WorkId::from_str("other"),
                revision,
                receipt: ContentDigest::of(b"other"),
            };
            row.agenda
                .resolve_links(None, &changed, LinkChoice::Cancel, at(1))
                .map_err(ctx("receipt"))?;
        }
        let other = WorkId::from_str("other");
        assert_eq!(row.agenda.link_receipts.len(), MAX_LINK_RECEIPTS);
        assert!(row.agenda.link_receipt(&other, 1).is_none());
        assert!(row.agenda.link_receipt(&other, 2).is_some());
        assert_eq!(row.entry()?.status, Status::Scheduled);
        Ok(())
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_knowledge::workbench::{
        assistant::{AssistantScope, NoteChange, NoteContent},
        topic::{TopicChange, TopicContent},
    };

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_secs(seconds)
    }

    fn binding() -> Binding {
        Binding {
            device: DeviceId::from_str("owner"),
            enrollment: 1,
            grant_revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"grant"),
        }
    }

    fn reflect(about: Question, memories: Vec<MemoryPick>) -> Action {
        Action::Reflect {
            about,
            memories,
            processor: ContentDigest::of(b"route"),
        }
    }

    fn briefing() -> Action {
        Action::Briefing {
            processor: ContentDigest::of(b"route"),
        }
    }

    fn picks(count: usize) -> Vec<MemoryPick> {
        (0..count)
            .map(|index| MemoryPick {
                space: "home".into(),
                fact: format!("fact-{index}"),
            })
            .collect()
    }

    fn daily(runs: u16, jitter_seconds: u32) -> Recurrence {
        Recurrence {
            rule: RecurrenceRule::Daily {},
            wall_time: jiff::civil::time(1, 0, 0, 0),
            timezone: "UTC".into(),
            end: RecurrenceEnd::Count { runs },
            jitter_seconds,
        }
    }

    fn wake(until: i64, message: Option<&str>) -> Observation {
        Observation::Wake(Wake {
            until: at(until),
            message: message.map(str::to_owned),
            checkpoint: Some(Checkpoint {
                revision: 1,
                progress: "Compared two offers".into(),
                open: Vec::new(),
                next_step: None,
            }),
            sources: Vec::new(),
            tokens: None,
        })
    }

    struct Fixture {
        notes: Notebook,
        source: NoteRef,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
            let mut notes = Notebook::new(scope);
            let source = notes
                .apply(
                    &WorkId::from_str("question"),
                    0,
                    NoteChange::Create {
                        author: Author::Owner,
                        content: NoteContent {
                            title: None,
                            text: "Which offer fits?".into(),
                            tags: Vec::new(),
                            checklist: Vec::new(),
                        },
                    },
                    at(0),
                )
                .map_err(ctx("note"))?
                .note;
            Ok(Self { notes, source })
        }

        fn plan(&self, action: Action, recurrence: Option<Recurrence>) -> Plan {
            Plan {
                id: WorkId::from_str("think"),
                source: self.source.clone(),
                action,
                due_at: at(3600),
                timezone: "UTC".into(),
                expires_at: at(80 * 86400),
                recurrence,
                quiet_hours: None,
            }
        }

        fn check(&self, action: Action, recurrence: Option<Recurrence>) -> bool {
            self.plan(action, recurrence)
                .validate(&self.notes, at(1), at(100 * 86400))
                .is_ok()
        }

        fn topic(&mut self, expected: u64, change: TopicChange) -> TestResult {
            let id = WorkId::from_str("offers");
            if self
                .notes
                .change_topic(&id, expected, change, at(1))
                .is_err()
            {
                return Err(TestError::Missing("topic change"));
            }
            Ok(())
        }

        fn agenda(&self, action: Action, runs: u16) -> TestResult<Agenda> {
            let mut agenda = Agenda::default();
            agenda
                .register(
                    self.plan(action, Some(daily(runs, 0))),
                    &self.notes,
                    binding(),
                    ContentDigest::of(b"owner confirm"),
                    at(1),
                    at(100 * 86400),
                )
                .map_err(ctx("register"))?;
            Ok(agenda)
        }

        /// Reserve and record the occurrence of one day.
        fn run(&self, agenda: &mut Agenda, day: i64, observation: Observation) -> TestResult {
            let id = WorkId::from_str("think");
            let now = at(day * 86400 + 3600);
            let reservation = agenda
                .reserve(&id, &binding(), &self.notes, now)
                .map_err(ctx("reserve"))?
                .ok_or(TestError::Missing("reservation"))?;
            agenda
                .find_mut(&id)
                .ok_or(TestError::Missing("entry"))?
                .finish(
                    reservation,
                    WorkId::from_str(&format!("work-{day}")),
                    now,
                    observation,
                    now,
                )
                .map_err(ctx("finish"))?;
            Ok(())
        }
    }

    fn entry(agenda: &mut Agenda) -> TestResult<&mut Entry> {
        agenda
            .find_mut(&WorkId::from_str("think"))
            .ok_or(TestError::Missing("entry"))
    }

    #[test]
    fn an_agenda_without_wakes_keeps_its_exact_bytes() -> TestResult {
        let stored = r#"{"entries":[],"web_reservations":[]}"#;
        let loaded: Agenda = serde_json::from_str(stored).map_err(ctx("read"))?;
        assert_eq!(
            serde_json::to_string(&loaded).map_err(ctx("write"))?,
            stored
        );
        Ok(())
    }

    #[test]
    fn a_wake_plan_and_its_result_survive_storage() -> TestResult {
        let row = Fixture::new()?;
        let mut agenda = row.agenda(reflect(Question::Note {}, picks(1)), 3)?;
        row.run(&mut agenda, 0, wake(3600, Some("Two offers are left")))?;
        let stored = serde_json::to_string(&agenda).map_err(ctx("write"))?;
        // An unknown token count is left out and never written as zero.
        assert!(!stored.contains("tokens"));
        let mut loaded: Agenda = serde_json::from_str(&stored).map_err(ctx("read"))?;
        assert_eq!(entry(&mut loaded)?, entry(&mut agenda)?);
        assert!(serde_json::from_str::<Question>(r#"{"on":"note","tool":"web"}"#).is_err());
        Ok(())
    }

    #[test]
    fn plans_stay_within_their_bounds() -> TestResult {
        let mut row = Fixture::new()?;
        for action in [briefing(), reflect(Question::Note {}, picks(8))] {
            assert!(row.check(action.clone(), None));
            assert!(row.check(action.clone(), Some(daily(64, 0))));
            assert!(!row.check(action.clone(), Some(daily(65, 0))));
            assert!(!row.check(action.clone(), Some(daily(1, 0))));
            assert!(!row.check(action, Some(daily(3, 60))));
        }
        assert!(!row.check(reflect(Question::Note {}, picks(9)), None));
        let twice = [picks(1), picks(1)].concat();
        assert!(!row.check(reflect(Question::Note {}, twice), None));

        let topic = || Question::Topic {
            id: WorkId::from_str("offers"),
        };
        assert!(!row.check(reflect(topic(), Vec::new()), None));
        row.topic(
            0,
            TopicChange::Save {
                content: TopicContent {
                    title: "Offers".into(),
                    objective: "Find the best one".into(),
                    questions: Vec::new(),
                    hypotheses: Vec::new(),
                    baseline: None,
                    gaps: Vec::new(),
                    next_review_at: None,
                    stopping: Vec::new(),
                },
            },
        )?;
        assert!(row.check(reflect(topic(), Vec::new()), None));
        row.topic(
            1,
            TopicChange::SetState {
                state: TopicState::Closed,
            },
        )?;
        assert!(!row.check(reflect(topic(), Vec::new()), None));

        let goal = |created| Question::Goal {
            watch: WorkId::from_str("goal"),
            created,
        };
        assert!(row.check(reflect(goal(1), Vec::new()), None));
        assert!(!row.check(reflect(goal(0), Vec::new()), None));
        Ok(())
    }

    #[test]
    fn the_default_limit_covers_a_rolling_day() -> TestResult {
        let row = Fixture::new()?;
        let mut agenda = row.agenda(briefing(), 3)?;
        for hour in 0..4 {
            assert!(agenda.wake_free(at(hour * 3600)));
            agenda.wake_reservations.push(at(hour * 3600));
        }
        assert!(!agenda.wake_free(at(4 * 3600)));
        assert!(agenda.wake_free(at(86400)));
        // A reservation is recorded together with the entry.
        agenda.wake_reservations.clear();
        row.run(&mut agenda, 0, wake(3600, None))?;
        assert_eq!(agenda.wake_reservations, [at(3600)]);
        Ok(())
    }

    #[test]
    fn only_a_refusal_pauses_and_a_failure_covers_no_period() -> TestResult {
        let row = Fixture::new()?;
        let mut agenda = row.agenda(briefing(), 5)?;
        assert_eq!(entry(&mut agenda)?.wake_since(), at(1));
        row.run(&mut agenda, 0, wake(3600, None))?;
        assert_eq!(entry(&mut agenda)?.runs[0].inbox, Notification::None);
        assert_eq!(entry(&mut agenda)?.wake_since(), at(3600));
        for (day, gap) in [(1, Gap::Interrupted), (2, Gap::Untrusted)] {
            row.run(&mut agenda, day, Observation::Unavailable(gap))?;
            assert_eq!(entry(&mut agenda)?.status, Status::Scheduled);
            assert_eq!(entry(&mut agenda)?.wake_since(), at(3600));
        }
        row.run(&mut agenda, 3, wake(3 * 86400, Some("One change")))?;
        assert_eq!(entry(&mut agenda)?.wake_since(), at(3 * 86400));
        entry(&mut agenda)?.suppress_pending();
        assert_eq!(entry(&mut agenda)?.wake_since(), at(3600));
        Ok(())
    }

    #[test]
    fn a_refused_wake_waits_for_the_owner() -> TestResult {
        let row = Fixture::new()?;
        let mut agenda = row.agenda(briefing(), 5)?;
        row.run(&mut agenda, 0, Observation::Unavailable(Gap::Refused))?;
        assert_eq!(entry(&mut agenda)?.status, Status::Paused);
        Ok(())
    }

    #[test]
    fn a_wake_cannot_claim_a_period_after_its_end() -> TestResult {
        let row = Fixture::new()?;
        let mut agenda = row.agenda(briefing(), 5)?;
        assert!(row.run(&mut agenda, 0, wake(3601, None)).is_err());
        Ok(())
    }

    #[test]
    fn a_detached_wake_keeps_its_question_and_a_revoked_one_forgets_its_text() -> TestResult {
        let mut row = Fixture::new()?;
        let mut agenda = row.agenda(reflect(Question::Note {}, Vec::new()), 5)?;
        row.run(&mut agenda, 0, wake(3600, Some("Two offers are left")))?;
        let changed = row
            .notes
            .apply(
                &WorkId::from_str("question"),
                1,
                NoteChange::Delete,
                at(3700),
            )
            .map_err(ctx("delete"))?
            .note;
        agenda
            .resolve_links(
                Some((&row.source, "Which offer fits?")),
                &changed,
                LinkChoice::Detach,
                at(3700),
            )
            .map_err(ctx("detach"))?;
        assert_eq!(
            entry(&mut agenda)?.source_text(&row.notes),
            Some("Which offer fits?")
        );
        for status in [Status::SourceChanged, Status::Revoked] {
            let mut stopped = entry(&mut agenda)?.clone();
            stopped.stop(status);
            let kept = stopped.last_wake().ok_or(TestError::Missing("wake"))?;
            assert_eq!((&kept.message, &kept.checkpoint), (&None, &None));
            assert_eq!(kept.until, at(3600));
        }
        Ok(())
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_knowledge::workbench::assistant::{AssistantScope, NoteChange, NoteContent};

    const HOUR: i64 = 3600;
    const END: i64 = 10 * 86_400;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_secs(seconds)
    }

    fn id() -> WorkId {
        WorkId::from_str("one")
    }

    fn binding() -> Binding {
        Binding {
            device: DeviceId::from_str("owner"),
            enrollment: 1,
            grant_revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"grant"),
        }
    }

    const fn count(runs: u16) -> Option<RecurrenceEnd> {
        Some(RecurrenceEnd::Count { runs })
    }

    /// Three days, from January 1 to January 3.
    fn until() -> Option<RecurrenceEnd> {
        Some(RecurrenceEnd::Until {
            date: jiff::civil::date(1970, 1, 3),
        })
    }

    struct Fixture {
        notes: Notebook,
        agenda: Agenda,
    }

    impl Fixture {
        /// First due after six hours, daily up to `end` if there is one.
        fn new(action: Action, end: Option<RecurrenceEnd>) -> TestResult<Self> {
            let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
            let mut notes = Notebook::new(scope);
            let source = notes
                .apply(
                    &WorkId::from_str("trip"),
                    0,
                    NoteChange::Create {
                        author: Author::Owner,
                        content: NoteContent {
                            title: None,
                            text: "Buy the ticket".into(),
                            tags: Vec::new(),
                            checklist: Vec::new(),
                        },
                    },
                    at(0),
                )
                .map_err(ctx("note"))?
                .note;
            let recurrence = end.map(|end| Recurrence {
                rule: RecurrenceRule::Daily {},
                wall_time: jiff::civil::time(6, 0, 0, 0),
                timezone: "UTC".into(),
                end,
                jitter_seconds: 0,
            });
            let plan = Plan {
                id: id(),
                source,
                action,
                due_at: at(6 * HOUR),
                timezone: "UTC".into(),
                expires_at: at(END),
                recurrence,
                quiet_hours: None,
            };
            let mut agenda = Agenda::default();
            agenda
                .register(
                    plan,
                    &notes,
                    binding(),
                    ContentDigest::of(b"owner confirm"),
                    at(0),
                    at(END),
                )
                .map_err(ctx("register"))?;
            Ok(Self { notes, agenda })
        }

        fn request(&mut self, name: &str, expected: u64, seconds: i64) -> Result<bool, RunRefusal> {
            self.agenda.request_run(
                &id(),
                &binding(),
                &self.notes,
                &WorkId::from_str(name),
                expected,
                at(seconds),
            )
        }

        fn refused(&mut self, name: &str, expected: u64, seconds: i64) -> bool {
            matches!(
                self.request(name, expected, seconds),
                Err(RunRefusal::Refused(_))
            )
        }

        fn run(&mut self, work: &str, seconds: i64, observation: Observation) -> TestResult {
            let now = at(seconds);
            let reservation = self
                .agenda
                .reserve(&id(), &binding(), &self.notes, now)
                .map_err(ctx("reserve"))?
                .ok_or(TestError::Missing("reservation"))?;
            let entry = self
                .agenda
                .find_mut(&id())
                .ok_or(TestError::Missing("entry"))?;
            entry
                .finish(reservation, WorkId::from_str(work), now, observation, now)
                .map_err(ctx("finish"))?;
            for run in &mut entry.runs {
                run.inbox = Notification::None;
            }
            Ok(())
        }

        fn entry(&self) -> TestResult<&Entry> {
            self.agenda.find(&id()).ok_or(TestError::Missing("entry"))
        }
    }

    #[test]
    fn a_requested_run_leaves_the_calendar_and_its_id_starts_nothing_twice() -> TestResult {
        let mut row = Fixture::new(Action::Reminder, count(3))?;
        assert_eq!(row.request("first", 1, HOUR), Ok(true));
        let entry = row.entry()?;
        assert_eq!(
            (entry.revision, entry.regular_due()),
            (2, Some(at(6 * HOUR)))
        );
        assert!(entry.run_requested() && entry.due(at(HOUR + 1)));
        assert_eq!(entry.anchor, entry.next_due);
        let requested = entry.next_due;
        assert_eq!(row.request("first", 1, HOUR), Ok(false));
        assert_eq!(row.request("first", 2, HOUR), Err(RunRefusal::Conflict));
        assert_eq!(row.request("second", 1, HOUR), Err(RunRefusal::Conflict));
        assert!(row.refused("second", 2, HOUR));
        row.run("run", HOUR + 1, Observation::Reminder)?;
        let entry = row.entry()?;
        assert_eq!(entry.next_due, Some(at(6 * HOUR)));
        assert_eq!(entry.anchor, Some(at(6 * HOUR)));
        assert_eq!(
            entry.runs[0]
                .occurrence
                .map(|row| (Some(row.anchor), row.skipped)),
            Some((requested, 0))
        );
        assert_eq!(entry.requests[0].run, Some(WorkId::from_str("run")));
        assert!(!entry.run_requested());
        assert_eq!(row.request("first", 1, 2 * HOUR), Ok(false));
        row.run("regular", 6 * HOUR, Observation::Reminder)?;
        let entry = row.entry()?;
        assert_eq!(entry.next_due, Some(at(30 * HOUR)));
        // The last approved run stays for its regular date.
        let revision = entry.revision;
        assert!(row.refused("second", revision, 7 * HOUR));
        Ok(())
    }

    #[test]
    fn a_requested_check_moves_no_interval() -> TestResult {
        let research = Action::Research {
            url: "https://docs.rs/example/".into(),
            term: "version".into(),
            source_turn: None,
            interval_seconds: 3600,
            max_runs: 4,
            notify_changes: false,
        };
        let mut row = Fixture::new(research, None)?;
        assert_eq!(row.request("first", 1, HOUR), Ok(true));
        row.run("run", HOUR + 1, Observation::Unavailable(Gap::Timeout))?;
        let entry = row.entry()?;
        assert_eq!((entry.next_due, entry.anchor), (Some(at(6 * HOUR)), None));
        assert_eq!(entry.status, Status::Scheduled);
        row.run("regular", 6 * HOUR, Observation::Unavailable(Gap::Timeout))?;
        assert_eq!(row.entry()?.next_due, Some(at(7 * HOUR)));
        Ok(())
    }

    #[test]
    fn a_rule_with_a_last_date_ends_one_run_earlier() -> TestResult {
        let research = Action::Research {
            url: "https://docs.rs/example/".into(),
            term: "version".into(),
            source_turn: None,
            interval_seconds: 0,
            max_runs: 3,
            notify_changes: false,
        };
        for action in [Action::Reminder, research] {
            let seen = || match action {
                Action::Reminder => Observation::Reminder,
                _ => Observation::Unavailable(Gap::Timeout),
            };
            let mut row = Fixture::new(action.clone(), until())?;
            assert_eq!(row.entry()?.runs_left(), 3);
            assert_eq!(row.request("first", 1, HOUR), Ok(true));
            row.run("run", HOUR + 1, seen())?;
            row.run("regular", 6 * HOUR, seen())?;
            let entry = row.entry()?;
            assert_eq!(entry.next_due, Some(at(30 * HOUR)));
            assert_eq!(entry.runs_left(), 1);
            row.run("last", 30 * HOUR, seen())?;
            let entry = row.entry()?;
            assert_eq!(entry.runs.len(), 3);
            assert_eq!(entry.status, Status::Finished);
            assert_eq!((entry.next_due, entry.anchor), (None, None));
        }
        Ok(())
    }

    #[test]
    fn new_dates_of_a_reminder_count_their_own_runs() -> TestResult {
        let mut row = Fixture::new(Action::Reminder, until())?;
        row.run("before", 6 * HOUR, Observation::Reminder)?;
        // An edit on a device stores the first new date with a new approval.
        let entry = row
            .agenda
            .find_mut(&id())
            .ok_or(TestError::Missing("entry"))?;
        entry.plan.due_at = at(30 * HOUR);
        entry.approved_at = at(7 * HOUR);
        assert_eq!(entry.runs_left(), 2);
        assert_eq!(row.request("first", 2, 8 * HOUR), Ok(true));
        row.run("run", 8 * HOUR + 1, Observation::Reminder)?;
        assert_eq!(row.entry()?.next_due, Some(at(30 * HOUR)));
        row.run("last", 30 * HOUR, Observation::Reminder)?;
        let entry = row.entry()?;
        assert_eq!((entry.status, entry.runs.len()), (Status::Finished, 3));
        Ok(())
    }

    #[test]
    fn a_pause_withdraws_the_run_but_never_frees_its_id() -> TestResult {
        let mut row = Fixture::new(Action::Reminder, count(3))?;
        assert_eq!(row.request("first", 1, HOUR), Ok(true));
        row.agenda
            .find_mut(&id())
            .ok_or(TestError::Missing("entry"))?
            .control(2, Control::Pause, at(HOUR + 1))
            .map_err(ctx("pause"))?;
        let entry = row.entry()?;
        assert_eq!(entry.next_due, Some(at(6 * HOUR)));
        assert_eq!(entry.anchor, Some(at(6 * HOUR)));
        assert!(!entry.run_requested() && entry.requests[0].run.is_none());
        assert_eq!(row.request("first", 1, 2 * HOUR), Ok(false));
        assert!(row.refused("second", 3, 2 * HOUR));
        assert_eq!(row.entry()?.status, Status::Paused);
        Ok(())
    }

    #[test]
    fn a_single_an_overdue_and_a_running_schedule_refuse_it() -> TestResult {
        let mut single = Fixture::new(Action::Reminder, None)?;
        assert!(single.refused("first", 1, HOUR));
        let mut row = Fixture::new(Action::Reminder, count(3))?;
        assert!(row.refused("first", 1, 6 * HOUR));
        row.agenda
            .reserve(&id(), &binding(), &row.notes, at(6 * HOUR))
            .map_err(ctx("reserve"))?
            .ok_or(TestError::Missing("reservation"))?;
        assert!(row.refused("first", 1, 6 * HOUR));
        assert!(row.entry()?.requests.is_empty());
        Ok(())
    }

    #[test]
    fn an_entry_without_requests_keeps_its_stored_form() -> TestResult {
        let mut row = Fixture::new(Action::Reminder, count(3))?;
        let plain = serde_json::to_string(row.entry()?).map_err(ctx("json"))?;
        assert!(!plain.contains("requests"));
        let loaded: Entry = serde_json::from_str(&plain).map_err(ctx("old entry"))?;
        assert_eq!(&loaded, row.entry()?);
        assert_eq!(row.request("first", 1, HOUR), Ok(true));
        let stored = serde_json::to_string(row.entry()?).map_err(ctx("json"))?;
        let loaded: Entry = serde_json::from_str(&stored).map_err(ctx("entry"))?;
        assert_eq!(&loaded, row.entry()?);
        Ok(())
    }
}
