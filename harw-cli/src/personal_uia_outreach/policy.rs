//! The owner selects an exact fact, route and audience. No job, correction,
//! delivery acknowledgement or model response can enqueue another opening.

use std::{collections::BTreeSet, num::NonZeroU64};

use harw_protocol::uia::{AssistantInstanceKey, is_personal_interaction_item_id};
use harw_session_host::{AssistantInteractionReceipt, HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId};
use jiff::{SignedDuration, Timestamp, civil::Time, tz::TimeZone};
use serde::{Deserialize, Serialize};

use super::{
    digest,
    inbox::ReadState,
    storage::{Journal, invalid},
};
use crate::personal_uia_memory::valid_fact_name;

pub(super) const MAX_AGE: SignedDuration = SignedDuration::from_hours(24);
pub(super) const CONVERSATION_GAP: SignedDuration = SignedDuration::from_secs(300);
const WEEK: SignedDuration = SignedDuration::from_hours(168);
const MAX_EVENTS: usize = 512;
const MAX_PENDING: usize = harw_protocol::uia::ASSISTANT_OUTREACH_MAX_CONTACTS;
const MAX_MUTED: usize = 128;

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
    pub fn valid(&self) -> bool {
        self.zone.len() <= 96
            && !self.zone.is_empty()
            && self.quiet_from != self.quiet_until
            && [self.quiet_from, self.quiet_until]
                .into_iter()
                .all(|time| time.second() == 0 && time.subsec_nanosecond() == 0)
            && (24..=168).contains(&self.interval_hours)
            && (1..=7).contains(&self.weekly_limit)
            && self.not_before.is_none_or(|start| start < self.expires_at)
    }

    fn zone(&self) -> Result<TimeZone, HostError> {
        TimeZone::get(&self.zone)
            .map_err(|_| HostError::Protocol("Unbekannte IANA-Zeitzone.".into()))
    }

    pub fn validate_new(&self, now: Timestamp, grant_expiry: Timestamp) -> Result<(), HostError> {
        if !self.valid()
            || self.expires_at <= now
            || self.expires_at > grant_expiry
            || self.expires_at.duration_since(now) > MAX_AGE
        {
            return Err(HostError::Denied(
                "Prüfe Ruhezeit, Intervall und Ablauf. Die Freigabe endet nach höchstens 24 Stunden und spätestens mit der ersten Quellfreigabe.".into()
            ));
        }
        self.zone().map(|_| ())
    }

    // Convert the actual instant to local time. Repeated local minutes are
    // both quiet, and a skipped minute never forces catch-up after a DST gap.
    pub fn quiet(&self, now: Timestamp) -> Result<bool, HostError> {
        let local = self.zone()?.to_datetime(now).time();
        Ok(if self.quiet_from < self.quiet_until {
            (self.quiet_from..self.quiet_until).contains(&local)
        } else {
            local >= self.quiet_from || local < self.quiet_until
        })
    }

    /// The transcript writer checks this deadline after locking the file.
    /// Stop at the next quiet boundary or within one minute at the latest.
    pub fn write_deadline(&self, now: Timestamp) -> Result<Timestamp, HostError> {
        if self.quiet(now)? {
            return Err(HostError::Revoked);
        }
        let next = Timestamp::from_second((now.as_second().div_euclid(60) + 1) * 60)
            .map_err(|_| HostError::Revoked)?;
        let latest = now
            .checked_add(SignedDuration::from_secs(60))
            .map_err(|_| HostError::Revoked)?;
        Ok(if self.quiet(next)? { next } else { latest }.min(self.expires_at))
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
}

impl Opening {
    pub fn suppress(&mut self, reason: Suppression) {
        if self.state.cancellable() {
            self.state = State::Suppressed { reason };
        }
    }

    pub fn expired(&self, now: Timestamp) -> bool {
        now >= self.timing.expires_at || now.duration_since(self.created_at) >= MAX_AGE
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
                    && event.timing.expires_at.duration_since(event.created_at) <= MAX_AGE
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

    pub fn issue(
        &mut self,
        authorization: Authorization,
        timing: Timing,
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
        self.advance()?;
        self.enabled = true;
        self.events.push(Opening {
            occurrence,
            policy_revision: self.revision,
            timing,
            created_at: now,
            authorization,
            state: State::Queued,
            attempted_at: None,
            delivery: ReadState::default(),
        });
        Ok(occurrence)
    }

    pub fn index(&self, event: ContentDigest) -> Result<usize, HostError> {
        self.events
            .iter()
            .position(|row| row.occurrence == event)
            .ok_or(HostError::NotFound)
    }

    pub fn stop(&mut self) {
        self.enabled = false;
        for event in &mut self.events {
            event.suppress(Suppression::Stopped);
        }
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

    pub fn permitted(&self, event: &Opening, now: Timestamp) -> Result<bool, HostError> {
        if !self.enabled
            || !event.state.cancellable()
            || self.paused_until.is_some_and(|until| now < until)
            || now < event.created_at
            || event.expired(now)
            || event.timing.not_before.is_some_and(|start| now < start)
            || self.muted.contains(&event.authorization.topic.key()?)
            || event.timing.quiet(now)?
        {
            return Ok(false);
        }
        let interval = SignedDuration::from_hours(i64::from(event.timing.interval_hours));
        let mut weekly = 0;
        for previous in self
            .events
            .iter()
            .filter(|other| other.occurrence != event.occurrence)
        {
            // Reserve budget before any model dispatch. A failure, crash, or
            // silence never creates an opportunity to retry in the same day.
            let Some(at) = previous.attempted_at else {
                continue;
            };
            let at = match &previous.state {
                State::Published { receipt } => at.max(receipt.recorded_at),
                _ => at,
            };
            let elapsed = now.duration_since(at);
            if elapsed < interval {
                return Ok(false);
            }
            if elapsed < WEEK {
                weekly += 1;
            }
        }
        Ok(weekly < usize::from(event.timing.weekly_limit))
    }
}
