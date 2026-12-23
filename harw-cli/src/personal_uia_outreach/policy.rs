//! The owner selects an exact fact, route and audience. No job, correction,
//! delivery acknowledgement or model response can enqueue another opening.
//! Every kind of opening has its own switch and its own evidence, a [`Basis`].

use std::{cmp::Ordering, collections::BTreeSet, num::NonZeroU64};

use harw_ops::proactive::{
    ContactCandidate, ContactContext, ContactDecision, ContactKind, ContactMode, ContactPolicy,
    ContactScope, QuietHours,
};
use harw_protocol::uia::{
    ASSISTANT_CONTACT_MAX_HOURS, ASSISTANT_CONTACT_MIN_HOURS, AssistantContactKind,
    AssistantInstanceKey, is_personal_interaction_item_id,
};
use harw_session_host::{AssistantInteractionReceipt, HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId, ItemId, WorkId};
use jiff::{SignedDuration, Timestamp, civil::Time, tz::TimeZone};
use serde::{Deserialize, Serialize};

use super::{
    digest,
    inbox::ReadState,
    storage::{Journal, invalid},
};
use crate::personal_uia_memory::valid_fact_name;

pub(super) const CONVERSATION_GAP: SignedDuration = SignedDuration::from_secs(300);
const WEEK: SignedDuration = SignedDuration::from_hours(168);
const MAX_EVENTS: usize = 512;
const MAX_PENDING: usize = harw_protocol::uia::ASSISTANT_OUTREACH_MAX_CONTACTS;
const MAX_MUTED: usize = 128;
const MAX_TOPICS: usize = 32;
/// Weekly attempts of a proposal while the owner has set no limit.
const PROPOSAL_WEEKLY: u8 = 3;
/// A proposal never waits longer than a contact candidate may.
const MAX_PROPOSAL: SignedDuration = WEEK;
/// Pause between two searches for an occasion that found none.
const CONSIDER_AGAIN: SignedDuration = SignedDuration::from_hours(1);
const DAY: u16 = 24 * 60;

pub(super) fn minutes(time: Time) -> u16 {
    (time.hour() as u16) * 60 + time.minute() as u16
}

pub(super) fn clock(minute: u16) -> Result<Time, HostError> {
    let hour = i8::try_from(minute / 60).map_err(|_| invalid())?;
    Time::new(hour, (minute % 60) as i8, 0, 0).map_err(|_| invalid())
}

fn interval_valid(hours: u16) -> bool {
    (ASSISTANT_CONTACT_MIN_HOURS..=ASSISTANT_CONTACT_MAX_HOURS).contains(&hours)
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, clap::Args)]
#[serde(deny_unknown_fields)]
pub(super) struct Topic {
    /// An owner-selected hosted memory space.
    #[arg(long)]
    pub space: String,
    /// One low-risk owner-authored fact, independently approved for outreach.
    #[arg(long)]
    pub fact: String,
}

impl Topic {
    pub fn valid(&self) -> bool {
        valid_fact_name(&self.space) && valid_fact_name(&self.fact)
    }

    pub fn key(&self) -> Result<ContentDigest, HostError> {
        if !self.valid() {
            return Err(HostError::Protocol("Ungültiges Gesprächsthema.".into()));
        }
        digest(&("harw.personal-uia.topic/v1", self))
    }
}

/// Local quiet window. It may span midnight.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Quiet {
    pub zone: String,
    pub from: Time,
    pub until: Time,
}

impl Quiet {
    fn valid(&self) -> bool {
        self.zone.len() <= 96
            && !self.zone.is_empty()
            && self.from != self.until
            && [self.from, self.until]
                .into_iter()
                .all(|time| time.second() == 0 && time.subsec_nanosecond() == 0)
    }

    fn zone(&self) -> Result<TimeZone, HostError> {
        TimeZone::get(&self.zone)
            .map_err(|_| HostError::Protocol("Unbekannte IANA-Zeitzone.".into()))
    }

    // Convert the actual instant to local time. Repeated local minutes are
    // both quiet, and a skipped minute never forces catch-up after a DST gap.
    fn contains(&self, now: Timestamp) -> Result<bool, HostError> {
        let local = self.zone()?.to_datetime(now).time();
        Ok(if self.from < self.until {
            (self.from..self.until).contains(&local)
        } else {
            local >= self.from || local < self.until
        })
    }

    /// Stop at the next quiet boundary or within one minute at the latest.
    fn write_deadline(&self, now: Timestamp) -> Result<Timestamp, HostError> {
        if self.contains(now)? {
            return Err(HostError::Revoked);
        }
        let next = Timestamp::from_second((now.as_second().div_euclid(60) + 1) * 60)
            .map_err(|_| HostError::Revoked)?;
        let latest = now
            .checked_add(SignedDuration::from_secs(60))
            .map_err(|_| HostError::Revoked)?;
        Ok(if self.contains(next)? { next } else { latest })
    }

    /// Whether every quiet minute of `other` is also quiet here. Two zones
    /// are never comparable.
    fn covers(&self, other: &Self) -> bool {
        let span = |from: Time, until: Time| (minutes(until) + DAY - minutes(from)) % DAY;
        self.zone == other.zone
            && span(self.from, other.from) + span(other.from, other.until)
                <= span(self.from, self.until)
    }
}

/// The rule behind a contact that no single approval covers.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Rule {
    Personal,
    ResearchInitiative,
}

/// The reason for one opening. Each has its own switch.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub(super) enum OutreachKind {
    /// A question about one remembered topic.
    #[default]
    TopicQuestion,
    /// One further question after an answered opening.
    FollowUp,
    /// A possible link between two remembered topics.
    Connection,
    /// A changed source of a reviewed check. The research switch controls it.
    ResearchFinding,
    /// One optional small idea about a remembered topic.
    Suggestion,
    /// The recorded result of a reviewed reflection.
    ReflectionSummary,
}

impl OutreachKind {
    pub fn contact(self) -> ContactKind {
        match self {
            Self::ResearchFinding => ContactKind::ResearchFinding,
            Self::TopicQuestion
            | Self::FollowUp
            | Self::Connection
            | Self::Suggestion
            | Self::ReflectionSummary => ContactKind::PersonalConversation,
        }
    }

    pub fn wire(self) -> AssistantContactKind {
        match self {
            Self::TopicQuestion => AssistantContactKind::TopicQuestion,
            Self::FollowUp => AssistantContactKind::FollowUp,
            Self::Connection => AssistantContactKind::Connection,
            Self::ResearchFinding => AssistantContactKind::ResearchFinding,
            Self::Suggestion => AssistantContactKind::Suggestion,
            Self::ReflectionSummary => AssistantContactKind::ReflectionSummary,
        }
    }
}

/// The evidence of one opening besides its topic. Only IDs, revisions and
/// digests, never prose or a URL.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Basis {
    // The braces make serde refuse unknown fields here as well.
    TopicQuestion {},
    Suggestion {},
    FollowUp {
        /// Occurrence of the published opening that the owner answered.
        previous: ContentDigest,
    },
    Connection {
        other: Topic,
        fact_revision: u64,
        fact_digest: ContentDigest,
        fact_grant_revision: NonZeroU64,
    },
    ResearchFinding {
        schedule: WorkId,
        work: WorkId,
        evidence: ContentDigest,
    },
    ReflectionSummary {
        schedule: WorkId,
        work: WorkId,
        evidence: ContentDigest,
    },
}

impl Default for Basis {
    fn default() -> Self {
        Self::TopicQuestion {}
    }
}

impl Basis {
    pub fn kind(&self) -> OutreachKind {
        match self {
            Self::TopicQuestion {} => OutreachKind::TopicQuestion,
            Self::Suggestion {} => OutreachKind::Suggestion,
            Self::FollowUp { .. } => OutreachKind::FollowUp,
            Self::Connection { .. } => OutreachKind::Connection,
            Self::ResearchFinding { .. } => OutreachKind::ResearchFinding,
            Self::ReflectionSummary { .. } => OutreachKind::ReflectionSummary,
        }
    }

    /// The second topic. It needs the same rights as the first one.
    pub fn other(&self) -> Option<&Topic> {
        match self {
            Self::Connection { other, .. } => Some(other),
            _ => None,
        }
    }

    fn is_topic_question(&self) -> bool {
        matches!(self, Self::TopicQuestion {})
    }

    /// The same reason always gives the same occurrence, so it is used once.
    pub fn occurrence(&self, authorization: &Authorization) -> Result<ContentDigest, HostError> {
        let instance = authorization.instance;
        match self {
            // Unchanged, or a fact asked about before would be asked again.
            Self::TopicQuestion {} => authorization.occurrence(),
            Self::Suggestion {} => digest(&(
                "harw.personal-uia.suggestion-opening/v1",
                instance,
                &authorization.topic,
                authorization.fact_revision,
                authorization.fact_digest,
            )),
            // An edited fact is no reason for a second follow-up.
            Self::FollowUp { previous } => {
                digest(&("harw.personal-uia.follow-up-opening/v1", instance, previous))
            }
            Self::Connection {
                other,
                fact_revision,
                fact_digest,
                ..
            } => {
                let own = &authorization.topic;
                let mut pair = [
                    (
                        own.key()?,
                        own,
                        authorization.fact_revision,
                        authorization.fact_digest,
                    ),
                    (other.key()?, other, *fact_revision, *fact_digest),
                ];
                pair.sort_by_key(|(key, ..)| *key);
                let [a, b] = pair.map(|(_, topic, revision, fact)| (topic, revision, fact));
                digest(&("harw.personal-uia.connection-opening/v1", instance, a, b))
            }
            // Without the topic, so one result is told only once.
            Self::ResearchFinding { schedule, work, .. }
            | Self::ReflectionSummary { schedule, work, .. } => digest(&(
                "harw.personal-uia.recorded-opening/v1",
                instance,
                schedule,
                work,
            )),
        }
    }

    /// Whether this reason fits its rule. Stored rows from before the kinds
    /// existed are topic questions under any rule.
    fn valid(&self, authorization: &Authorization, rule: Option<Rule>) -> bool {
        match self {
            Self::TopicQuestion {} => true,
            Self::ResearchFinding { .. } => rule == Some(Rule::ResearchInitiative),
            Self::Connection { other, .. } => {
                rule == Some(Rule::Personal) && other.valid() && *other != authorization.topic
            }
            Self::Suggestion {} | Self::FollowUp { .. } | Self::ReflectionSummary { .. } => {
                rule == Some(Rule::Personal)
            }
        }
    }
}

/// A topic the assistant may choose itself. The separate outreach right for
/// the exact fact revision is still checked for each contact.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AllowedTopic {
    pub topic: Topic,
    pub device: DeviceId,
    pub owner: ContentDigest,
}

/// Standing choice of the owner. Its limits also bind every single approval.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Standing {
    pub personal: bool,
    #[serde(default)]
    pub research_initiative: bool,
    pub interval_hours: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_limit: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet: Option<Quiet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<AllowedTopic>,
    /// The kinds of the personal mode. None allows only the topic question. A
    /// research finding is never listed, because it has its own switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<BTreeSet<OutreachKind>>,
    /// Last search for an occasion that found none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub considered_at: Option<Timestamp>,
}

impl Default for Standing {
    fn default() -> Self {
        Self {
            personal: false,
            research_initiative: false,
            interval_hours: ASSISTANT_CONTACT_MIN_HOURS,
            weekly_limit: None,
            quiet: None,
            topics: Vec::new(),
            kinds: None,
            considered_at: None,
        }
    }
}

impl Standing {
    fn valid(&self) -> bool {
        interval_valid(self.interval_hours)
            && self
                .weekly_limit
                .is_none_or(|limit| (1..=7).contains(&limit))
            && self.quiet.as_ref().is_none_or(Quiet::valid)
            && (self.quiet.is_some() || !(self.personal || self.research_initiative))
            && self
                .kinds
                .as_ref()
                .is_none_or(|kinds| !kinds.contains(&OutreachKind::ResearchFinding))
            && self.topics.len() <= MAX_TOPICS
            && self.topics.iter().enumerate().all(|(index, row)| {
                row.topic.valid()
                    && !self.topics[..index]
                        .iter()
                        .any(|other| other.topic == row.topic)
            })
    }

    /// The switch of one kind. Whether the mode allows it is checked apart.
    pub fn allows(&self, kind: OutreachKind) -> bool {
        match (kind, &self.kinds) {
            (OutreachKind::ResearchFinding, _) => self.research_initiative,
            (_, Some(kinds)) => kinds.contains(&kind),
            (_, None) => kind == OutreachKind::TopicQuestion,
        }
    }

    /// Only the topic question is stored as None, as before the kinds existed.
    fn set_kinds(&mut self, kinds: BTreeSet<OutreachKind>) {
        let plain = kinds.len() == 1 && kinds.contains(&OutreachKind::TopicQuestion);
        self.kinds = (!plain).then_some(kinds);
    }
}

/// One change of the standing choice, for every way to make it.
pub(super) enum Update {
    Mode(ContactMode),
    Research(bool),
    /// One kind of opening. A research finding means the research switch.
    Kind(OutreachKind, bool),
    Interval(u16),
    Weekly(Option<u8>),
    Quiet(Option<Quiet>),
    Mute(Topic),
    /// The key of a muted topic. No dropped contact comes back.
    Unmute(ContentDigest),
    /// Never replaces the row of another device, unlike [`Outbox::allow`].
    Allow(AllowedTopic),
    /// Withdraws the row and what was queued because of it.
    Disallow(Topic),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Unchanged,
    Reduces,
    Raises,
    /// Invalid, or a step before it is missing.
    Refused,
}

/// Result of several updates that belong to one review.
#[derive(Default)]
pub(super) struct Revision {
    pub changed: bool,
    pub raises: bool,
    pub withdrawn: u16,
}

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Timing {
    pub zone: String,
    pub quiet_from: Time,
    pub quiet_until: Time,
    pub interval_hours: u16,
    pub weekly_limit: u8,
    pub not_before: Option<Timestamp>,
    pub expires_at: Timestamp,
}

impl Timing {
    fn window(&self) -> Quiet {
        Quiet {
            zone: self.zone.clone(),
            from: self.quiet_from,
            until: self.quiet_until,
        }
    }

    pub fn valid(&self) -> bool {
        self.window().valid()
            && interval_valid(self.interval_hours)
            && (1..=7).contains(&self.weekly_limit)
            && self.not_before.is_none_or(|start| start < self.expires_at)
    }

    pub fn validate_new(&self, now: Timestamp, grant_expiry: Timestamp) -> Result<(), HostError> {
        if !self.valid() || self.expires_at <= now || self.expires_at > grant_expiry {
            return Err(HostError::Denied(
                "Prüfe Ruhezeit, Intervall und Ablauf. Die Freigabe endet spätestens mit der Gerätefreigabe oder der ersten Quellfreigabe.".into()
            ));
        }
        self.window().zone().map(|_| ())
    }

    pub fn quiet(&self, now: Timestamp) -> Result<bool, HostError> {
        self.window().contains(now)
    }

    /// The transcript writer checks this deadline after locking the file.
    pub fn write_deadline(&self, now: Timestamp) -> Result<Timestamp, HostError> {
        Ok(self.window().write_deadline(now)?.min(self.expires_at))
    }
}

/// No prose from a source or model is retained alongside the evidence.
#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Authorization {
    pub topic: Topic,
    pub device: DeviceId,
    pub owner: ContentDigest,
    pub instance: ContentDigest,
    pub send_revision: NonZeroU64,
    pub send_expires_at: Timestamp,
    pub catalog: ContentDigest,
    pub definition_revision: NonZeroU64,
    pub config_revision: NonZeroU64,
    pub processor: String,
    pub persona_revision: u64,
    pub persona_digest: ContentDigest,
    pub persona_grant_revision: NonZeroU64,
    pub fact_revision: u64,
    pub fact_digest: ContentDigest,
    pub fact_grant_revision: NonZeroU64,
    pub expires_at: Timestamp,
}

impl Authorization {
    pub fn occurrence(&self) -> Result<ContentDigest, HostError> {
        // A regrant, model change, another device or another policy revision
        // does not turn the same topic into a fresh reason to contact the user.
        digest(&(
            "harw.personal-uia.remembered-opening/v1",
            self.instance,
            &self.topic,
            self.fact_revision,
            self.fact_digest,
        ))
    }

    fn scope(&self) -> Result<ContactScope, HostError> {
        Ok(ContactScope {
            tenant: digest(&("harw.personal-uia.contact-tenant/v1", &self.owner))?.to_string(),
            assistant: self.instance.to_string(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Suppression {
    Expired,
    Withdrawn,
    Muted,
    Paused,
    Stopped,
    NoOpening,
    /// The model answered, but the text failed the check of its kind.
    OutputRejected,
    ConversationChanged,
    AlreadyPublished,
    Unanswered,
    AuthorizationChanged,
    Uncertain,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum State {
    Queued,
    Composing {
        epoch: NonZeroU64,
    },
    Publishing {
        epoch: NonZeroU64,
        text_digest: ContentDigest,
    },
    Published {
        receipt: AssistantInteractionReceipt,
    },
    Suppressed {
        reason: Suppression,
    },
}

impl State {
    pub fn cancellable(&self) -> bool {
        matches!(self, Self::Queued | Self::Composing { .. })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Opening {
    pub occurrence: ContentDigest,
    pub policy_revision: u64,
    pub created_at: Timestamp,
    pub timing: Timing,
    pub authorization: Authorization,
    pub state: State,
    pub attempted_at: Option<Timestamp>,
    pub delivery: ReadState,
    /// None is a single approval by the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<Rule>,
    #[serde(default, skip_serializing_if = "Basis::is_topic_question")]
    pub basis: Basis,
}

impl Opening {
    /// A row without a stored kind under the research rule reads as a finding.
    pub fn kind(&self) -> OutreachKind {
        if self.basis.is_topic_question() && self.rule == Some(Rule::ResearchInitiative) {
            OutreachKind::ResearchFinding
        } else {
            self.basis.kind()
        }
    }

    pub fn suppress(&mut self, reason: Suppression) {
        if self.state.cancellable() {
            self.state = State::Suppressed { reason };
        }
    }

    pub fn expired(&self, now: Timestamp) -> bool {
        now >= self.timing.expires_at
    }

    pub fn in_flight(&self) -> bool {
        matches!(
            self.state,
            State::Composing { .. } | State::Publishing { .. }
        )
    }

    pub fn reconcile(
        &mut self,
        record: &PersonalUiaRecord,
        found: Option<AssistantInteractionReceipt>,
    ) -> Result<(), HostError> {
        let State::Publishing { text_digest, .. } = self.state else {
            return Err(HostError::Revoked);
        };
        if digest(&record.instance)? != self.authorization.instance || !record.is_active() {
            return Err(HostError::Revoked);
        }
        let expected = AssistantInteractionReceipt::event_id(record, self.occurrence)?;
        self.state = match found {
            Some(receipt)
                if receipt.id == expected
                    && receipt.text_digest == text_digest
                    && self
                        .attempted_at
                        .is_some_and(|at| at <= receipt.recorded_at)
                    && receipt.recorded_at < self.timing.expires_at =>
            {
                State::Published { receipt }
            }
            Some(_) => return Err(HostError::Revoked),
            None => State::Suppressed {
                reason: Suppression::Uncertain,
            },
        };
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outbox {
    pub revision: u64,
    pub enabled: bool,
    pub paused_until: Option<Timestamp>,
    pub muted: BTreeSet<ContentDigest>,
    pub events: Vec<Opening>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sharing: Vec<super::remote::Share>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<Standing>,
}

impl Journal for Outbox {
    const PURPOSE: &'static str = "outreach";
    const FILE: &'static str = "outreach-v1.sealed";
    const LOCK: &'static str = ".outreach.lock";

    fn valid_for(&self, instance: &AssistantInstanceKey) -> bool {
        self.valid()
            && digest(instance).is_ok_and(|scope| {
                self.events
                    .iter()
                    .all(|event| event.authorization.instance == scope)
            })
    }

    fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        let mut receipts = BTreeSet::new();
        let mut positions = BTreeSet::new();
        super::remote::valid_shares(&self.sharing, self.revision)
            && self.standing.as_ref().is_none_or(|standing| {
                standing.valid()
                    && (self.enabled || !(standing.personal || standing.research_initiative))
            })
            && self.muted.len() <= MAX_MUTED
            && self.events.len() <= MAX_EVENTS
            && self.events.iter().filter(|e| e.state.cancellable()).count() <= MAX_PENDING
            && self.events.iter().filter(|e| e.in_flight()).count() <= 1
            && self.events.iter().all(|event| {
                event.authorization.topic.valid()
                    && event.timing.valid()
                    && event.timing.expires_at <= event.authorization.expires_at
                    && event.timing.expires_at <= event.authorization.send_expires_at
                    && event.timing.expires_at > event.created_at
                    && (event.rule.is_none()
                        || event.timing.expires_at.duration_since(event.created_at) <= MAX_PROPOSAL)
                    && event.policy_revision > 0
                    && event.policy_revision <= self.revision
                    && ids.insert(event.occurrence)
                    && event.basis.valid(&event.authorization, event.rule)
                    && event.basis.occurrence(&event.authorization).ok() == Some(event.occurrence)
                    && event.attempted_at.is_none_or(|at| {
                        at >= event.created_at
                            && at < event.timing.expires_at
                            && !matches!(event.state, State::Queued)
                    })
                    && (event.attempted_at.is_some()
                        || matches!(event.state, State::Queued | State::Suppressed { .. }))
                    && match &event.state {
                        State::Published { receipt } => {
                            is_personal_interaction_item_id(&receipt.id)
                                && event
                                    .attempted_at
                                    .is_some_and(|at| at <= receipt.recorded_at)
                                && receipt.recorded_at < event.timing.expires_at
                                && receipts.insert(receipt.id.as_str())
                                && positions.insert(receipt.sequence)
                        }
                        _ => event.delivery.is_empty(),
                    }
                    && event.delivery.valid()
            })
    }
}

impl Outbox {
    /// Called only with an exclusive worker claim. A lost provider response
    /// consumes the original opportunity and must never be retried.
    pub fn recover(&mut self, now: Timestamp) -> bool {
        let mut changed = false;
        for event in &mut self.events {
            if matches!(event.state, State::Composing { .. }) {
                event.suppress(Suppression::Uncertain);
                changed = true;
            } else if matches!(event.state, State::Queued) && event.expired(now) {
                event.suppress(Suppression::Expired);
                changed = true;
            }
        }
        changed
    }

    pub fn advance(&mut self) -> Result<(), HostError> {
        self.revision = self.revision.checked_add(1).ok_or_else(invalid)?;
        Ok(())
    }

    /// One reviewed single approval. It turns contact on, but never the
    /// personal initiative or the research switch.
    pub fn issue(
        &mut self,
        authorization: Authorization,
        timing: Timing,
        now: Timestamp,
    ) -> Result<ContentDigest, HostError> {
        let revision = self.revision.checked_add(1).ok_or_else(invalid)?;
        let occurrence = self.push(authorization, Basis::default(), timing, None, revision, now)?;
        self.revision = revision;
        self.enabled = true;
        Ok(occurrence)
    }

    fn push(
        &mut self,
        authorization: Authorization,
        basis: Basis,
        timing: Timing,
        rule: Option<Rule>,
        revision: u64,
        now: Timestamp,
    ) -> Result<ContentDigest, HostError> {
        timing.validate_new(
            now,
            authorization.expires_at.min(authorization.send_expires_at),
        )?;
        let occurrence = basis.occurrence(&authorization)?;
        let mut muted = self.muted.contains(&authorization.topic.key()?);
        if let Some(other) = basis.other() {
            muted |= self.muted.contains(&other.key()?);
        }
        if muted {
            return Err(HostError::Denied(
                "Dieses Gesprächsthema ist stummgeschaltet.".into(),
            ));
        }
        if self.events.iter().any(|e| e.occurrence == occurrence) {
            return Err(HostError::Denied(
                "Diese Faktrevision wurde bereits berücksichtigt.".into(),
            ));
        }
        if self.events.len() >= MAX_EVENTS
            || self.events.iter().filter(|e| e.state.cancellable()).count() >= MAX_PENDING
        {
            return Err(HostError::Busy(
                "Die Liste der Gesprächsanlässe ist voll.".into(),
            ));
        }
        if revision == 0 {
            return Err(invalid());
        }
        self.events.push(Opening {
            occurrence,
            policy_revision: revision,
            timing,
            created_at: now,
            authorization,
            state: State::Queued,
            attempted_at: None,
            delivery: ReadState::default(),
            rule,
            basis,
        });
        Ok(occurrence)
    }

    /// Queue a contact that only the standing choice allows. This neither
    /// changes the choice nor sends anything. The caller stores the result.
    pub fn propose_for(
        &mut self,
        candidate: &ContactCandidate,
        basis: &Basis,
        authorization: &Authorization,
        horizon_free: bool,
        now: Timestamp,
    ) -> Result<ContactDecision, HostError> {
        let rule = match candidate.kind {
            ContactKind::PersonalConversation => Rule::Personal,
            ContactKind::ResearchFinding => Rule::ResearchInitiative,
            ContactKind::AgreedFollowUp => return Ok(ContactDecision::SourceNotAuthorized),
        };
        if candidate.profile_binding != authorization.instance
            || candidate.scope != authorization.scope()?
            || candidate.definition != authorization.catalog
            || u64::from(candidate.revision) != self.revision
        {
            return Ok(ContactDecision::StaleScopeOrPolicy);
        }
        // This also ties the kind of the candidate to the evidence.
        if !basis.valid(authorization, Some(rule)) {
            return Ok(ContactDecision::SourceNotAuthorized);
        }
        let occurrence = basis.occurrence(authorization)?;
        if candidate.source != authorization.fact_digest
            || candidate.topic != authorization.topic.key()?.to_string()
            || candidate.dedup_key != occurrence
        {
            return Ok(ContactDecision::SourceNotAuthorized);
        }
        if self.events.iter().any(|row| row.occurrence == occurrence) {
            return Ok(ContactDecision::Duplicate);
        }
        let Some(standing) = self.standing.as_ref() else {
            return Ok(ContactDecision::Disabled);
        };
        let Some(quiet) = standing.quiet.clone() else {
            return Ok(ContactDecision::Disabled);
        };
        if rule == Rule::Personal && !standing.allows(basis.kind()) {
            return Ok(ContactDecision::Disabled);
        }
        if !self.partner_allowed(basis, authorization)? {
            return Ok(ContactDecision::ExcludedTopic);
        }
        let interval_hours = standing.interval_hours;
        let weekly_limit = standing.weekly_limit.unwrap_or(PROPOSAL_WEEKLY);
        let decision = self.judge(candidate, authorization, interval_hours, horizon_free, now)?;
        if decision != ContactDecision::Eligible {
            return Ok(decision);
        }
        if !self.budget(None, interval_hours, weekly_limit, now) {
            return Ok(ContactDecision::Cooldown);
        }
        let timing = Timing {
            zone: quiet.zone,
            quiet_from: quiet.from,
            quiet_until: quiet.until,
            interval_hours,
            weekly_limit,
            not_before: None,
            expires_at: candidate
                .expires_at
                .min(authorization.expires_at)
                .min(authorization.send_expires_at),
        };
        self.push(
            authorization.clone(),
            basis.clone(),
            timing,
            Some(rule),
            self.revision,
            now,
        )?;
        Ok(ContactDecision::Eligible)
    }

    /// An occasion from exactly this evidence under the current policy. It
    /// ends with the evidence, at `until`.
    pub fn candidate_for(
        &self,
        authorization: &Authorization,
        basis: &Basis,
        until: Timestamp,
        now: Timestamp,
    ) -> Result<ContactCandidate, HostError> {
        let latest = now.checked_add(MAX_PROPOSAL).map_err(|_| invalid())?;
        let term = (now, now, latest.min(until));
        self.project(authorization, basis, basis.kind().contact(), term)
    }

    /// [`Self::candidate_for`] a topic question, also under the research rule.
    #[cfg(test)]
    pub fn candidate(
        &self,
        authorization: &Authorization,
        kind: ContactKind,
        now: Timestamp,
    ) -> Result<ContactCandidate, HostError> {
        let latest = now.checked_add(MAX_PROPOSAL).map_err(|_| invalid())?;
        self.project(authorization, &Basis::default(), kind, (now, now, latest))
    }

    /// [`Self::propose_for`] a topic question.
    #[cfg(test)]
    pub fn propose(
        &mut self,
        candidate: &ContactCandidate,
        authorization: &Authorization,
        horizon_free: bool,
        now: Timestamp,
    ) -> Result<ContactDecision, HostError> {
        self.propose_for(
            candidate,
            &Basis::default(),
            authorization,
            horizon_free,
            now,
        )
    }

    /// `term` is proposed at, not before and expires at.
    fn project(
        &self,
        authorization: &Authorization,
        basis: &Basis,
        kind: ContactKind,
        term: (Timestamp, Timestamp, Timestamp),
    ) -> Result<ContactCandidate, HostError> {
        let (proposed_at, not_before, expires_at) = term;
        Ok(ContactCandidate {
            profile_binding: authorization.instance,
            scope: authorization.scope()?,
            kind,
            source: authorization.fact_digest,
            dedup_key: basis.occurrence(authorization)?,
            revision: u32::try_from(self.revision).map_err(|_| invalid())?,
            definition: authorization.catalog,
            topic: authorization.topic.key()?.to_string(),
            proposed_at,
            not_before,
            expires_at,
            causal_depth: u8::from(basis.kind() == OutreachKind::FollowUp),
        })
    }

    /// Whether the second topic is still a standing one of the same device.
    /// True for a reason with only one topic.
    fn partner_allowed(
        &self,
        basis: &Basis,
        authorization: &Authorization,
    ) -> Result<bool, HostError> {
        let Some(other) = basis.other() else {
            return Ok(true);
        };
        Ok(!self.muted.contains(&other.key()?)
            && self
                .standing
                .iter()
                .flat_map(|standing| &standing.topics)
                .any(|row| {
                    row.topic == *other
                        && row.device == authorization.device
                        && row.owner == authorization.owner
                }))
    }

    /// Whether the mode and the switch of this kind are both on.
    pub fn open_to(&self, kind: OutreachKind) -> bool {
        self.enabled
            && self.standing.as_ref().is_some_and(|standing| {
                standing.allows(kind)
                    && (standing.personal || kind == OutreachKind::ResearchFinding)
            })
    }

    /// The one policy check of a stored contact, before its admission and
    /// again directly before its publication.
    pub fn assess(
        &self,
        event: &Opening,
        horizon_free: bool,
        now: Timestamp,
    ) -> Result<ContactDecision, HostError> {
        let end = event.timing.expires_at;
        if now >= end {
            return Ok(ContactDecision::Expired);
        }
        let (kind, term) = match event.rule {
            // The approval can stand until revoked. Only the candidate made
            // from it for this check is short-lived.
            None => {
                let latest = now.checked_add(MAX_PROPOSAL).map_err(|_| invalid())?;
                let start = event.timing.not_before.map_or(now, |start| start.max(now));
                if start >= latest {
                    return Ok(ContactDecision::TooEarly);
                }
                (ContactKind::AgreedFollowUp, (now, start, end.min(latest)))
            }
            Some(rule) => (
                match rule {
                    Rule::Personal => ContactKind::PersonalConversation,
                    Rule::ResearchInitiative => ContactKind::ResearchFinding,
                },
                (event.created_at, event.created_at, end),
            ),
        };
        if !self.partner_allowed(&event.basis, &event.authorization)? {
            return Ok(ContactDecision::ExcludedTopic);
        }
        let candidate = self.project(&event.authorization, &event.basis, kind, term)?;
        self.judge(
            &candidate,
            &event.authorization,
            event.timing.interval_hours,
            horizon_free,
            now,
        )
    }

    /// Project the stored policy for one candidate. The outbox allows more
    /// muted topics and longer approvals than the policy of `harw-ops`.
    fn judge(
        &self,
        candidate: &ContactCandidate,
        authorization: &Authorization,
        interval_hours: u16,
        horizon_free: bool,
        now: Timestamp,
    ) -> Result<ContactDecision, HostError> {
        let standing = self.standing.clone().unwrap_or_default();
        let key = authorization.topic.key()?;
        // A single approval is itself the permission for its topic.
        let agreed = candidate.kind == ContactKind::AgreedFollowUp;
        let allowed = agreed
            || standing
                .topics
                .iter()
                .any(|row| row.topic == authorization.topic && row.owner == authorization.owner);
        let hours = interval_hours.max(standing.interval_hours);
        let scope = authorization.scope()?;
        let policy = ContactPolicy {
            mode: self.mode(),
            research_initiative: standing.research_initiative,
            scope: Some(scope.clone()),
            allowed_topics: allowed.then(|| key.to_string()).into_iter().collect(),
            muted_topics: self
                .muted
                .contains(&key)
                .then(|| key.to_string())
                .into_iter()
                .collect(),
            quiet_hours: standing.quiet.map(|quiet| QuietHours {
                start_minute: minutes(quiet.from),
                end_minute: minutes(quiet.until),
                timezone: quiet.zone,
            }),
            pause_until: self.paused_until,
            min_interval_seconds: u32::from(hours) * 3600,
        };
        let context = ContactContext {
            scope: &scope,
            current_definition: authorization.catalog,
            authorized_source: Some(authorization.fact_digest),
            // The owner reviewed the topic as low-risk for this purpose.
            source_is_low_risk: true,
            follows_outgoing_contact: false,
            agreed_follow_up: agreed,
            seen_dedup_key: None,
            unanswered: !horizon_free,
            last_contact_at: self.attempts(Some(candidate.dedup_key)).max(),
            now,
        };
        let revision = u32::try_from(self.revision).map_err(|_| invalid())?;
        Ok(policy.assess(revision, candidate, &context))
    }

    pub fn index(&self, event: ContentDigest) -> Result<usize, HostError> {
        self.events
            .iter()
            .position(|row| row.occurrence == event)
            .ok_or(HostError::NotFound)
    }

    /// A later approval turns on follow-ups only. The limits stay. Additional
    /// kinds go, so that a later personal mode does not bring them back unseen.
    pub fn stop(&mut self) {
        self.enabled = false;
        if let Some(standing) = &mut self.standing {
            standing.personal = false;
            standing.research_initiative = false;
            if let Some(mut kinds) = standing.kinds.take() {
                kinds.retain(|kind| *kind == OutreachKind::TopicQuestion);
                standing.set_kinds(kinds);
            }
        }
        for event in &mut self.events {
            event.suppress(Suppression::Stopped);
        }
    }

    pub fn mode(&self) -> ContactMode {
        match &self.standing {
            _ if !self.enabled => ContactMode::Off,
            Some(standing) if standing.personal => ContactMode::Personal,
            _ => ContactMode::FollowUps,
        }
    }

    /// How one update relates to the stored choice. Everything that is not
    /// clearly a reduction raises.
    pub fn effect(&self, update: &Update) -> Effect {
        let standing = self.standing.clone().unwrap_or_default();
        let initiative = standing.personal || standing.research_initiative;
        match update {
            Update::Mode(next) => {
                let rank = |mode| match mode {
                    ContactMode::Off => 0,
                    ContactMode::FollowUps => 1,
                    ContactMode::Personal => 2,
                };
                match rank(*next).cmp(&rank(self.mode())) {
                    Ordering::Equal => Effect::Unchanged,
                    Ordering::Less => Effect::Reduces,
                    Ordering::Greater
                        if *next == ContactMode::Personal && standing.quiet.is_none() =>
                    {
                        Effect::Refused
                    }
                    Ordering::Greater => Effect::Raises,
                }
            }
            Update::Research(next) if *next == standing.research_initiative => Effect::Unchanged,
            Update::Research(false) => Effect::Reduces,
            Update::Research(true) if !self.enabled || standing.quiet.is_none() => Effect::Refused,
            Update::Research(true) => Effect::Raises,
            Update::Kind(OutreachKind::ResearchFinding, on) => self.effect(&Update::Research(*on)),
            Update::Kind(kind, on) if standing.allows(*kind) == *on => Effect::Unchanged,
            Update::Kind(_, false) => Effect::Reduces,
            // Without the personal mode this has no effect yet.
            Update::Kind(_, true) => Effect::Raises,
            Update::Interval(hours) => match hours.cmp(&standing.interval_hours) {
                _ if !interval_valid(*hours) => Effect::Refused,
                Ordering::Equal => Effect::Unchanged,
                Ordering::Greater => Effect::Reduces,
                Ordering::Less => Effect::Raises,
            },
            Update::Weekly(next) => match (standing.weekly_limit, *next) {
                (_, Some(limit)) if !(1..=7).contains(&limit) => Effect::Refused,
                (old, new) if old == new => Effect::Unchanged,
                (Some(old), Some(new)) if new < old => Effect::Reduces,
                // Without a limit a proposal still counts with its default.
                (None, Some(new)) if new <= PROPOSAL_WEEKLY => Effect::Reduces,
                _ => Effect::Raises,
            },
            Update::Quiet(next) => match (&standing.quiet, next) {
                (_, Some(new)) if !new.valid() || new.zone().is_err() => Effect::Refused,
                (old, new) if old == new => Effect::Unchanged,
                (_, None) if initiative => Effect::Refused,
                (None, _) => Effect::Reduces,
                (Some(old), Some(new)) if new.covers(old) => Effect::Reduces,
                _ => Effect::Raises,
            },
            Update::Mute(topic) => match topic.key() {
                Ok(key) if self.muted.contains(&key) => Effect::Unchanged,
                Ok(_) if self.muted.len() < MAX_MUTED => Effect::Reduces,
                _ => Effect::Refused,
            },
            Update::Unmute(key) if self.muted.contains(key) => Effect::Raises,
            Update::Unmute(_) => Effect::Unchanged,
            Update::Allow(row) => {
                if row
                    .topic
                    .key()
                    .map_or(true, |key| self.muted.contains(&key))
                {
                    return Effect::Refused;
                }
                match standing.topics.iter().find(|own| own.topic == row.topic) {
                    Some(own) if own == row => Effect::Unchanged,
                    None if standing.topics.len() < MAX_TOPICS => Effect::Raises,
                    _ => Effect::Refused,
                }
            }
            Update::Disallow(topic) if standing.topics.iter().any(|row| row.topic == *topic) => {
                Effect::Reduces
            }
            Update::Disallow(_) => Effect::Unchanged,
        }
    }

    fn refusal(&self, update: &Update) -> HostError {
        HostError::Denied(
            match update {
                Update::Mode(_) => {
                    "Lege zuerst Ruhezeiten mit --time-zone, --quiet-from und --quiet-until fest."
                }
                Update::Research(_) | Update::Kind(OutreachKind::ResearchFinding, _)
                    if !self.enabled =>
                {
                    "Schalte zuerst Anschlussfragen oder persönliche Initiative ein."
                }
                // The other kinds are never refused.
                Update::Research(_) | Update::Kind(..) => {
                    "Lege zuerst Ruhezeiten mit --time-zone, --quiet-from und --quiet-until fest."
                }
                Update::Interval(_) => "Der Mindestabstand beträgt 24 bis 720 Stunden.",
                Update::Weekly(_) => "Das Wochenlimit beträgt 1 bis 7.",
                Update::Quiet(None) => {
                    "Persönliche Initiative und eigene Recherche erfordern Ruhezeiten."
                }
                Update::Quiet(Some(_)) => {
                    "Prüfe die IANA-Zeitzone und die Ruhezeiten. Beginn und Ende müssen sich unterscheiden."
                }
                Update::Mute(_) => "Die Liste stummer Themen ist voll, oder das Thema ist ungültig.",
                Update::Unmute(_) => "Dieses Thema ist nicht stummgeschaltet.",
                Update::Allow(_) => {
                    "Das Thema ist stummgeschaltet oder über ein anderes Gerät erlaubt, oder die Liste der erlaubten Themen ist voll."
                }
                Update::Disallow(_) => "Dieses Thema ist nicht erlaubt.",
            }
            .into(),
        )
    }

    /// Apply the updates of one review in order. The caller advances the
    /// revision once and discards this state if the review is not confirmed.
    pub fn revise(&mut self, updates: Vec<Update>) -> Result<Revision, HostError> {
        let mut revision = Revision::default();
        for update in updates {
            match self.effect(&update) {
                Effect::Unchanged => continue,
                Effect::Refused => return Err(self.refusal(&update)),
                Effect::Reduces => {}
                Effect::Raises => revision.raises = true,
            }
            revision.changed = true;
            revision.withdrawn = revision.withdrawn.saturating_add(self.apply(update)?);
        }
        Ok(revision)
    }

    /// One change with its own revision. Returns the dropped contacts.
    pub fn change(&mut self, update: Update) -> Result<u16, HostError> {
        let revision = self.revise(vec![update])?;
        if revision.changed {
            self.advance()?;
        }
        Ok(revision.withdrawn)
    }

    fn apply(&mut self, update: Update) -> Result<u16, HostError> {
        let waiting = |events: &[Opening]| events.iter().filter(|e| e.state.cancellable()).count();
        let before = waiting(&self.events);
        match update {
            Update::Mode(ContactMode::Off) => self.stop(),
            Update::Mode(mode) => {
                let personal = mode == ContactMode::Personal;
                self.enabled = true;
                if let Some(standing) = &mut self.standing {
                    standing.personal = personal;
                }
                if !personal {
                    self.withdraw_rule(Rule::Personal);
                }
            }
            Update::Research(enabled) | Update::Kind(OutreachKind::ResearchFinding, enabled) => {
                if let Some(standing) = &mut self.standing {
                    standing.research_initiative = enabled;
                }
                if !enabled {
                    self.withdraw_rule(Rule::ResearchInitiative);
                }
            }
            Update::Kind(kind, enabled) => {
                let standing = self.standing_mut();
                let mut kinds = standing
                    .kinds
                    .take()
                    .unwrap_or_else(|| BTreeSet::from([OutreachKind::TopicQuestion]));
                if enabled {
                    kinds.insert(kind);
                } else {
                    kinds.remove(&kind);
                }
                standing.set_kinds(kinds);
                if !enabled {
                    for event in &mut self.events {
                        if event.rule.is_some() && event.basis.kind() == kind {
                            event.suppress(Suppression::Stopped);
                        }
                    }
                }
            }
            Update::Interval(hours) => self.standing_mut().interval_hours = hours,
            Update::Weekly(limit) => self.standing_mut().weekly_limit = limit,
            Update::Quiet(quiet) => self.standing_mut().quiet = quiet,
            Update::Mute(topic) => self.mute(&topic)?,
            Update::Unmute(key) => {
                self.muted.remove(&key);
            }
            Update::Allow(row) => self.allow(row)?,
            Update::Disallow(topic) => self.disallow(&topic),
        }
        if let Some(standing) = &mut self.standing {
            standing.considered_at = None;
        }
        u16::try_from(before - waiting(&self.events)).map_err(|_| invalid())
    }

    fn standing_mut(&mut self) -> &mut Standing {
        self.standing.get_or_insert_with(Standing::default)
    }

    fn withdraw_rule(&mut self, rule: Rule) {
        for event in &mut self.events {
            if event.rule == Some(rule) {
                event.suppress(Suppression::Stopped);
            }
        }
    }

    /// Let the assistant choose this topic itself. This turns nothing on.
    pub fn allow(&mut self, row: AllowedTopic) -> Result<(), HostError> {
        if self.muted.contains(&row.topic.key()?) {
            return Err(HostError::Denied(
                "Dieses Gesprächsthema ist stummgeschaltet.".into(),
            ));
        }
        let standing = self.standing_mut();
        standing.topics.retain(|other| other.topic != row.topic);
        if standing.topics.len() >= MAX_TOPICS {
            return Err(HostError::Busy(
                "Die Liste der erlaubten Themen ist voll.".into(),
            ));
        }
        standing.topics.push(row);
        standing.considered_at = None;
        Ok(())
    }

    /// Withdraw a standing topic and what was queued because of it. A single
    /// approval of the same topic stays.
    pub fn disallow(&mut self, topic: &Topic) {
        if let Some(standing) = &mut self.standing {
            standing.topics.retain(|row| &row.topic != topic);
            standing.considered_at = None;
        }
        for event in &mut self.events {
            if event.rule.is_some()
                && (&event.authorization.topic == topic || event.basis.other() == Some(topic))
            {
                event.suppress(Suppression::Withdrawn);
            }
        }
    }

    pub fn paused(&self, now: Timestamp) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    /// Whether a search for an unrequested occasion can succeed now. This reads
    /// only the journal, because the wake asks every few seconds.
    pub fn may_open(&self, now: Timestamp) -> Result<bool, HostError> {
        let Some(standing) = &self.standing else {
            return Ok(false);
        };
        let Some(quiet) = &standing.quiet else {
            return Ok(false);
        };
        let recent = standing.considered_at.is_some_and(|last| {
            // A clock set back must not block the search for long.
            last <= now && now.duration_since(last) < CONSIDER_AGAIN
        });
        // Research initiative needs contact at all, but not the personal mode.
        let chooses =
            self.mode() == ContactMode::Personal || (self.enabled && standing.research_initiative);
        if !chooses
            || recent
            || self.paused(now)
            || self.events.len() >= MAX_EVENTS
            || self
                .events
                .iter()
                .any(|e| e.in_flight() || e.state.cancellable())
            || quiet.contains(now)?
        {
            return Ok(false);
        }
        let weekly = standing.weekly_limit.unwrap_or(PROPOSAL_WEEKLY);
        if !self.budget(None, standing.interval_hours, weekly, now) {
            return Ok(false);
        }
        for row in &standing.topics {
            if !self.muted.contains(&row.topic.key()?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The search found no occasion. This is no change of the policy.
    pub fn considered(&mut self, now: Timestamp) {
        if let Some(standing) = &mut self.standing {
            standing.considered_at = Some(now);
        }
    }

    /// Last instant for the transcript write. The stricter window wins.
    pub fn write_deadline(&self, index: usize, now: Timestamp) -> Result<Timestamp, HostError> {
        let event = self.events.get(index).ok_or(HostError::NotFound)?;
        let deadline = event.timing.write_deadline(now)?;
        match self.standing.as_ref().and_then(|row| row.quiet.as_ref()) {
            Some(quiet) => Ok(deadline.min(quiet.write_deadline(now)?)),
            None => Ok(deadline),
        }
    }

    /// Times of the attempts other than `except`.
    fn attempts(&self, except: Option<ContentDigest>) -> impl Iterator<Item = Timestamp> + '_ {
        self.events
            .iter()
            .filter(move |row| Some(row.occurrence) != except)
            .filter_map(|row| {
                let at = row.attempted_at?;
                Some(match &row.state {
                    State::Published { receipt } => at.max(receipt.recorded_at),
                    _ => at,
                })
            })
    }

    /// Reserve budget before any model dispatch. A failure, crash, or silence
    /// never creates an opportunity to retry in the same day.
    fn budget(
        &self,
        except: Option<ContentDigest>,
        interval_hours: u16,
        weekly_limit: u8,
        now: Timestamp,
    ) -> bool {
        let interval = SignedDuration::from_hours(i64::from(interval_hours));
        let mut weekly = 0;
        for at in self.attempts(except) {
            let elapsed = now.duration_since(at);
            if elapsed < interval {
                return false;
            }
            if elapsed < WEEK {
                weekly += 1;
            }
        }
        weekly < usize::from(weekly_limit)
    }

    pub fn pause(&mut self, until: Timestamp) {
        self.paused_until = Some(until);
        for event in &mut self.events {
            if matches!(event.state, State::Composing { .. }) {
                event.suppress(Suppression::Paused);
            }
        }
    }

    pub fn mute(&mut self, topic: &Topic) -> Result<(), HostError> {
        let digest = topic.key()?;
        if self.muted.len() >= MAX_MUTED && !self.muted.contains(&digest) {
            return Err(HostError::Busy("Die Liste stummer Themen ist voll.".into()));
        }
        self.muted.insert(digest);
        for event in &mut self.events {
            if &event.authorization.topic == topic || event.basis.other() == Some(topic) {
                event.suppress(Suppression::Muted);
            }
        }
        Ok(())
    }

    /// Twice the standing interval, up to the longest one.
    pub fn slower(&self) -> u16 {
        self.standing
            .as_ref()
            .map_or(ASSISTANT_CONTACT_MIN_HOURS, |row| row.interval_hours)
            .saturating_mul(2)
            .min(ASSISTANT_CONTACT_MAX_HOURS)
    }

    /// The contact behind one published message.
    pub fn published(&self, item: &ItemId) -> Option<&Opening> {
        self.events.iter().find(|row| match &row.state {
            State::Published { receipt } => receipt.id == *item,
            _ => false,
        })
    }

    /// Whether an approval for this topic still stands. A contact that the
    /// assistant chose itself has only the standing one. Being muted or
    /// already published withdraws nothing.
    pub fn approval_stands(&self, key: ContentDigest, now: Timestamp) -> bool {
        let same = |topic: &Topic| topic.key().is_ok_and(|other| other == key);
        self.standing
            .iter()
            .flat_map(|standing| &standing.topics)
            .any(|row| same(&row.topic))
            || self.events.iter().any(|event| {
                event.rule.is_none()
                    && !event.expired(now)
                    && !matches!(
                        event.state,
                        State::Suppressed {
                            reason: Suppression::Withdrawn
                                | Suppression::Stopped
                                | Suppression::AuthorizationChanged
                                | Suppression::Expired,
                        }
                    )
                    && same(&event.authorization.topic)
            })
    }

    /// The standing limits bind single approvals too. The stricter one wins.
    pub fn permitted(&self, event: &Opening, now: Timestamp) -> Result<bool, HostError> {
        let standing = self.standing.clone().unwrap_or_default();
        let allowed = match event.rule {
            None => true,
            Some(Rule::Personal) => standing.personal && standing.allows(event.basis.kind()),
            Some(Rule::ResearchInitiative) => standing.research_initiative,
        };
        if !self.enabled
            || !allowed
            || !event.state.cancellable()
            || self.paused(now)
            || now < event.created_at
            || event.expired(now)
            || event.timing.not_before.is_some_and(|start| now < start)
            || self.muted.contains(&event.authorization.topic.key()?)
            || !self.partner_allowed(&event.basis, &event.authorization)?
            || event.timing.quiet(now)?
        {
            return Ok(false);
        }
        if let Some(quiet) = &standing.quiet
            && quiet.contains(now)?
        {
            return Ok(false);
        }
        let interval = event.timing.interval_hours.max(standing.interval_hours);
        let weekly = standing
            .weekly_limit
            .map_or(event.timing.weekly_limit, |limit| {
                limit.min(event.timing.weekly_limit)
            });
        Ok(self.budget(Some(event.occurrence), interval, weekly, now))
    }
}

#[cfg(test)]
mod feedback_tests {
    use super::super::tests::{approved, fixture, timing};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn queued(now: Timestamp) -> TestResult<Outbox> {
        let mut store = Outbox::default();
        store.issue(approved("sketch", now)?, timing(now)?, now)?;
        Ok(store)
    }

    #[test]
    fn less_often_doubles_the_interval_up_to_its_limit() -> TestResult {
        let mut store = Outbox::default();
        for (hours, slower) in [(24, 48), (48, 96), (500, 720), (720, 720)] {
            store.standing_mut().interval_hours = hours;
            assert_eq!(store.slower(), slower);
        }
        assert_eq!(Outbox::default().slower(), 48);
        let revision = store.revision;
        assert_eq!(
            store.effect(&Update::Interval(store.slower())),
            Effect::Unchanged
        );
        store.change(Update::Interval(store.slower()))?;
        assert_eq!(store.revision, revision);
        Ok(())
    }

    #[test]
    fn a_mute_drops_the_waiting_contact_and_an_unmute_revives_nothing() -> TestResult {
        let now: Timestamp = "2026-05-01T10:00:00Z".parse()?;
        let mut store = queued(now)?;
        let topic = store.events[0].authorization.topic.clone();
        let key = topic.key()?;
        let revision = store.revision;
        assert_eq!(store.effect(&Update::Unmute(key)), Effect::Unchanged);
        assert_eq!(store.effect(&Update::Mute(topic.clone())), Effect::Reduces);
        assert_eq!(store.change(Update::Mute(topic.clone()))?, 1);
        assert!(store.muted.contains(&key) && store.revision == revision + 1);
        assert_eq!(
            store.effect(&Update::Mute(topic.clone())),
            Effect::Unchanged
        );
        assert_eq!(store.change(Update::Mute(topic))?, 0);
        assert_eq!(store.revision, revision + 1);

        assert_eq!(store.effect(&Update::Unmute(key)), Effect::Raises);
        assert_eq!(store.change(Update::Unmute(key))?, 0);
        assert!(store.muted.is_empty() && store.valid());
        assert!(matches!(
            store.events[0].state,
            State::Suppressed {
                reason: Suppression::Muted
            }
        ));
        let invalid = Topic {
            space: String::new(),
            fact: String::new(),
        };
        assert_eq!(store.effect(&Update::Mute(invalid)), Effect::Refused);
        Ok(())
    }

    #[test]
    fn an_approval_stands_until_it_is_withdrawn_or_ends() -> TestResult {
        let now: Timestamp = "2026-05-01T10:00:00Z".parse()?;
        let mut store = queued(now)?;
        let authorization = store.events[0].authorization.clone();
        let key = authorization.topic.key()?;
        assert!(store.approval_stands(key, now));
        assert!(!store.approval_stands(ContentDigest::of(b"other"), now));
        let end = store.events[0].timing.expires_at;
        assert!(!store.approval_stands(key, end));

        for (reason, stands) in [
            (Suppression::Muted, true),
            (Suppression::Withdrawn, false),
            (Suppression::Stopped, false),
            (Suppression::AuthorizationChanged, false),
            (Suppression::Expired, false),
        ] {
            store.events[0].state = State::Suppressed { reason };
            assert_eq!(store.approval_stands(key, now), stands);
        }
        let (record, _) = fixture()?;
        let receipt = AssistantInteractionReceipt {
            id: AssistantInteractionReceipt::event_id(&record, store.events[0].occurrence)?,
            sequence: 4,
            recorded_at: now,
            text_digest: ContentDigest::of(b"a question?"),
        };
        let item = receipt.id.clone();
        assert!(store.published(&item).is_none());
        store.events[0].state = State::Published { receipt };
        assert!(store.published(&item).is_some() && store.approval_stands(key, now));

        // A contact by the standing choice has no approval of its own.
        store.events[0].rule = Some(Rule::Personal);
        assert!(!store.approval_stands(key, now));
        store.allow(AllowedTopic {
            topic: authorization.topic,
            device: authorization.device,
            owner: authorization.owner,
        })?;
        assert!(store.approval_stands(key, end));
        Ok(())
    }
}

#[cfg(test)]
mod kind_tests {
    use super::super::tests::{approved, timing};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn now() -> TestResult<Timestamp> {
        Ok("2026-05-01T10:00:00Z".parse()?)
    }

    fn allowed(authorization: &Authorization) -> AllowedTopic {
        AllowedTopic {
            topic: authorization.topic.clone(),
            device: authorization.device.clone(),
            owner: authorization.owner,
        }
    }

    /// The personal mode with the topics "sketch" and "garden".
    fn personal(now: Timestamp) -> TestResult<Outbox> {
        let mut store = Outbox::default();
        store.change(Update::Quiet(Some(Quiet {
            zone: "Europe/Berlin".into(),
            from: "22:00".parse()?,
            until: "08:00".parse()?,
        })))?;
        for fact in ["sketch", "garden"] {
            store.allow(allowed(&approved(fact, now)?))?;
        }
        store.change(Update::Mode(ContactMode::Personal))?;
        Ok(store)
    }

    #[test]
    fn a_reviewed_topic_never_replaces_the_row_of_another_device() -> TestResult {
        let now = now()?;
        let mut store = personal(now)?;
        let own = allowed(&approved("sketch", now)?);
        assert_eq!(store.effect(&Update::Allow(own.clone())), Effect::Unchanged);
        let mut other = own.clone();
        other.device = "tablet".try_into()?;
        assert_eq!(store.effect(&Update::Allow(other.clone())), Effect::Refused);
        assert!(store.change(Update::Allow(other)).is_err());

        let new = allowed(&approved("travel", now)?);
        store.change(Update::Mute(new.topic.clone()))?;
        assert_eq!(store.effect(&Update::Allow(new.clone())), Effect::Refused);
        store.change(Update::Unmute(new.topic.key()?))?;
        let revision = store.revision;
        assert_eq!(store.effect(&Update::Allow(new.clone())), Effect::Raises);
        assert_eq!(store.change(Update::Allow(new.clone()))?, 0);
        assert_eq!(store.revision, revision + 1);
        assert_eq!(store.change(Update::Allow(new))?, 0);
        assert_eq!(store.revision, revision + 1);

        let mut count = 0;
        while store.standing_mut().topics.len() < MAX_TOPICS {
            count += 1;
            store.allow(allowed(&approved(&format!("topic-{count}"), now)?))?;
        }
        let late = Update::Allow(allowed(&approved("late", now)?));
        assert_eq!(store.effect(&late), Effect::Refused);
        assert!(store.valid());
        Ok(())
    }

    #[test]
    fn a_withdrawn_topic_takes_its_waiting_message_along() -> TestResult {
        let now = now()?;
        let mut store = personal(now)?;
        let auth = approved("sketch", now)?;
        assert_eq!(
            offer(&mut store, &auth, &Basis::default(), now)?,
            ContactDecision::Eligible
        );
        // The journal has the same form as before this change existed.
        let stored = serde_json::to_value(&store)?;
        let mut store: Outbox = serde_json::from_value(stored.clone())?;
        assert_eq!(serde_json::to_value(&store)?, stored);

        let revision = store.revision;
        let withdraw = || Update::Disallow(auth.topic.clone());
        assert_eq!(store.effect(&withdraw()), Effect::Reduces);
        assert_eq!(store.change(withdraw())?, 1);
        assert_eq!(store.revision, revision + 1);
        assert!(matches!(
            store.events[0].state,
            State::Suppressed {
                reason: Suppression::Withdrawn
            }
        ));
        assert_eq!(store.effect(&withdraw()), Effect::Unchanged);
        assert_eq!(store.change(withdraw())?, 0);
        assert_eq!(store.revision, revision + 1);
        Ok(())
    }

    fn connection(other: &Authorization) -> Basis {
        Basis::Connection {
            other: other.topic.clone(),
            fact_revision: other.fact_revision,
            fact_digest: other.fact_digest,
            fact_grant_revision: other.fact_grant_revision,
        }
    }

    fn finding(work: &str) -> TestResult<Basis> {
        Ok(Basis::ResearchFinding {
            schedule: WorkId::try_from_str("check")?,
            work: WorkId::try_from_str(work)?,
            evidence: ContentDigest::of(b"evidence"),
        })
    }

    fn offer(
        store: &mut Outbox,
        authorization: &Authorization,
        basis: &Basis,
        now: Timestamp,
    ) -> TestResult<ContactDecision> {
        let until = authorization.expires_at;
        let candidate = store.candidate_for(authorization, basis, until, now)?;
        Ok(store.propose_for(&candidate, basis, authorization, true, now)?)
    }

    #[test]
    fn a_journal_from_before_the_kinds_is_written_back_unchanged() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let mut store = personal(now)?;
        assert_eq!(
            offer(&mut store, &auth, &Basis::default(), now)?,
            ContactDecision::Eligible
        );
        let old = serde_json::to_value(&store)?;
        assert!(old["standing"].get("kinds").is_none());
        assert!(old["events"][0].get("basis").is_none());
        let loaded: Outbox = serde_json::from_value(old.clone())?;
        assert!(loaded.valid() && loaded.events[0].kind() == OutreachKind::TopicQuestion);
        assert_eq!(loaded.events[0].occurrence, auth.occurrence()?);
        assert_eq!(serde_json::to_value(&loaded)?, old);
        let mut unknown = old;
        unknown["events"][0]["basis"] = serde_json::json!({"kind": "suggestion", "note": "x"});
        assert!(serde_json::from_value::<Outbox>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn every_kind_has_its_own_switch_and_only_the_topic_question_is_on() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let extra = [
            OutreachKind::FollowUp,
            OutreachKind::Connection,
            OutreachKind::Suggestion,
            OutreachKind::ReflectionSummary,
        ];
        let mut store = personal(now)?;
        assert!(store.open_to(OutreachKind::TopicQuestion));
        for kind in extra {
            assert!(!store.open_to(kind));
            assert_eq!(store.effect(&Update::Kind(kind, false)), Effect::Unchanged);
            assert_eq!(store.effect(&Update::Kind(kind, true)), Effect::Raises);
        }
        let suggestion = Basis::Suggestion {};
        assert_eq!(
            offer(&mut store, &auth, &suggestion, now)?,
            ContactDecision::Disabled
        );
        store.change(Update::Kind(OutreachKind::Suggestion, true))?;
        assert_eq!(
            offer(&mut store, &auth, &suggestion, now)?,
            ContactDecision::Eligible
        );
        assert!(store.valid() && store.permitted(&store.events[0], now)?);
        // Its own attempt is no cooldown for the second check.
        store.events[0].attempted_at = Some(now);
        store.events[0].state = State::Composing {
            epoch: NonZeroU64::MIN,
        };
        assert_eq!(
            store.assess(&store.events[0], true, now)?,
            ContactDecision::Eligible
        );
        assert_eq!(
            offer(&mut store, &auth, &suggestion, now)?,
            ContactDecision::Duplicate
        );
        let update = Update::Kind(OutreachKind::Suggestion, false);
        assert_eq!(store.effect(&update), Effect::Reduces);
        assert_eq!(store.change(update)?, 1);
        assert!(!store.events[0].state.cancellable());
        // Only the topic question is on again, as in an older journal.
        assert!(store.standing.as_ref().ok_or("standing")?.kinds.is_none());
        Ok(())
    }

    #[test]
    fn a_finding_has_only_the_research_switch() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let on = Update::Kind(OutreachKind::ResearchFinding, true);
        assert_eq!(Outbox::default().effect(&on), Effect::Refused);
        assert!(Outbox::default().change(on).is_err());

        let mut store = personal(now)?;
        // Findings need no personal mode.
        store.change(Update::Mode(ContactMode::FollowUps))?;
        assert!(!store.may_open(now)?);
        let basis = finding("run")?;
        assert_eq!(
            offer(&mut store, &auth, &basis, now)?,
            ContactDecision::SourceNotAuthorized
        );
        store.change(Update::Kind(OutreachKind::ResearchFinding, true))?;
        let standing = store.standing.as_ref().ok_or("standing")?;
        assert!(standing.research_initiative && standing.kinds.is_none());
        assert!(store.may_open(now)? && !store.open_to(OutreachKind::TopicQuestion));
        assert_ne!(
            offer(&mut store, &auth, &Basis::default(), now)?,
            ContactDecision::Eligible
        );
        assert_eq!(
            offer(&mut store, &auth, &basis, now)?,
            ContactDecision::Eligible
        );
        assert!(store.valid() && store.permitted(&store.events[0], now)?);
        assert_eq!(
            store.change(Update::Kind(OutreachKind::ResearchFinding, false))?,
            1
        );
        let mut listed = store.standing.clone().ok_or("standing")?;
        listed.kinds = Some(BTreeSet::from([OutreachKind::ResearchFinding]));
        assert!(!listed.valid());
        Ok(())
    }

    #[test]
    fn stopping_drops_every_additional_kind_and_keeps_a_disabled_topic_question() -> TestResult {
        let now = now()?;
        let mut store = personal(now)?;
        store.change(Update::Kind(OutreachKind::FollowUp, true))?;
        store.stop();
        store.change(Update::Mode(ContactMode::Personal))?;
        assert!(!store.open_to(OutreachKind::FollowUp));
        assert!(store.open_to(OutreachKind::TopicQuestion));

        store.change(Update::Kind(OutreachKind::TopicQuestion, false))?;
        store.stop();
        store.change(Update::Mode(ContactMode::Personal))?;
        assert!(!store.open_to(OutreachKind::TopicQuestion));
        assert_eq!(
            offer(
                &mut store,
                &approved("sketch", now)?,
                &Basis::default(),
                now
            )?,
            ContactDecision::Disabled
        );
        // A single approval does not depend on the kinds.
        store.issue(approved("sketch", now)?, timing(now)?, now)?;
        assert!(store.valid() && store.permitted(&store.events[0], now)?);
        Ok(())
    }

    #[test]
    fn every_reason_has_its_own_stable_occurrence() -> TestResult {
        let now = now()?;
        let (sketch, garden) = (approved("sketch", now)?, approved("garden", now)?);
        let previous = ContentDigest::of(b"previous");
        let mut seen = BTreeSet::new();
        for basis in [
            Basis::TopicQuestion {},
            Basis::Suggestion {},
            Basis::FollowUp { previous },
            connection(&garden),
            finding("one")?,
            finding("two")?,
        ] {
            assert!(seen.insert(basis.occurrence(&sketch)?));
        }
        assert_eq!(
            connection(&garden).occurrence(&sketch)?,
            connection(&sketch).occurrence(&garden)?
        );
        let mut edited = sketch.clone();
        edited.fact_revision += 1;
        let follow_up = Basis::FollowUp { previous };
        assert_eq!(
            follow_up.occurrence(&sketch)?,
            follow_up.occurrence(&edited)?
        );
        // One result is told once, whatever topic it matches.
        assert_eq!(
            finding("one")?.occurrence(&sketch)?,
            finding("one")?.occurrence(&garden)?
        );
        let suggestion = Basis::Suggestion {};
        assert_ne!(
            suggestion.occurrence(&sketch)?,
            suggestion.occurrence(&edited)?
        );
        Ok(())
    }

    #[test]
    fn a_connection_needs_both_topics_until_it_is_sent() -> TestResult {
        let now = now()?;
        let (sketch, garden) = (approved("sketch", now)?, approved("garden", now)?);
        let queued = || -> TestResult<Outbox> {
            let mut store = personal(now)?;
            store.change(Update::Kind(OutreachKind::Connection, true))?;
            assert_eq!(
                offer(&mut store, &sketch, &connection(&garden), now)?,
                ContactDecision::Eligible
            );
            assert!(store.valid() && store.permitted(&store.events[0], now)?);
            Ok(store)
        };
        let mut store = queued()?;
        store.mute(&garden.topic)?;
        assert!(!store.events[0].state.cancellable());
        let mut store = queued()?;
        store.disallow(&garden.topic);
        assert!(!store.events[0].state.cancellable());

        // The checks do not depend on the withdrawal of the row.
        let mut store = queued()?;
        store.muted.insert(garden.topic.key()?);
        assert!(!store.permitted(&store.events[0], now)?);
        assert_eq!(
            store.assess(&store.events[0], true, now)?,
            ContactDecision::ExcludedTopic
        );
        let mut store = personal(now)?;
        store.change(Update::Kind(OutreachKind::Connection, true))?;
        let unlisted = connection(&approved("travel", now)?);
        assert_eq!(
            offer(&mut store, &sketch, &unlisted, now)?,
            ContactDecision::ExcludedTopic
        );
        assert_eq!(
            offer(&mut store, &sketch, &connection(&sketch), now)?,
            ContactDecision::SourceNotAuthorized
        );
        Ok(())
    }

    #[test]
    fn a_reason_fits_only_its_own_rule() -> TestResult {
        let now = now()?;
        let auth = approved("sketch", now)?;
        let mut store = Outbox::default();
        store.issue(auth.clone(), timing(now)?, now)?;
        let personal = Some(Rule::Personal);
        let research = Some(Rule::ResearchInitiative);
        let follow_up = Basis::FollowUp {
            previous: ContentDigest::of(b"previous"),
        };
        for (basis, rules) in [
            (Basis::TopicQuestion {}, [true, true, true]),
            (Basis::Suggestion {}, [false, true, false]),
            (follow_up, [false, true, false]),
            (connection(&approved("garden", now)?), [false, true, false]),
            (connection(&auth), [false, false, false]),
            (finding("run")?, [false, false, true]),
        ] {
            store.events[0].occurrence = basis.occurrence(&auth)?;
            store.events[0].basis = basis;
            for (rule, valid) in [None, personal, research].into_iter().zip(rules) {
                store.events[0].rule = rule;
                assert_eq!(store.valid(), valid);
            }
        }
        // A wrong occurrence never loads.
        store.events[0].basis = Basis::default();
        store.events[0].rule = None;
        assert!(!store.valid());
        Ok(())
    }
}
