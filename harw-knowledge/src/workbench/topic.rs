//! Research topics with questions and competing explanations.
//!
//! A topic is owner-scoped data beside the notes, in the same encrypted
//! transaction. It grants no network access and no tool, and it never creates
//! a schedule, wake time or run. Saving its text cannot settle a hypothesis.
//! Only an owner review with a reason changes a status. A proposal of the
//! assistant uses its own entry point and stays beside the status until then.
//!
//! The host admits external measurements via ObservedSource. AddEvidence
//! attaches the owner's interpretation in internal information. The host's
//! (schedule, run) lookup in settle controls availability only. System
//! telemetry has no input here. A cognitive suggestion enters via propose
//! and stays separate from the evidence. Any projection to a model requires
//! separate admission outside this ledger.

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::assistant::{
    AssistantScope,
    link::{self, Link, LinkEdit},
    valid_id, valid_text,
};

pub const MAX_TOPICS: usize = 32;
pub const MAX_QUESTIONS: usize = 8;
pub const MAX_HYPOTHESES: usize = 8;
pub const MAX_EVIDENCE: usize = 32;
pub const MAX_GAPS: usize = 8;
pub const MAX_STOPPING: usize = 8;
const HISTORY: usize = 4;
/// Bounded replay evidence. An older replay becomes a conflict.
const RECEIPTS: usize = 32;
const TITLE_BYTES: usize = 256;
const BODY_BYTES: usize = 2048;
const LINE_BYTES: usize = 512;
const REASON_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopicState {
    Active,
    Paused,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HypothesisStatus {
    Open,
    Supported,
    Weakened,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stance {
    For,
    Against,
}

/// Whether the run behind a reference can still support a conclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    Withdrawn,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HypothesisText {
    pub id: WorkId,
    pub statement: String,
}

/// Complete editable text of a topic. It carries no hypothesis status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicContent {
    pub title: String,
    pub objective: String,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub hypotheses: Vec<HypothesisText>,
    #[serde(default)]
    pub baseline: Option<String>,
    #[serde(default)]
    pub gaps: Vec<String>,
    /// A date to look at the topic again. It schedules nothing.
    #[serde(default)]
    pub next_review_at: Option<Timestamp>,
    #[serde(default)]
    pub stopping: Vec<String>,
}

impl TopicContent {
    fn validate(&self) -> Result<(), TopicRefusal> {
        let lines = |rows: &[String], max| {
            rows.len() <= max && rows.iter().all(|row| valid_text(row, LINE_BYTES, false))
        };
        if !valid_text(&self.title, TITLE_BYTES, false)
            || !valid_text(&self.objective, BODY_BYTES, true)
            || self
                .baseline
                .as_deref()
                .is_some_and(|text| !valid_text(text, BODY_BYTES, true))
            || !lines(&self.questions, MAX_QUESTIONS)
            || !lines(&self.gaps, MAX_GAPS)
            || !lines(&self.stopping, MAX_STOPPING)
            || self.hypotheses.len() > MAX_HYPOTHESES
            || self.hypotheses.iter().enumerate().any(|(index, row)| {
                !valid_id(&row.id)
                    || !valid_text(&row.statement, LINE_BYTES, false)
                    || self
                        .hypotheses
                        .iter()
                        .take(index)
                        .any(|other| other.id == row.id)
            })
        {
            return Err(TopicRefusal::Refused(
                "Ungültiger oder zu langer Inhalt des Forschungsthemas.",
            ));
        }
        Ok(())
    }
}

/// One status decision of the owner. Only the initial one has no reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub status: HypothesisStatus,
    pub reason: Option<String>,
    pub at: Timestamp,
}

/// Status suggested by the assistant from one verified result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub status: HypothesisStatus,
    pub reason: String,
    pub source_work: WorkId,
    pub at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hypothesis {
    pub id: WorkId,
    pub statement: String,
    pub decision: Decision,
    /// Previous decisions, newest first.
    pub history: Vec<Decision>,
    pub proposal: Option<Proposal>,
    /// The evidence context of an owner decision or still-pending suggestion
    /// changed. This does not identify the source of a survey suggestion.
    pub reopened: bool,
}

impl Hypothesis {
    fn new(text: HypothesisText, at: Timestamp) -> Self {
        Self {
            id: text.id,
            statement: text.statement,
            decision: Decision {
                status: HypothesisStatus::Open,
                reason: None,
                at,
            },
            history: Vec::new(),
            proposal: None,
            reopened: false,
        }
    }

    #[must_use]
    pub fn reviewed(&self) -> bool {
        self.decision.reason.is_some()
    }

    #[must_use]
    pub fn needs_review(&self) -> bool {
        self.proposal.is_some() || self.reopened
    }
}

/// Reference to one measured run. The page text itself is never copied here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRef {
    /// None keeps the reference on the topic without taking a side.
    pub hypothesis: Option<WorkId>,
    /// Present exactly with a hypothesis.
    pub stance: Option<Stance>,
    pub schedule: WorkId,
    pub run: WorkId,
    pub digest: ContentDigest,
    /// None after the evidence was withdrawn.
    pub url: Option<String>,
    pub observed_at: Timestamp,
    pub state: Availability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    revision: u64,
    receipt: ContentDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchTopic {
    pub id: WorkId,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub revision: u64,
    pub state: TopicState,
    pub title: String,
    pub objective: String,
    pub questions: Vec<String>,
    pub hypotheses: Vec<Hypothesis>,
    pub baseline: Option<String>,
    pub gaps: Vec<String>,
    pub next_review_at: Option<Timestamp>,
    pub stopping: Vec<String>,
    /// In the order they were added.
    pub evidence: Vec<EvidenceRef>,
    /// Omitted while empty, so that older notebooks load unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    receipts: Vec<Receipt>,
    /// One host-issued origin per currently pending survey suggestion.
    /// Older unbound suggestions cannot be retired by a work ID lookup.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    surveys: std::collections::BTreeMap<String, ContentDigest>,
}

/// Owner-local review for one hypothesis ID. References survive statement
/// edits, so these counts describe attached annotations across versions.
/// They cannot establish independent sources or verify the current claim.
/// There is no wire format, authority transfer or automatic disposition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceReview {
    /// The owner's stances on currently available external measurements.
    pub supporting: usize,
    pub opposing: usize,
    /// Host availability observations never count for either stance.
    pub withdrawn: usize,
    pub expired: usize,
    pub changes: StanceChanges,
    /// Kept separate from measurements and from one another.
    pub reviewed_status: Option<HypothesisStatus>,
    pub suggested_status: Option<HypothesisStatus>,
    pub reopened: bool,
}

/// Each schedule contributes once, using its last two attached observations
/// in measurement order. These are local stance changes, without a claim of
/// common sampling windows or trends in an underlying numerical quantity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StanceChanges {
    pub toward_support: usize,
    pub toward_opposition: usize,
    pub unchanged: usize,
    pub unknown: usize,
}

impl StanceChanges {
    fn observe(&mut self, rows: &mut [&EvidenceRef]) {
        rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.observed_at));
        let [latest, previous, older @ ..] = rows else {
            self.unknown += 1;
            return;
        };
        // Never bridge a lost observation or break a time tie by insertion
        // order. Repeated matched content cannot show a fresh change.
        if latest.state != Availability::Available
            || previous.state != Availability::Available
            || latest.observed_at == previous.observed_at
            || older
                .first()
                .is_some_and(|row| row.observed_at == previous.observed_at)
            || latest.url != previous.url
            || latest.digest == previous.digest
        {
            self.unknown += 1;
            return;
        }
        match (previous.stance, latest.stance) {
            (Some(Stance::For), Some(Stance::Against)) => self.toward_opposition += 1,
            (Some(Stance::Against), Some(Stance::For)) => self.toward_support += 1,
            (Some(_), Some(_)) => self.unchanged += 1,
            _ => self.unknown += 1,
        }
    }
}

impl EvidenceReview {
    /// Review signals only. Opposing movements must not cancel in a net score.
    #[must_use]
    pub fn conflicting_stances(&self) -> bool {
        self.supporting > 0 && self.opposing > 0
    }

    #[must_use]
    pub fn opposing_changes(&self) -> bool {
        self.changes.toward_support > 0 && self.changes.toward_opposition > 0
    }
}

impl ResearchTopic {
    /// The host checks this count against distinct reconstructed origins
    /// before opening or writing the encrypted notebook.
    #[must_use]
    pub fn survey_binding_count(&self) -> usize {
        self.surveys.len()
    }

    /// Compare against a host reconstruction without disclosing the stored pin.
    #[must_use]
    pub fn matches_survey(&self, hypothesis: &WorkId, source: ContentDigest) -> bool {
        self.surveys.get(hypothesis.as_str()) == Some(&source)
    }

    /// Read the owner's stored topic. External measurements enter only via
    /// add_evidence with an owner stance. Settlement gates their availability.
    /// Survey proposals and owner reviews are displayed separately. Neither
    /// memory links nor system events enter this tally. No model is invoked.
    /// Unknown hypotheses and duplicate references yield None. No attached
    /// evidence for a known hypothesis yields zero counts.
    #[must_use]
    pub fn evidence_review(&self, id: &WorkId) -> Option<EvidenceReview> {
        if self.evidence.len() > MAX_EVIDENCE || self.hypotheses.len() > MAX_HYPOTHESES {
            return None;
        }
        let mut matches = self.hypotheses.iter().filter(|row| &row.id == id);
        let hypothesis = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let mut review = EvidenceReview {
            supporting: 0,
            opposing: 0,
            withdrawn: 0,
            expired: 0,
            changes: StanceChanges::default(),
            reviewed_status: hypothesis.reviewed().then_some(hypothesis.decision.status),
            suggested_status: hypothesis.proposal.as_ref().map(|row| row.status),
            reopened: hypothesis.reopened,
        };
        let mut series = std::collections::BTreeMap::<&str, Vec<&EvidenceRef>>::new();
        for row in self
            .evidence
            .iter()
            .filter(|row| row.hypothesis.as_ref() == Some(id))
        {
            let rows = series.entry(row.schedule.as_str()).or_default();
            if rows.iter().any(|prior| prior.run == row.run) {
                return None;
            }
            rows.push(row);
            let stance = row.stance?;
            match row.state {
                Availability::Withdrawn => review.withdrawn += 1,
                Availability::Expired => review.expired += 1,
                Availability::Available => {
                    if row.url.as_deref()?.is_empty() {
                        return None;
                    }
                    match stance {
                        Stance::For => review.supporting += 1,
                        Stance::Against => review.opposing += 1,
                    }
                }
            }
        }
        for rows in series.values_mut() {
            review.changes.observe(rows);
        }
        Some(review)
    }

    /// Not yet a valid topic. The first `Save` supplies its text.
    fn empty(id: WorkId, now: Timestamp) -> Self {
        Self {
            id,
            created_at: now,
            updated_at: now,
            revision: 0,
            state: TopicState::Active,
            title: String::new(),
            objective: String::new(),
            questions: Vec::new(),
            hypotheses: Vec::new(),
            baseline: None,
            gaps: Vec::new(),
            next_review_at: None,
            stopping: Vec::new(),
            evidence: Vec::new(),
            links: Vec::new(),
            receipts: Vec::new(),
            surveys: Default::default(),
        }
    }

    #[must_use]
    pub fn needs_review(&self) -> bool {
        self.hypotheses.iter().any(Hypothesis::needs_review)
    }

    fn hypothesis_mut(&mut self, id: &WorkId) -> Result<&mut Hypothesis, TopicRefusal> {
        self.hypotheses
            .iter_mut()
            .find(|row| &row.id == id)
            .ok_or(TopicRefusal::Refused("Unbekannte Hypothese."))
    }

    fn edit(&mut self, change: TopicChange, at: Timestamp) -> Result<(), TopicRefusal> {
        match change {
            TopicChange::Save { content } => self.save(content, at),
            TopicChange::AddEvidence {
                hypothesis,
                stance,
                schedule,
                run,
                source,
            } => self.add_evidence(hypothesis, stance, schedule, run, source),
            TopicChange::Review {
                hypothesis,
                status,
                reason,
            } => {
                valid_reason(&reason)?;
                let row = self.hypothesis_mut(&hypothesis)?;
                let previous = std::mem::replace(
                    &mut row.decision,
                    Decision {
                        status,
                        reason: Some(reason),
                        at,
                    },
                );
                row.history.insert(0, previous);
                row.history.truncate(HISTORY);
                row.proposal = None;
                row.reopened = false;
                self.surveys.remove(hypothesis.as_str());
                Ok(())
            }
            TopicChange::SetState { state } => {
                self.state = state;
                Ok(())
            }
        }
    }

    /// Replace the text only. Decisions, history and evidence stay.
    fn save(&mut self, content: TopicContent, at: Timestamp) -> Result<(), TopicRefusal> {
        content.validate()?;
        let mut previous = std::mem::take(&mut self.hypotheses);
        for text in content.hypotheses {
            let Some(index) = previous.iter().position(|row| row.id == text.id) else {
                self.hypotheses.push(Hypothesis::new(text, at));
                continue;
            };
            let mut row = previous.remove(index);
            if row.statement != text.statement {
                row.statement = text.statement;
                self.surveys.remove(row.id.as_str());
                row.proposal = None;
                row.reopened = row.reviewed();
            }
            self.hypotheses.push(row);
        }
        if previous.iter().any(|row| {
            row.reviewed()
                || row.proposal.is_some()
                || self
                    .evidence
                    .iter()
                    .any(|reference| reference.hypothesis.as_ref() == Some(&row.id))
        }) {
            return Err(TopicRefusal::Refused(
                "Eine geprüfte oder belegte Hypothese kann nicht entfallen.",
            ));
        }
        self.title = content.title;
        self.objective = content.objective;
        self.questions = content.questions;
        self.baseline = content.baseline;
        self.gaps = content.gaps;
        self.next_review_at = content.next_review_at;
        self.stopping = content.stopping;
        Ok(())
    }

    fn add_evidence(
        &mut self,
        hypothesis: Option<WorkId>,
        stance: Option<Stance>,
        schedule: WorkId,
        run: WorkId,
        source: Option<ObservedSource>,
    ) -> Result<(), TopicRefusal> {
        if hypothesis.is_some() != stance.is_some() {
            return Err(TopicRefusal::Refused(
                "Hypothese und Richtung des Belegs gehören zusammen.",
            ));
        }
        if let Some(id) = &hypothesis {
            self.hypothesis_mut(id)?;
        }
        if self.evidence.len() >= MAX_EVIDENCE {
            return Err(TopicRefusal::Refused(
                "Die Beleggrenze des Forschungsthemas ist erreicht.",
            ));
        }
        if self
            .evidence
            .iter()
            .any(|row| row.hypothesis == hypothesis && row.schedule == schedule && row.run == run)
        {
            return Err(TopicRefusal::Refused("Dieser Beleg ist bereits vermerkt."));
        }
        let source = source.ok_or(TopicRefusal::Refused(
            "Nur ein gemessener, nicht zurückgezogener Lauf dieses Gerätes ist als Beleg zulässig.",
        ))?;
        if let (Some(id), Some(side)) = (&hypothesis, stance) {
            let row = self.hypothesis_mut(id)?;
            // Only a new, explicitly contrary annotation warrants a fresh
            // review here. A later owner decision can account for both sides.
            if row.reviewed()
                && matches!(
                    (row.decision.status, side),
                    (HypothesisStatus::Supported, Stance::Against)
                        | (HypothesisStatus::Rejected, Stance::For)
                )
            {
                row.reopened = true;
            }
        }
        self.evidence.push(EvidenceRef {
            hypothesis,
            stance,
            schedule,
            run,
            digest: source.digest,
            url: Some(source.url),
            observed_at: source.observed_at,
            state: Availability::Available,
        });
        Ok(())
    }
}

/// What the host resolved for one measured run. No caller can supply it.
#[derive(Clone, Serialize)]
pub struct ObservedSource {
    pub digest: ContentDigest,
    pub url: String,
    pub observed_at: Timestamp,
}

/// Changes by the owner. A suggestion of the assistant is a
/// [`HypothesisUpdate`] and can never be passed as one of these.
#[derive(Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TopicChange {
    /// Creates the topic with an expected revision of zero.
    Save {
        content: TopicContent,
    },
    AddEvidence {
        hypothesis: Option<WorkId>,
        stance: Option<Stance>,
        schedule: WorkId,
        run: WorkId,
        /// Not part of the receipt. A repeated command is therefore still
        /// answered after its run is gone.
        #[serde(skip)]
        source: Option<ObservedSource>,
    },
    Review {
        hypothesis: WorkId,
        status: HypothesisStatus,
        reason: String,
    },
    SetState {
        state: TopicState,
    },
}

/// A status change suggested by the assistant.
#[derive(Clone, Serialize)]
pub struct HypothesisUpdate {
    pub hypothesis: WorkId,
    pub status: HypothesisStatus,
    pub reason: String,
    pub source_work: WorkId,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TopicReceipt {
    pub id: WorkId,
    pub revision: u64,
    pub receipt: ContentDigest,
    pub current_revision: u64,
    pub replay: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TopicRefusal {
    /// Another revision is current. None if the topic does not exist.
    Conflict { current: Option<u64> },
    /// The present state or a limit does not allow the change.
    Refused(&'static str),
}

impl std::fmt::Display for TopicRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict {
                current: Some(current),
            } => write!(
                f,
                "Das Forschungsthema wurde inzwischen geändert. Aktuelle Revision: {current}."
            ),
            Self::Conflict { current: None } => {
                f.write_str("Dieses Forschungsthema gibt es nicht.")
            }
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for TopicRefusal {}

/// Which topics a command may address.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// An open topic, or a new one with an expected revision of zero.
    Create,
    Open,
    /// Also a closed topic.
    Any,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Topics(Vec<ResearchTopic>);

impl Topics {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ResearchTopic> {
        self.0.iter()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut ResearchTopic> {
        self.0.iter_mut()
    }

    #[must_use]
    pub fn get(&self, id: &WorkId) -> Option<&ResearchTopic> {
        self.0.iter().find(|topic| &topic.id == id)
    }

    /// The topic ID and expected revision form the idempotency key, as for
    /// notes. An error leaves every topic unchanged.
    pub(super) fn apply(
        &mut self,
        scope: AssistantScope,
        id: &WorkId,
        expected: u64,
        change: TopicChange,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        let receipt = command("harw.assistant.topic/v1", scope, id, expected, &change)?;
        let reach = match &change {
            TopicChange::Save { .. } => Reach::Create,
            TopicChange::SetState { .. } => Reach::Any,
            TopicChange::AddEvidence { .. } | TopicChange::Review { .. } => Reach::Open,
        };
        self.commit(id, expected, receipt, now, reach, |topic, at| {
            topic.edit(change, at)
        })
    }

    /// Record a suggestion without touching the status. A newer one replaces
    /// a pending older one.
    pub(super) fn propose(
        &mut self,
        scope: AssistantScope,
        id: &WorkId,
        expected: u64,
        update: HypothesisUpdate,
        survey: Option<ContentDigest>,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        let receipt = match survey {
            Some(source) => command(
                "harw.assistant.topic-survey/v1",
                scope,
                id,
                expected,
                &(source, &update),
            )?,
            None => command(
                "harw.assistant.topic-proposal/v1",
                scope,
                id,
                expected,
                &update,
            )?,
        };
        self.commit(id, expected, receipt, now, Reach::Open, |topic, at| {
            if topic.state != TopicState::Active {
                return Err(TopicRefusal::Refused("Das Forschungsthema ist pausiert."));
            }
            valid_reason(&update.reason)?;
            if !valid_work(&update.source_work) {
                return Err(TopicRefusal::Refused("Ungültiger Arbeitsbeleg."));
            }
            let previous = topic.surveys.get(update.hypothesis.as_str()).copied();
            let row = topic.hypothesis_mut(&update.hypothesis)?;
            // A different survey replaces an unreviewed suggestion. It can
            // never discharge an outstanding review of an owner decision.
            if !row.reviewed()
                && row
                    .proposal
                    .as_ref()
                    .is_some_and(|old| {
                        old.source_work != update.source_work || previous != survey
                    })
            {
                row.reopened = false;
            }
            row.proposal = Some(Proposal {
                status: update.status,
                reason: update.reason,
                source_work: update.source_work,
                at,
            });
            let key = update.hypothesis.as_str();
            if let Some(source) = survey {
                topic.surveys.insert(key.to_owned(), source);
            } else {
                topic.surveys.remove(key);
            }
            Ok(())
        })
    }

    /// Links have their own receipt, so earlier topic receipts stay valid.
    pub(super) fn link(
        &mut self,
        scope: AssistantScope,
        id: &WorkId,
        expected: u64,
        edit: LinkEdit,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        let receipt = command("harw.assistant.topic-link/v1", scope, id, expected, &edit)?;
        self.commit(id, expected, receipt, now, Reach::Open, |topic, _| {
            match edit {
                LinkEdit::Set {
                    target,
                    revision,
                    pin,
                } => link::set(&mut topic.links, target, revision, pin, false),
                LinkEdit::Remove { index } => link::remove(&mut topic.links, index),
                LinkEdit::RemoveNamed { index, .. } => index
                    .ok_or("Unbekannte Verknüpfung.")
                    .and_then(|index| link::remove(&mut topic.links, index)),
            }
            .map_err(TopicRefusal::Refused)
        })
    }

    fn commit(
        &mut self,
        id: &WorkId,
        expected: u64,
        receipt: ContentDigest,
        now: Timestamp,
        reach: Reach,
        edit: impl FnOnce(&mut ResearchTopic, Timestamp) -> Result<(), TopicRefusal>,
    ) -> Result<TopicReceipt, TopicRefusal> {
        let full = self.0.len() >= MAX_TOPICS;
        let stored = self.0.iter_mut().find(|topic| &topic.id == id);
        let current = stored.as_ref().map(|topic| topic.revision);
        let conflict = TopicRefusal::Conflict { current };
        let Some(revision) = expected.checked_add(1) else {
            return Err(conflict);
        };
        let mut next = match &stored {
            Some(topic) => {
                if topic
                    .receipts
                    .iter()
                    .any(|row| row.revision == revision && row.receipt == receipt)
                {
                    return Ok(TopicReceipt {
                        id: id.clone(),
                        revision,
                        receipt,
                        current_revision: topic.revision,
                        replay: true,
                    });
                }
                if topic.revision != expected {
                    return Err(conflict);
                }
                if topic.state == TopicState::Closed && reach != Reach::Any {
                    return Err(TopicRefusal::Refused(
                        "Das Forschungsthema ist geschlossen. Zuerst wieder öffnen.",
                    ));
                }
                ResearchTopic::clone(topic)
            }
            None => {
                if reach != Reach::Create || expected != 0 {
                    return Err(conflict);
                }
                if full {
                    return Err(TopicRefusal::Refused(
                        "Die Obergrenze der Forschungsthemen ist erreicht.",
                    ));
                }
                ResearchTopic::empty(id.clone(), now)
            }
        };
        // A clock that went back must not reorder the history.
        let at = now.max(next.updated_at);
        edit(&mut next, at)?;
        next.revision = revision;
        next.updated_at = at;
        if next.receipts.len() >= RECEIPTS {
            next.receipts.remove(0);
        }
        next.receipts.push(Receipt { revision, receipt });
        match stored {
            Some(topic) => *topic = next,
            None => self.0.push(next),
        }
        Ok(TopicReceipt {
            id: id.clone(),
            revision,
            receipt,
            current_revision: revision,
            replay: false,
        })
    }

    /// Mark references whose run was withdrawn or is gone and ask for a new
    /// review of the conclusions they supported. Lost evidence never comes
    /// back. Without a change no revision is raised.
    pub(super) fn settle(
        &mut self,
        now: Timestamp,
        state: impl Fn(&WorkId, &WorkId) -> Availability,
        lost_surveys: &std::collections::BTreeSet<ContentDigest>,
    ) {
        for topic in &mut self.0 {
            let mut changed = false;
            for row in &mut topic.hypotheses {
                if row.proposal.is_some()
                    && topic
                        .surveys
                        .get(row.id.as_str())
                        .is_some_and(|pin| lost_surveys.contains(pin))
                {
                    topic.surveys.remove(row.id.as_str());
                    row.proposal = None;
                    // Preserve every decision, history entry and outstanding
                    // owner review. Only an unreviewed suggestion's mark goes.
                    if !row.reviewed() {
                        row.reopened = false;
                    }
                    changed = true;
                }
            }
            for row in &mut topic.evidence {
                if row.state != Availability::Available {
                    continue;
                }
                let found = state(&row.schedule, &row.run);
                if found == Availability::Available {
                    continue;
                }
                changed = true;
                row.state = found;
                if found == Availability::Withdrawn {
                    row.url = None;
                }
                for hypothesis in &mut topic.hypotheses {
                    // A measured run and a survey are different sources,
                    // even if their work IDs happen to match. Flag changed
                    // context, retaining both the suggestion and the decision.
                    if row.hypothesis.as_ref() == Some(&hypothesis.id)
                        && (hypothesis.reviewed() || hypothesis.proposal.is_some())
                    {
                        hypothesis.reopened = true;
                    }
                }
            }
            if changed {
                topic.revision = topic.revision.saturating_add(1);
                topic.updated_at = now.max(topic.updated_at);
            }
        }
    }
}

fn command(
    domain: &str,
    scope: AssistantScope,
    id: &WorkId,
    expected: u64,
    change: &impl Serialize,
) -> Result<ContentDigest, TopicRefusal> {
    if !valid_id(id) {
        return Err(TopicRefusal::Refused("Ungültige Themen-ID."));
    }
    serde_json::to_vec(&(domain, scope, id, expected, change))
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| TopicRefusal::Refused("Der Änderungsbeleg ist nicht verfügbar."))
}

fn valid_reason(reason: &str) -> Result<(), TopicRefusal> {
    if valid_text(reason, REASON_BYTES, false) {
        Ok(())
    } else {
        Err(TopicRefusal::Refused(
            "Eine einzeilige Begründung bis 256 Bytes ist erforderlich.",
        ))
    }
}

/// Work IDs of the host also contain dots and colons.
pub(super) fn valid_work(id: &WorkId) -> bool {
    let name = id.as_str();
    (1..=192).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[cfg(test)]
mod tests;
