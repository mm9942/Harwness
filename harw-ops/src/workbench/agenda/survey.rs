//! Durable progress of a topic research over several sources.
//!
//! A run is a chain of reservations of one calendar date, one for each web
//! request or model call. The progress is bound to the schedule and its
//! approval. A schedule that waits for a decision about a website holds no
//! reservation.

use harw_knowledge::workbench::assistant::Notebook;
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    Agenda, Binding, DAY, Entry, MAX_WAKES_PER_DAY, MAX_WEB_PER_DAY, Observation, Reservation, Run,
    evidence::{
        Gap, MAX_FETCHES, MAX_HIT_BYTES, MAX_QUERIES, MAX_RUN_GAPS, Measurement, ResearchAnswer,
        ResearchGap, ResearchQuery, ResearchRun, valid_passages,
    },
};

/// Search results kept for one run.
pub const MAX_CANDIDATES: usize = 16;
/// Websites that one run may ask about.
pub const MAX_ASKED: usize = 4;
/// A question about a website ends after this time.
const PARK_LIMIT: SignedDuration = SignedDuration::from_hours(7 * 24);
/// Time to end a waiting run before its next date or the end of its approval.
const PARK_LEAD: SignedDuration = SignedDuration::from_hours(1);
/// Remembered answers about websites. The oldest one is dropped first.
const MAX_DECISIONS: usize = 128;
/// A web request that is still running holds back the next one this long.
const WEB_SPACING: SignedDuration = SignedDuration::from_secs(60);

/// The one external step of a reservation. A restart records its result for
/// exactly this step, whatever the policy says by then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Plan,
    /// Number of the query.
    Search(u8),
    /// Number of the candidate.
    Fetch(u8),
    Findings,
}

impl StepKind {
    /// Whether this is a model call and no web request.
    #[must_use]
    pub fn model(self) -> bool {
        matches!(self, Self::Plan | Self::Findings)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
    Open,
    /// Requested once, with or without a result.
    Used,
    /// Never contacted.
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchCandidate {
    pub url: String,
    pub query: u8,
    pub state: CandidateState,
}

/// One page of the running research. The passages end with the run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadSource {
    pub term: String,
    pub measurement: Measurement,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passages: Vec<String>,
}

/// An open question to the owner about websites.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parked {
    pub hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decided: Vec<String>,
    /// Exact inbox text and key, so a retry repeats the same notice.
    pub message: String,
    pub notice: WorkId,
    pub asked: bool,
    pub created_at: Timestamp,
    pub until: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchProgress {
    pub schedule: WorkId,
    pub approval: ContentDigest,
    pub due_at: Timestamp,
    pub started_at: Timestamp,
    pub last_step_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_work: Option<WorkId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reserved_at: Option<Timestamp>,
    /// Finished steps.
    pub steps: u8,
    /// Present exactly while a step is reserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<StepKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<ResearchQuery>,
    /// Queries that were sent.
    pub searched: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<ResearchCandidate>,
    /// Pages that were requested, also without a result.
    pub fetches: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ReadSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ResearchGap>,
    pub model_calls: u8,
    /// Tokens of all model calls. None is unknown, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// The plan failed or a released memory was withdrawn, so there is no run
    /// to report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Gap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<ResearchAnswer>,
    /// No further web request in this run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_closed: bool,
    /// No further model call in this run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_closed: bool,
    /// The next step already waited for the budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waited: bool,
    /// Websites that this run asked about.
    pub asked: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<Parked>,
}

impl ResearchProgress {
    #[must_use]
    pub fn new(
        schedule: WorkId,
        approval: ContentDigest,
        due_at: Timestamp,
        now: Timestamp,
    ) -> Self {
        Self {
            schedule,
            approval,
            due_at,
            started_at: now,
            last_step_at: now,
            last_work: None,
            last_reserved_at: None,
            steps: 0,
            running: None,
            queries: Vec::new(),
            searched: 0,
            candidates: Vec::new(),
            fetches: 0,
            sources: Vec::new(),
            gaps: Vec::new(),
            model_calls: 0,
            tokens: Some(0),
            failed: None,
            answer: None,
            web_closed: false,
            model_closed: false,
            waited: false,
            asked: 0,
            parked: None,
        }
    }

    /// Keep one gap for each reason and subject.
    pub fn miss(&mut self, gap: Gap, subject: Option<&str>) {
        let row = ResearchGap {
            gap,
            subject: subject.map(str::to_owned),
        };
        if self.gaps.len() < MAX_RUN_GAPS && !self.gaps.contains(&row) {
            self.gaps.push(row);
        }
    }

    fn valid(&self) -> bool {
        self.queries.len() <= MAX_QUERIES
            && self.queries.iter().all(ResearchQuery::valid)
            && usize::from(self.searched) <= self.queries.len()
            && self.candidates.len() <= MAX_CANDIDATES
            && self
                .candidates
                .iter()
                .all(|row| row.url.len() <= MAX_HIT_BYTES)
            && usize::from(self.fetches) <= MAX_FETCHES
            && self.sources.len() <= MAX_FETCHES
            && self
                .sources
                .iter()
                .all(|source| valid_passages(&source.passages))
            && self.gaps.len() <= MAX_RUN_GAPS
            && self.answer.as_ref().is_none_or(ResearchAnswer::valid)
            && usize::from(self.asked) <= MAX_ASKED
            && self.parked.as_ref().is_none_or(|parked| {
                self.running.is_none()
                    && (1..=MAX_ASKED).contains(&parked.hosts.len())
                    && parked
                        .decided
                        .iter()
                        .all(|host| parked.hosts.contains(host))
                    && parked.created_at < parked.until
            })
    }
}

/// The owner's answer about one exact host for one approved schedule. It has
/// no end of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainDecision {
    pub schedule: WorkId,
    pub approval: ContentDigest,
    pub host: String,
    pub allowed: bool,
    pub at: Timestamp,
    /// The source list of the policy at that time. A changed list needs a new
    /// answer.
    pub sources: ContentDigest,
    /// Binding of the device that answered. None is the local command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<ContentDigest>,
}

/// The rolling daily slot which a step takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepCharge {
    Web,
    Wake {
        /// An owner limit replaces the default one.
        limited: bool,
    },
    /// Ends a run without a request.
    Free,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepSlot {
    Reserved(Reservation),
    /// The run waits, for example for its time or for another request.
    NotDue,
    /// The daily limit is used up.
    Spent,
}

impl Agenda {
    /// The running research of an active schedule under its present approval.
    #[must_use]
    pub fn survey(&self, id: &WorkId) -> Option<&ResearchProgress> {
        self.surveys
            .iter()
            .find(|row| &row.schedule == id && self.follows_survey(&row.schedule, row.approval))
    }

    fn follows_survey(&self, id: &WorkId, approval: ContentDigest) -> bool {
        self.find(id).is_some_and(|row| {
            row.status.active() && row.plan.surveys() && row.approval == approval
        })
    }

    /// Forget progress and answers whose schedule ended or has another
    /// approval. The caller saves this with its own change.
    pub fn settle_surveys(&mut self) {
        let mut surveys = std::mem::take(&mut self.surveys);
        surveys.retain(|row| self.follows_survey(&row.schedule, row.approval));
        self.surveys = surveys;
        let mut domains = std::mem::take(&mut self.domains);
        domains.retain(|row| self.follows_survey(&row.schedule, row.approval));
        self.domains = domains;
    }

    /// Store the progress of one schedule in place of its earlier one.
    pub fn set_survey(&mut self, progress: ResearchProgress) -> Result<(), &'static str> {
        self.settle_surveys();
        if !progress.valid() || !self.follows_survey(&progress.schedule, progress.approval) {
            return Err("Der Stand der Recherche gehört nicht zu diesem Termin.");
        }
        self.surveys.retain(|row| row.schedule != progress.schedule);
        self.surveys.push(progress);
        Ok(())
    }

    /// The run is over. Its page text goes with the progress.
    pub fn drop_survey(&mut self, id: &WorkId) {
        self.surveys.retain(|row| &row.schedule != id);
        self.settle_surveys();
    }

    /// Whether the default daily limit still admits this many wakes.
    #[must_use]
    pub fn wakes_free(&self, now: Timestamp, count: usize) -> bool {
        self.wake_reservations
            .iter()
            .filter(|at| now.duration_since(**at) < DAY)
            .count()
            .saturating_add(count)
            <= MAX_WAKES_PER_DAY
    }

    /// Reserve one step before any external work, with the checks of
    /// [`Self::reserve`]. A lost worker still consumes the slot. Each step
    /// needs a later time than the one before, because the time is its key.
    pub fn reserve_step(
        &mut self,
        id: &WorkId,
        binding: &Binding,
        notes: &Notebook,
        now: Timestamp,
        charge: StepCharge,
    ) -> Result<StepSlot, &'static str> {
        let row = self.find(id).ok_or("Termin nicht gefunden.")?;
        if &row.binding != binding
            || now >= row.plan.expires_at
            || !row.source_live(notes)
            || !row.plan.surveys()
        {
            return Err("Die Terminfreigabe ist nicht mehr aktuell.");
        }
        if !row.due(now) || now < row.approved_at {
            return Ok(StepSlot::NotDue);
        }
        if let Some(reservation) = row.reservation {
            return Ok(if now >= reservation.reserved_at {
                StepSlot::Reserved(reservation)
            } else {
                StepSlot::NotDue
            });
        }
        let progress = self.survey(id);
        if progress.is_some_and(|row| row.parked.is_some())
            || progress
                .and_then(|row| row.last_reserved_at)
                .is_some_and(|last| now <= last)
        {
            return Ok(StepSlot::NotDue);
        }
        let reservation = Reservation {
            due_at: row.next_due.ok_or("Termin ohne Zeitpunkt.")?,
            reserved_at: now,
            revision: row.revision,
        };
        match charge {
            StepCharge::Web => {
                if self.entries.iter().any(|other| {
                    (other.plan.research() || other.plan.surveys())
                        && other.reservation.is_some_and(|active| {
                            now.duration_since(active.reserved_at) < WEB_SPACING
                        })
                }) {
                    return Ok(StepSlot::NotDue);
                }
                self.web_reservations
                    .retain(|at| now.duration_since(*at) < DAY);
                if self.web_reservations.len() >= MAX_WEB_PER_DAY {
                    return Ok(StepSlot::Spent);
                }
                self.web_reservations.push(now);
            }
            StepCharge::Wake { limited } => {
                if !limited && !self.wakes_free(now, 1) {
                    return Ok(StepSlot::Spent);
                }
                self.wake_reservations
                    .retain(|at| now.duration_since(*at) < DAY);
                self.wake_reservations.push(now);
            }
            StepCharge::Free => {}
        }
        self.find_mut(id)
            .ok_or("Termin nicht gefunden.")?
            .reservation = Some(reservation);
        Ok(StepSlot::Reserved(reservation))
    }

    /// End one step of a run that goes on. The schedule keeps its revision,
    /// due time and calendar anchor, so the last step still finishes them.
    pub fn end_step(&mut self, id: &WorkId, reservation: Reservation) -> Result<(), &'static str> {
        let row = self.find_mut(id).ok_or("Termin nicht gefunden.")?;
        if !row.plan.surveys()
            || row.reservation != Some(reservation)
            || row.revision != reservation.revision
        {
            return Err("Die Terminbestätigung ist veraltet.");
        }
        row.reservation = None;
        Ok(())
    }

    /// End a run without a request of its own. A crash before the save
    /// computes the same end again.
    pub fn conclude(
        &mut self,
        id: &WorkId,
        binding: &Binding,
        notes: &Notebook,
        now: Timestamp,
    ) -> Result<bool, &'static str> {
        self.reserve_step(id, binding, notes, now, StepCharge::Free)
            .map(|slot| matches!(slot, StepSlot::Reserved(_)))
    }

    /// How long a run may wait for the owner. None if its next date or the
    /// end of the approval is too close for a question.
    #[must_use]
    pub fn park_limit(&self, id: &WorkId, now: Timestamp) -> Option<Timestamp> {
        let row = self.find(id)?;
        let regular = row.requests.iter().find_map(|request| request.regular);
        let next = match (&row.plan.recurrence, row.anchor) {
            // The regular date waits behind a requested run.
            _ if regular.is_some() => regular.map(|regular| regular.next_due),
            (Some(recurrence), Some(anchor)) => {
                recurrence
                    .following(anchor, now, row.runs.len().saturating_add(1))
                    .ok()?
                    .next
            }
            _ => None,
        };
        let end = next.map_or(row.plan.expires_at, |next| next.min(row.plan.expires_at));
        let until = now
            .checked_add(PARK_LIMIT)
            .ok()?
            .min(end.checked_sub(PARK_LEAD).ok()?);
        (until > now).then_some(until)
    }

    /// The question reached the inbox. Until then the schedule stays due, so
    /// a crash in between repeats the same notice.
    pub fn park(&mut self, id: &WorkId) -> Result<(), &'static str> {
        const STALE: &str = "Diese Recherche wartet auf keine Entscheidung.";
        if self.survey(id).is_none() || self.find(id).is_none_or(|row| row.reservation.is_some()) {
            return Err(STALE);
        }
        let until = self
            .surveys
            .iter_mut()
            .find(|row| &row.schedule == id)
            .and_then(|row| row.parked.as_mut())
            .map(|parked| {
                parked.asked = true;
                parked.until
            })
            .ok_or(STALE)?;
        self.find_mut(id).ok_or(STALE)?.next_due = Some(until);
        Ok(())
    }

    /// Hosts that still wait for the owner's answer.
    #[must_use]
    pub fn pending_domains(&self, id: &WorkId) -> Vec<&str> {
        self.survey(id)
            .and_then(|row| row.parked.as_ref())
            .into_iter()
            .flat_map(|parked| {
                parked
                    .hosts
                    .iter()
                    .filter(move |host| !parked.decided.contains(host))
            })
            .map(String::as_str)
            .collect()
    }

    /// Record the owner's answer about one host that waits for it. The same
    /// answer again changes nothing, an opposite one is refused. With the
    /// last answer the run goes on.
    pub fn decide_domain(
        &mut self,
        id: &WorkId,
        host: &str,
        allow: bool,
        sources: ContentDigest,
        remote: Option<ContentDigest>,
        now: Timestamp,
    ) -> Result<(), &'static str> {
        let approval = self
            .find(id)
            .filter(|row| row.status.active() && row.plan.surveys() && now < row.plan.expires_at)
            .ok_or("Der Termin ist beendet oder keine Themenrecherche.")?
            .approval;
        self.settle_surveys();
        if !self.pending_domains(id).contains(&host) {
            return match self
                .domains
                .iter()
                .rev()
                .find(|row| &row.schedule == id && row.host == host && row.sources == sources)
            {
                Some(known) if known.allowed == allow => Ok(()),
                Some(_) => Err("Über diese Website wurde bereits anders entschieden."),
                None => Err("Diese Website wartet auf keine Entscheidung."),
            };
        }
        let parked = self
            .surveys
            .iter_mut()
            .find(|row| &row.schedule == id)
            .and_then(|row| row.parked.as_mut())
            .filter(|parked| now < parked.until)
            .ok_or("Die Frist für diese Entscheidung ist abgelaufen.")?;
        parked.decided.push(host.to_owned());
        let settled = parked.decided.len() >= parked.hosts.len();
        self.domains
            .retain(|row| &row.schedule != id || row.host != host);
        if self.domains.len() >= MAX_DECISIONS {
            self.domains.remove(0);
        }
        self.domains.push(DomainDecision {
            schedule: id.clone(),
            approval,
            host: host.to_owned(),
            allowed: allow,
            at: now,
            sources,
            remote,
        });
        if settled {
            if let Some(progress) = self.surveys.iter_mut().find(|row| &row.schedule == id) {
                progress.parked = None;
                progress.last_step_at = now;
            }
            if let Some(row) = self.find_mut(id) {
                row.next_due = Some(now);
            }
        }
        Ok(())
    }

    /// The device lost its right to answer, so its answers no longer count.
    /// A later run asks the owner again.
    pub fn void_domain_answers(&mut self, remote: ContentDigest) {
        self.domains.retain(|row| row.remote != Some(remote));
    }

    /// Answers that still count for this schedule and source list.
    pub fn domain_decisions<'a>(
        &'a self,
        id: &'a WorkId,
        sources: ContentDigest,
    ) -> impl Iterator<Item = &'a DomainDecision> {
        self.domains.iter().filter(move |row| {
            &row.schedule == id
                && row.sources == sources
                && self.follows_survey(&row.schedule, row.approval)
        })
    }
}

impl Entry {
    /// The newest topic research under the present approval.
    #[must_use]
    pub fn last_research(&self) -> Option<(&Run, &ResearchRun)> {
        self.runs
            .iter()
            .rev()
            .filter(|run| run.reservation.reserved_at >= self.approved_at)
            .find_map(|run| match &run.observation {
                Observation::Research(value) => Some((run, value.as_ref())),
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Action, NoteRef, Notification, Plan, Recurrence, RecurrenceEnd, RecurrenceRule, Status,
        evidence::ResearchState,
    };
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_knowledge::workbench::{
        assistant::{AssistantScope, Author, NoteChange, NoteContent},
        topic::{TopicChange, TopicContent, TopicState},
    };
    use harw_memory::routing::federation::WorkRecordRef;
    use harw_types::DeviceId;

    const HOUR: i64 = 3600;
    const DAY_SECS: i64 = 86_400;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_secs(seconds)
    }

    fn id() -> WorkId {
        WorkId::from_str("survey")
    }

    fn list() -> ContentDigest {
        ContentDigest::of(b"no list")
    }

    fn binding() -> Binding {
        Binding {
            device: DeviceId::from_str("owner"),
            enrollment: 1,
            grant_revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"grant"),
        }
    }

    fn action() -> Action {
        Action::Survey {
            topic: WorkId::from_str("offers"),
            search_host: "html.duckduckgo.com".into(),
            processor: ContentDigest::of(b"route"),
            only_changes: true,
            records: Vec::new(),
        }
    }

    fn record(fact: &str) -> WorkRecordRef {
        WorkRecordRef {
            space: "home".into(),
            fact: fact.into(),
            revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"text"),
            grant_revision: std::num::NonZeroU64::MIN,
            expires_at: Timestamp::MAX,
        }
    }

    fn with_records(named: Vec<WorkRecordRef>) -> Action {
        let mut action = action();
        if let Action::Survey { records, .. } = &mut action {
            *records = named;
        }
        action
    }

    fn daily(runs: u16) -> Recurrence {
        Recurrence {
            rule: RecurrenceRule::Daily {},
            wall_time: jiff::civil::time(1, 0, 0, 0),
            timezone: "UTC".into(),
            end: RecurrenceEnd::Count { runs },
            jitter_seconds: 0,
        }
    }

    fn refused<E: std::fmt::Debug>(error: E) -> TestError {
        TestError::Unexpected(format!("{error:?}"))
    }

    struct Fixture {
        notes: Notebook,
        source: NoteRef,
        agenda: Agenda,
    }

    impl Fixture {
        fn new(runs: Option<u16>) -> TestResult<Self> {
            let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
            let mut notes = Notebook::new(scope);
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
            notes
                .change_topic(
                    &WorkId::from_str("offers"),
                    0,
                    TopicChange::Save { content },
                    at(0),
                )
                .map_err(refused)?;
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
            let mut value = Self {
                notes,
                source,
                agenda: Agenda::default(),
            };
            let plan = value.plan(action(), runs.map(daily));
            value
                .agenda
                .register(
                    plan,
                    &value.notes,
                    binding(),
                    ContentDigest::of(b"owner confirm"),
                    at(1),
                    at(100 * DAY_SECS),
                )
                .map_err(ctx("register"))?;
            Ok(value)
        }

        fn plan(&self, action: Action, recurrence: Option<Recurrence>) -> Plan {
            Plan {
                id: id(),
                source: self.source.clone(),
                action,
                due_at: at(HOUR),
                timezone: "UTC".into(),
                expires_at: at(90 * DAY_SECS),
                recurrence,
                quiet_hours: None,
            }
        }

        fn check(&self, action: Action, recurrence: Option<Recurrence>) -> bool {
            self.plan(action, recurrence)
                .validate(&self.notes, at(1), at(100 * DAY_SECS))
                .is_ok()
        }

        fn progress(&self, now: Timestamp) -> TestResult<ResearchProgress> {
            let row = self.agenda.find(&id()).ok_or(TestError::Missing("entry"))?;
            Ok(ResearchProgress::new(id(), row.approval, at(HOUR), now))
        }

        fn step(&mut self, now: Timestamp, charge: StepCharge) -> TestResult<StepSlot> {
            self.agenda
                .reserve_step(&id(), &binding(), &self.notes, now, charge)
                .map_err(ctx("step"))
        }

        fn reserved(&mut self, now: Timestamp, charge: StepCharge) -> TestResult<Reservation> {
            match self.step(now, charge)? {
                StepSlot::Reserved(reservation) => Ok(reservation),
                _ => Err(TestError::Missing("reservation")),
            }
        }

        /// Wait for the owner since `now` with these hosts.
        fn wait(&mut self, now: Timestamp, hosts: &[&str]) -> TestResult<Timestamp> {
            let until = self
                .agenda
                .park_limit(&id(), now)
                .ok_or(TestError::Missing("time to ask"))?;
            let mut progress = self.progress(now)?;
            progress.parked = Some(Parked {
                hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
                decided: Vec::new(),
                message: "May I read this?".into(),
                notice: WorkId::from_str("notice"),
                asked: false,
                created_at: now,
                until,
            });
            self.agenda.set_survey(progress).map_err(ctx("progress"))?;
            self.agenda.park(&id()).map_err(ctx("park"))?;
            Ok(until)
        }

        fn decide(&mut self, host: &str, allow: bool, now: Timestamp) -> bool {
            self.agenda
                .decide_domain(&id(), host, allow, list(), None, now)
                .is_ok()
        }

        fn entry(&self) -> TestResult<&Entry> {
            self.agenda.find(&id()).ok_or(TestError::Missing("entry"))
        }
    }

    fn run(message: Option<&str>) -> Observation {
        Observation::Research(Box::new(ResearchRun {
            queries: Vec::new(),
            observations: Vec::new(),
            findings: Vec::new(),
            hypothesis_updates: Vec::new(),
            open: Vec::new(),
            gaps: Vec::new(),
            uncited: 0,
            next_step: None,
            message: message.map(str::to_owned),
            tokens: None,
            memories: Vec::new(),
            state: ResearchState::Partial,
        }))
    }

    #[test]
    fn an_agenda_without_a_survey_keeps_its_exact_bytes() -> TestResult {
        let stored = r#"{"entries":[],"web_reservations":[]}"#;
        let loaded: Agenda = serde_json::from_str(stored).map_err(ctx("read"))?;
        assert_eq!(
            serde_json::to_string(&loaded).map_err(ctx("write"))?,
            stored
        );
        let mut row = Fixture::new(None)?;
        row.wait(at(HOUR), &["a.example.org"])?;
        let stored = serde_json::to_string(&row.agenda).map_err(ctx("write"))?;
        let loaded: Agenda = serde_json::from_str(&stored).map_err(ctx("read"))?;
        assert_eq!(loaded.survey(&id()), row.agenda.survey(&id()));
        Ok(())
    }

    #[test]
    fn plans_stay_within_their_bounds() -> TestResult {
        let mut row = Fixture::new(None)?;
        assert!(row.check(action(), None));
        assert!(row.check(action(), Some(daily(64))));
        assert!(!row.check(action(), Some(daily(65))));
        let mut late = daily(3);
        late.jitter_seconds = 60;
        assert!(!row.check(action(), Some(late)));
        for host in [
            "",
            "Example.org",
            "https://example.org",
            "example.org/",
            ".example.org",
        ] {
            let mut wrong = action();
            if let Action::Survey { search_host, .. } = &mut wrong {
                *search_host = host.into();
            }
            assert!(!row.check(wrong, None), "{host}");
        }
        let topic = WorkId::from_str("offers");
        let state = TopicState::Closed;
        row.notes
            .change_topic(&topic, 1, TopicChange::SetState { state }, at(1))
            .map_err(refused)?;
        assert!(!row.check(action(), None));
        Ok(())
    }

    #[test]
    fn a_plan_without_memories_keeps_its_exact_bytes() -> TestResult {
        let digest = ContentDigest::of(b"route");
        let digest = serde_json::to_string(&digest).map_err(ctx("digest"))?;
        let stored = format!(
            r#"{{"kind":"survey","topic":"offers","search_host":"html.duckduckgo.com","processor":{digest},"only_changes":true}}"#
        );
        let loaded: Action = serde_json::from_str(&stored).map_err(ctx("read"))?;
        assert_eq!(loaded, action());
        assert_eq!(
            serde_json::to_string(&loaded).map_err(ctx("write"))?,
            stored
        );

        let named = with_records(vec![record("garden")]);
        let stored = serde_json::to_string(&named).map_err(ctx("write"))?;
        assert!(stored.contains(r#""fact":"garden""#));
        let loaded: Action = serde_json::from_str(&stored).map_err(ctx("read"))?;
        assert_eq!(loaded, named);
        Ok(())
    }

    #[test]
    fn a_plan_names_at_most_eight_distinct_memories() -> TestResult {
        let row = Fixture::new(None)?;
        let named = |count: usize| {
            with_records(
                (0..count)
                    .map(|index| record(&format!("fact-{index}")))
                    .collect(),
            )
        };
        assert!(row.check(named(1), None));
        assert!(row.check(named(8), None));
        assert!(!row.check(named(9), None));
        let twice = with_records(vec![record("garden"), record("garden")]);
        assert!(!row.check(twice, None));
        Ok(())
    }

    #[test]
    fn a_withdrawn_memory_pauses_the_schedule_and_a_timeout_does_not() -> TestResult {
        for (gap, expected) in [
            (Gap::SourceWithdrawn, Status::Paused),
            (Gap::Timeout, Status::Scheduled),
        ] {
            let mut row = Fixture::new(Some(3))?;
            let now = at(HOUR);
            let reservation = row.reserved(now, StepCharge::Free)?;
            let entry = row
                .agenda
                .find_mut(&id())
                .ok_or(TestError::Missing("entry"))?;
            let work = WorkId::from_str("work");
            entry
                .finish(reservation, work, now, Observation::Unavailable(gap), now)
                .map_err(ctx("finish"))?;
            assert_eq!(entry.status, expected);
            assert_eq!(entry.runs[0].inbox, Notification::None);
        }
        Ok(())
    }

    #[test]
    fn each_step_is_later_and_only_the_last_one_changes_the_schedule() -> TestResult {
        let mut row = Fixture::new(Some(3))?;
        let before = row.entry()?.clone();
        assert_eq!(row.step(at(HOUR - 1), StepCharge::Web)?, StepSlot::NotDue);
        let first = row.reserved(at(HOUR), StepCharge::Web)?;
        // A restart sees the same reservation and takes no second slot.
        assert_eq!(row.reserved(at(HOUR + 9), StepCharge::Web)?, first);
        assert_eq!(row.agenda.web_reservations, [at(HOUR)]);
        let mut progress = row.progress(at(HOUR))?;
        progress.last_reserved_at = Some(at(HOUR));
        row.agenda.set_survey(progress).map_err(ctx("progress"))?;
        row.agenda.end_step(&id(), first).map_err(ctx("end"))?;
        assert!(row.agenda.end_step(&id(), first).is_err());
        assert_eq!(row.entry()?, &before);
        assert_eq!(row.step(at(HOUR), StepCharge::Web)?, StepSlot::NotDue);
        let last = row.reserved(at(HOUR + 1), StepCharge::Wake { limited: false })?;
        assert_eq!(last.due_at, first.due_at);
        let now = at(HOUR + 2);
        row.agenda
            .find_mut(&id())
            .ok_or(TestError::Missing("entry"))?
            .finish(last, WorkId::from_str("work"), now, run(Some("Text")), now)
            .map_err(ctx("finish"))?;
        let entry = row.entry()?;
        assert_eq!(entry.runs[0].inbox, Notification::Pending);
        assert_eq!(entry.next_due, Some(at(DAY_SECS + HOUR)));
        assert_eq!(entry.revision, before.revision + 1);
        Ok(())
    }

    #[test]
    fn a_used_up_limit_is_not_the_same_as_waiting() -> TestResult {
        let mut row = Fixture::new(None)?;
        let now = at(DAY_SECS / 2);
        row.agenda.web_reservations = vec![now; MAX_WEB_PER_DAY];
        row.agenda.wake_reservations = vec![now; MAX_WAKES_PER_DAY];
        assert_eq!(row.step(now, StepCharge::Web)?, StepSlot::Spent);
        let own = StepCharge::Wake { limited: false };
        assert_eq!(row.step(now, own)?, StepSlot::Spent);
        assert!(row.entry()?.reservation.is_none());
        assert!(!row.agenda.wakes_free(now, 1));
        row.agenda.wake_reservations.truncate(2);
        assert!(row.agenda.wakes_free(now, 2) && !row.agenda.wakes_free(now, 3));
        let limited = StepCharge::Wake { limited: true };
        assert!(matches!(row.step(now, limited)?, StepSlot::Reserved(_)));
        Ok(())
    }

    #[test]
    fn only_a_waiting_host_can_be_decided_and_once() -> TestResult {
        let mut row = Fixture::new(None)?;
        assert!(!row.decide("a.example.org", true, at(HOUR)));
        let until = row.wait(at(HOUR), &["a.example.org", "b.example.org"])?;
        assert_eq!(until, at(HOUR + 7 * DAY_SECS));
        assert_eq!(row.entry()?.next_due, Some(until));
        assert!(row.entry()?.reservation.is_none());
        assert_eq!(row.step(until, StepCharge::Free)?, StepSlot::NotDue);
        assert!(!row.decide("www.a.example.org", true, at(HOUR + 1)));
        assert!(row.decide("a.example.org", true, at(HOUR + 1)));
        assert_eq!(row.agenda.pending_domains(&id()), ["b.example.org"]);
        assert_eq!(row.entry()?.next_due, Some(until));
        assert!(row.decide("a.example.org", true, at(HOUR + 2)));
        assert!(!row.decide("a.example.org", false, at(HOUR + 2)));
        // A pause does not lose the question.
        row.agenda
            .find_mut(&id())
            .ok_or(TestError::Missing("entry"))?
            .control(1, super::super::Control::Pause, at(HOUR + 2))
            .map_err(ctx("pause"))?;
        assert!(row.decide("b.example.org", false, at(HOUR + 3)));
        assert_eq!(row.entry()?.next_due, Some(at(HOUR + 3)));
        assert!(row.agenda.pending_domains(&id()).is_empty());
        assert_eq!(row.agenda.domain_decisions(&id(), list()).count(), 2);
        // Another source list or approval asks again.
        let changed = ContentDigest::of(b"a list");
        assert_eq!(row.agenda.domain_decisions(&id(), changed).count(), 0);
        row.agenda
            .find_mut(&id())
            .ok_or(TestError::Missing("entry"))?
            .approval = ContentDigest::of(b"other");
        assert_eq!(row.agenda.domain_decisions(&id(), list()).count(), 0);
        assert!(row.agenda.survey(&id()).is_none());
        row.agenda.settle_surveys();
        assert!(row.agenda.surveys.is_empty() && row.agenda.domains.is_empty());
        Ok(())
    }

    #[test]
    fn answers_of_a_device_without_the_right_no_longer_count() -> TestResult {
        let mut row = Fixture::new(None)?;
        row.wait(at(HOUR), &["a.example.org", "b.example.org"])?;
        let device = ContentDigest::of(b"phone");
        for (host, remote) in [("a.example.org", Some(device)), ("b.example.org", None)] {
            row.agenda
                .decide_domain(&id(), host, true, list(), remote, at(HOUR + 1))
                .map_err(ctx("decide"))?;
        }
        row.agenda.void_domain_answers(ContentDigest::of(b"other"));
        assert_eq!(row.agenda.domain_decisions(&id(), list()).count(), 2);
        row.agenda.void_domain_answers(device);
        let survey = id();
        let left: Vec<_> = row
            .agenda
            .domain_decisions(&survey, list())
            .map(|row| row.host.as_str())
            .collect();
        assert_eq!(left, ["b.example.org"]);
        Ok(())
    }

    #[test]
    fn a_question_ends_before_the_next_date_and_a_late_answer_is_refused() -> TestResult {
        let mut row = Fixture::new(Some(3))?;
        let until = row.wait(at(HOUR), &["a.example.org"])?;
        assert_eq!(until, at(DAY_SECS));
        assert!(!row.decide("a.example.org", true, until));
        // The next date is too close for a question.
        assert_eq!(row.agenda.park_limit(&id(), at(DAY_SECS + 60)), None);
        Ok(())
    }

    #[test]
    fn an_ended_schedule_forgets_the_research() -> TestResult {
        let mut row = Fixture::new(Some(3))?;
        assert!(
            row.agenda
                .conclude(&id(), &binding(), &row.notes, at(HOUR))
                .map_err(ctx("conclude"))?
        );
        let entry = row
            .agenda
            .find_mut(&id())
            .ok_or(TestError::Missing("entry"))?;
        let reservation = entry.reservation.ok_or(TestError::Missing("reservation"))?;
        let now = at(HOUR);
        let step = Observation::Step(Box::new(super::super::evidence::ResearchStep::Hits {
            urls: Vec::new(),
        }));
        let work = || WorkId::from_str("work");
        assert!(entry.finish(reservation, work(), now, step, now).is_err());
        entry
            .finish(reservation, work(), now, run(Some("Secret")), now)
            .map_err(ctx("finish"))?;
        entry.stop(Status::SourceChanged);
        let (_, kept) = entry.last_research().ok_or(TestError::Missing("run"))?;
        assert_eq!(kept.message, None);
        Ok(())
    }
}
