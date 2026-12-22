//! The owner selects an exact fact, route and audience. No job, correction,
//! delivery acknowledgement or model response can enqueue another opening.

use std::{cmp::Ordering, collections::BTreeSet, num::NonZeroU64};

use harw_ops::proactive::{
    ContactCandidate, ContactContext, ContactDecision, ContactKind, ContactMode, ContactPolicy,
    ContactScope, QuietHours,
};
use harw_protocol::uia::{
    ASSISTANT_CONTACT_MAX_HOURS, ASSISTANT_CONTACT_MIN_HOURS, AssistantInstanceKey,
    is_personal_interaction_item_id,
};
use harw_session_host::{AssistantInteractionReceipt, HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId, ItemId};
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
            considered_at: None,
        }
    }
}

impl Standing {
    fn valid(&self) -> bool {
        interval_valid(self.interval_hours)
            && self.weekly_limit.is_none_or(|limit| (1..=7).contains(&limit))
            && self.quiet.as_ref().is_none_or(Quiet::valid)
            && (self.quiet.is_some() || !(self.personal || self.research_initiative))
            && self.topics.len() <= MAX_TOPICS
            && self.topics.iter().enumerate().all(|(index, row)| {
                row.topic.valid()
                    && !self.topics[..index]
                        .iter()
                        .any(|other| other.topic == row.topic)
            })
    }
}

/// One change of the standing choice, for every way to make it.
pub(super) enum Update {
    Mode(ContactMode),
    Research(bool),
    Interval(u16),
    Weekly(Option<u8>),
    Quiet(Option<Quiet>),
    Mute(Topic),
    /// The key of a muted topic. No dropped contact comes back.
    Unmute(ContentDigest),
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
}

impl Opening {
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
                    && event.authorization.occurrence().ok() == Some(event.occurrence)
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
        let occurrence = self.push(authorization, timing, None, revision, now)?;
        self.revision = revision;
        self.enabled = true;
        Ok(occurrence)
    }

    fn push(
        &mut self,
        authorization: Authorization,
        timing: Timing,
        rule: Option<Rule>,
        revision: u64,
        now: Timestamp,
    ) -> Result<ContentDigest, HostError> {
        timing.validate_new(
            now,
            authorization.expires_at.min(authorization.send_expires_at),
        )?;
        let occurrence = authorization.occurrence()?;
        if self.muted.contains(&authorization.topic.key()?) {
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
        });
        Ok(occurrence)
    }

    /// Queue a contact that only the standing choice allows. This neither
    /// changes the choice nor sends anything. The caller stores the result.
    pub fn propose(
        &mut self,
        candidate: &ContactCandidate,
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
        let occurrence = authorization.occurrence()?;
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
            timing,
            Some(rule),
            self.revision,
            now,
        )?;
        Ok(ContactDecision::Eligible)
    }

    /// An occasion from exactly this evidence under the current policy.
    pub fn candidate(
        &self,
        authorization: &Authorization,
        kind: ContactKind,
        now: Timestamp,
    ) -> Result<ContactCandidate, HostError> {
        let latest = now.checked_add(MAX_PROPOSAL).map_err(|_| invalid())?;
        self.project(authorization, kind, (now, now, latest))
    }

    /// `term` is proposed at, not before and expires at.
    fn project(
        &self,
        authorization: &Authorization,
        kind: ContactKind,
        term: (Timestamp, Timestamp, Timestamp),
    ) -> Result<ContactCandidate, HostError> {
        let (proposed_at, not_before, expires_at) = term;
        Ok(ContactCandidate {
            profile_binding: authorization.instance,
            scope: authorization.scope()?,
            kind,
            source: authorization.fact_digest,
            dedup_key: authorization.occurrence()?,
            revision: u32::try_from(self.revision).map_err(|_| invalid())?,
            definition: authorization.catalog,
            topic: authorization.topic.key()?.to_string(),
            proposed_at,
            not_before,
            expires_at,
            causal_depth: 0,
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
        let candidate = self.project(&event.authorization, kind, term)?;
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
            || standing.topics.iter().any(|row| {
                row.topic == authorization.topic && row.owner == authorization.owner
            });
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

    /// A later approval turns on follow-ups only. The limits stay.
    pub fn stop(&mut self) {
        self.enabled = false;
        if let Some(standing) = &mut self.standing {
            standing.personal = false;
            standing.research_initiative = false;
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
        }
    }

    fn refusal(&self, update: &Update) -> HostError {
        HostError::Denied(
            match update {
                Update::Mode(_) => {
                    "Lege zuerst Ruhezeiten mit --time-zone, --quiet-from und --quiet-until fest."
                }
                Update::Research(_) if !self.enabled => {
                    "Schalte zuerst Anschlussfragen oder persönliche Initiative ein."
                }
                Update::Research(_) => {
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
            Update::Research(enabled) => {
                if let Some(standing) = &mut self.standing {
                    standing.research_initiative = enabled;
                }
                if !enabled {
                    self.withdraw_rule(Rule::ResearchInitiative);
                }
            }
            Update::Interval(hours) => self.standing_mut().interval_hours = hours,
            Update::Weekly(limit) => self.standing_mut().weekly_limit = limit,
            Update::Quiet(quiet) => self.standing_mut().quiet = quiet,
            Update::Mute(topic) => self.mute(&topic)?,
            Update::Unmute(key) => {
                self.muted.remove(&key);
            }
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
            if event.rule.is_some() && &event.authorization.topic == topic {
                event.suppress(Suppression::Withdrawn);
            }
        }
    }

    pub fn paused(&self, now: Timestamp) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    /// Whether a search for a personal occasion can succeed now. This reads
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
        if self.mode() != ContactMode::Personal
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
            if &event.authorization.topic == topic {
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
            Some(Rule::Personal) => standing.personal,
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
        assert_eq!(store.effect(&Update::Mute(topic.clone())), Effect::Unchanged);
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
