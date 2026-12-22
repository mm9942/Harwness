//! Optional, explicit owner observations. This module has no answer,
//! notification, policy, control, model, command or privileged service port.
//! All rows live in the same fenced commit as their original decision.

mod lessons;
mod projection;
pub(super) use lessons::suggest;
use lessons::{Lesson, MAX_DECLINED, MAX_LESSONS, learns};
pub(super) use projection::{actor, advice, retained};

use std::collections::BTreeSet;

use super::{
    Action, Assignment, ContentDigest, DodOccurrence, DodReview, Evidence, Frame, HostError,
    Locked, Result, Session, State, Value, assessment::Decision, commit, denied, digest, expiry,
    json, now, show_end,
};
use crate::cli::{
    DodDecisionUse, DodPreferenceAction as Change, DodPreferenceField as Field,
    DodPreferenceValue as Choice,
};
use harw_protocol::dod::{AnswerReceipt, FindingBasis};
use serde::{Deserialize, Serialize};

const MAX_FIELDS: usize = 6;
const MAX_SOURCES: usize = 12;
const MAX_TOMBSTONES: usize = 256;

fn accepts(field: Field, value: Choice) -> bool {
    matches!(
        (field, value),
        (Field::DecisionPattern, Choice::Observed | Choice::OneOff)
            | (
                Field::WorkingStyle,
                Choice::EvidenceFirst | Choice::SummaryFirst
            )
            | (
                Field::ReviewFocus,
                Choice::ExplainImpact | Choice::ExplainUncertainty
            )
    )
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    /// Digest of the exact human receipt and its authenticated context.
    source: ContentDigest,
    value: Choice,
    revision: u64,
    id: ContentDigest,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    field: Field,
    enrollment: ContentDigest,
    expires_unix: i64,
    pinned: bool,
    rows: Vec<Observation>,
    /// Only for the fields of lessons, which have no rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lessons: Vec<Lesson>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preferences {
    fields: Vec<Policy>,
    /// Retractions survive grant replacement and reassignment. They contain
    /// no answer or action. The scope of the state file is the owner and rule.
    removed: BTreeSet<ContentDigest>,
    /// Ids of rejected and removed lessons, oldest first. They survive as well
    /// and use no room of `removed`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    declined: Vec<ContentDigest>,
}

fn enrollment(a: &Assignment) -> Result<ContentDigest> {
    let grant = a
        .grant
        .as_ref()
        .filter(|g| g.learn)
        .ok_or(HostError::Revoked)?;
    digest(&(
        "harw.dod.preference.binding/v1",
        &a.principal,
        &a.source,
        a.revision,
        grant,
    ))
}

/// Links stored observations and lessons to their decision. A note or an
/// outcome of the decision is no part of it.
pub(super) fn source(decision: &Decision) -> Result<ContentDigest> {
    digest(&(
        "harw.dod.preference.source/v1",
        &decision.receipt,
        &decision.position,
        decision.context,
        decision.actor,
    ))
}

fn tombstone(receipt: &AnswerReceipt, field: Option<Field>) -> Result<ContentDigest> {
    digest(&(
        "harw.dod.preference.removed/v1",
        &receipt.request.ticket,
        field,
    ))
}

fn id(
    policy: &Policy,
    source: ContentDigest,
    value: Choice,
    revision: u64,
) -> Result<ContentDigest> {
    digest(&(
        "harw.dod.preference.row/v1",
        policy.enrollment,
        policy.field,
        policy.expires_unix,
        source,
        value,
        revision,
    ))
}

fn matching<'s>(decisions: &'s [Decision], observation: &Observation) -> Result<&'s Decision> {
    decisions
        .iter()
        .find(|d| source(d).is_ok_and(|id| id == observation.source))
        .ok_or(HostError::Revoked)
}

impl Preferences {
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.removed.is_empty() && self.declined.is_empty()
    }

    pub fn reset(&mut self) {
        self.fields.clear();
    }

    pub fn permits(&self, receipt: &AnswerReceipt, field: Option<Field>) -> Result<()> {
        if self.removed.contains(&tombstone(receipt, None)?)
            || self.removed.contains(&tombstone(receipt, field)?)
        {
            return Err(denied(
                "Dieser Beleg ist für die erneute Aufnahme gesperrt.",
            ));
        }
        Ok(())
    }

    pub fn validate(&self, state: &State) -> Result<()> {
        // Each live record reserves space for its own future retraction.
        // An exhausted ledger may refuse a new observation, never a clear.
        let committed = self.fields.iter().map(|p| p.rows.len()).sum::<usize>()
            + state.assignment.as_ref().map_or(0, |a| a.decisions.len());
        if self.fields.len() > MAX_FIELDS
            || self.removed.len() + committed > MAX_TOMBSTONES
            || self.declined.len() > MAX_DECLINED
            || self.declined.iter().collect::<BTreeSet<_>>().len() != self.declined.len()
        {
            return Err(HostError::Revoked);
        }
        if let Some(a) = &state.assignment {
            for (index, d) in a.decisions.iter().enumerate() {
                self.permits(&d.receipt, None)?;
                if a.decisions[..index].iter().any(|other| {
                    other.receipt.request.ticket == d.receipt.request.ticket
                        || other.receipt.request.request_id == d.receipt.request.request_id
                }) {
                    return Err(HostError::Revoked);
                }
            }
        }
        for (index, policy) in self.fields.iter().enumerate() {
            let a = state.assignment.as_ref().ok_or(HostError::Revoked)?;
            if self.fields[..index].iter().any(|p| p.field == policy.field)
                || policy.enrollment != enrollment(a)?
                || policy.expires_unix <= 0
                || policy.expires_unix > a.grant.as_ref().ok_or(HostError::Revoked)?.expires_unix
                || policy.rows.len() > MAX_SOURCES
                || policy.lessons.len() > MAX_LESSONS
            {
                return Err(HostError::Revoked);
            }
            // The kind fixes the field, so an observation field holds none.
            for (position, lesson) in policy.lessons.iter().enumerate() {
                if policy.lessons[..position]
                    .iter()
                    .any(|other| other.candidate.id == lesson.candidate.id)
                    || !lesson.valid(policy.field, a, state.revision)?
                {
                    return Err(HostError::Revoked);
                }
            }
            for (position, row) in policy.rows.iter().enumerate() {
                let d = matching(&a.decisions, row)?;
                self.permits(&d.receipt, Some(policy.field))?;
                if !accepts(policy.field, row.value)
                    || policy.rows[..position]
                        .iter()
                        .any(|other| other.source == row.source)
                    || row.revision == 0
                    || row.revision > state.revision
                    || row.id != id(policy, row.source, row.value, row.revision)?
                    || d.usage == DodDecisionUse::Ignore
                    || d.actor.is_none()
                    || d.receipt.accepted_unix >= policy.expires_unix
                {
                    return Err(HostError::Revoked);
                }
            }
        }
        Ok(())
    }

    pub fn withdraw(&mut self, decision: &Decision, forget: bool) -> Result<()> {
        let key = source(decision)?;
        for policy in &mut self.fields {
            policy.rows.retain(|row| row.source != key);
            policy.lessons.retain(|lesson| !lesson.names(key));
        }
        if forget {
            self.removed.insert(tombstone(&decision.receipt, None)?);
        }
        Ok(())
    }

    fn clear(&mut self, field: Field, decisions: &[Decision], disable: bool) -> Result<()> {
        let position = self
            .fields
            .iter()
            .position(|p| p.field == field)
            .ok_or(HostError::NotFound)?;
        let policy = &mut self.fields[position];
        for row in &policy.rows {
            let d = matching(decisions, row)?;
            self.removed.insert(tombstone(&d.receipt, Some(field))?);
        }
        policy.rows.clear();
        let lessons = std::mem::take(&mut policy.lessons);
        if disable {
            self.fields.remove(position);
        }
        for lesson in lessons {
            self.decline(lesson.candidate.id);
        }
        Ok(())
    }

    fn active_mut(&mut self, field: Field, at: i64) -> Result<&mut Policy> {
        self.fields
            .iter_mut()
            .find(|p| p.field == field && at < p.expires_unix)
            .ok_or(HostError::Revoked)
    }

    fn record(
        &mut self,
        revision: u64,
        decision: &Decision,
        change: &Change,
        at: i64,
    ) -> Result<Value> {
        let Change::Record {
            field,
            value,
            replaces,
            ..
        } = change
        else {
            return Err(HostError::Revoked);
        };
        self.permits(&decision.receipt, Some(*field))?;
        let p = self.active_mut(*field, at)?;
        if p.pinned
            || !accepts(*field, *value)
            || decision.usage == DodDecisionUse::Ignore
            || decision.actor.is_none()
            || decision.expires_unix <= at
            || decision.receipt.accepted_unix > at
        {
            return Err(HostError::Revoked);
        }
        let source = source(decision)?;
        let old = p.rows.iter().find(|row| row.source == source);
        if old.map(|row| row.id.to_string()).as_deref() != replaces.as_deref() {
            return Err(denied(
                "Nur die aktuelle Feldbeobachtung kann ersetzt werden.",
            ));
        }
        if old.is_some_and(|row| row.value == *value) {
            return Ok(json!({"unchanged":true,"id":old.map(|row|row.id)}));
        }
        let row = Observation {
            source,
            value: *value,
            revision,
            id: id(p, source, *value, revision)?,
        };
        let mut view = json!({"field":field, "previous":old,"proposed":row,
            "context":decision.context, "receipt": decision.receipt, "automatic_answer":false});
        show_end(&mut view, "expires_unix", p.expires_unix);
        p.rows.retain(|row| row.source != source);
        if p.rows.len() >= MAX_SOURCES {
            return Err(denied(
                "Das Feld hat die Höchstzahl geprüfter Quellen erreicht.",
            ));
        }
        p.rows.push(row);
        // An excluded precedent supports no lesson either.
        if *value == Choice::OneOff {
            let mut removed = 0;
            for policy in &mut self.fields {
                let before = policy.lessons.len();
                policy.lessons.retain(|lesson| !lesson.relies_on(source));
                removed += before - policy.lessons.len();
            }
            view["removed_lessons"] = json!(removed);
        }
        Ok(view)
    }
}

/// Existing authorized receipts can only be used while still accessible
/// to the same operator, dispatcher and installed source.
fn receipt_context(
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
    request: &str,
) -> Result<Decision> {
    let a = locked.current.current(&locked.principal)?;
    let decision = a
        .decisions
        .iter()
        .find(|d| d.receipt.request.request_id == request)
        .ok_or(HostError::NotFound)?;
    if actor(frame, &decision.receipt)? != decision.actor.ok_or(HostError::Revoked)?
        || decision.receipt.request.ticket.finding_id != evidence.finding
        || decision.receipt.request.ticket.record_digest != evidence.record.to_string()
        || decision.position != evidence.position
        || decision.context != evidence.context()?
        || evidence.gap
        || !evidence.sensor_bound
        || evidence.coverage_incomplete
        || evidence.unresolved()
        || evidence.basis != Some(FindingBasis::Observed)
    {
        return Err(HostError::Revoked);
    }
    Ok(decision.clone())
}

fn selected(
    session: &Session<'_>,
    receipt: &str,
    field: Field,
    value: Choice,
) -> Result<(State, DodOccurrence)> {
    session.locked(|locked| {
        let a = session.require(&locked, &locked.current)?;
        if learns(field) {
            return Err(denied(
                "Dieses Feld nimmt nur geprüfte Lernvorschläge aus preferences review auf.",
            ));
        }
        let policy = locked
            .current
            .preferences
            .fields
            .iter()
            .find(|row| row.field == field)
            .ok_or(HostError::Revoked)?;
        let d = a
            .decisions
            .iter()
            .find(|d| d.receipt.request.request_id == receipt)
            .ok_or(HostError::NotFound)?;
        if !accepts(field, value)
            || policy.pinned
            || policy.expires_unix <= now()
            || d.usage == DodDecisionUse::Ignore
            || d.actor.is_none()
            || d.expires_unix <= now()
        {
            return Err(HostError::Revoked);
        }
        locked
            .current
            .preferences
            .permits(&d.receipt, Some(field))?;
        let occurrence = DodOccurrence {
            finding_id: d.receipt.request.ticket.finding_id.clone(),
            record_digest: d.receipt.request.ticket.record_digest.clone(),
            sentinel: d.position.instance.clone(),
            sequence: d.position.sequence,
        };
        Ok((locked.current, occurrence))
    })
}

pub(super) fn run(session: &Session<'_>, change: &Change) -> Result<Value> {
    match change {
        Change::Record {
            field,
            receipt,
            value,
            review,
            ..
        } => {
            let (prior, occurrence) = selected(session, receipt, *field, *value)?;
            let (state, frame, evidence) = session.acquire(&occurrence)?;
            if prior != state {
                return Err(HostError::Revoked);
            }
            session.locked(|locked| {
                let assignment = session.require(&locked, &state)?;
                frame.revalidate(&assignment.source)?;
                let decision = receipt_context(&locked, &frame, &evidence, receipt)?;
                let mut next = locked.current.clone();
                next.revision = next.next_revision()?.get();
                let view = next
                    .preferences
                    .record(next.revision, &decision, change, now())?;
                publish(&locked, next, review, "record", view)
            })
        }
        Change::Clear(control) | Change::Disable(control) => session.locked(|locked| {
            // Safety controls stay available to the matching owner even
            // when the dispatcher is unavailable or the assignment expired.
            let mut next = locked.current.clone();
            let a = next
                .assignment
                .as_ref()
                .filter(|a| a.principal.assistant.key == locked.principal.assistant.key)
                .ok_or(HostError::Revoked)?;
            next.preferences.clear(
                control.field,
                &a.decisions,
                matches!(change, Change::Disable(_)),
            )?;
            next.revision = next.next_revision()?.get();
            publish(
                &locked,
                next,
                &control.review,
                if matches!(change, Change::Disable(_)) {
                    "disable"
                } else {
                    "clear"
                },
                json!({"field":control.field}),
            )
        }),
        Change::Review { .. }
        | Change::Accept { .. }
        | Change::Reject { .. }
        | Change::Reword { .. }
        | Change::Remove { .. }
        | Change::Annotate { .. } => lessons::run(session, change),
        _ => {
            let state = session.locked(|locked| {
                session.require(&locked, &locked.current)?;
                Ok(locked.current)
            })?;
            let frame = if matches!(change, Change::Show) {
                session.frame_for_learning(&state)?
            } else {
                session.frame(None)?
            };
            session.locked(|locked| {
                let a = session.require(&locked, &state)?;
                frame.revalidate(&a.source)?;
                let mut next = locked.current.clone();
                next.revision = next.next_revision()?.get();
                let (purpose, review, view) = match change {
                    Change::Show => return projection::show(&locked, &frame),
                    Change::Enable {
                        control,
                        expires_at,
                    } => {
                        if next
                            .preferences
                            .fields
                            .iter()
                            .any(|p| p.field == control.field)
                        {
                            return Err(denied(
                                "Vor einer neuen Feldfreigabe die bisherige mit disable entziehen.",
                            ));
                        }
                        // Without a date exactly the end of the learning grant.
                        let limit = a.grant.as_ref().ok_or(HostError::Revoked)?.expires_unix;
                        let end = expires_at
                            .as_deref()
                            .map_or(Ok(limit), |value| expiry(value, now()))?;
                        if end > limit {
                            return Err(HostError::Revoked);
                        }
                        let policy = Policy {
                            field: control.field,
                            enrollment: enrollment(a)?,
                            expires_unix: end,
                            pinned: false,
                            rows: Vec::new(),
                            lessons: Vec::new(),
                        };
                        next.preferences.fields.push(policy);
                        let mut view = json!({"field":control.field});
                        show_end(&mut view, "expires_unix", end);
                        ("enable", &control.review, view)
                    }
                    Change::Pin(control) | Change::Unpin(control) => {
                        let p = next.preferences.active_mut(control.field, now())?;
                        p.pinned = matches!(change, Change::Pin(_));
                        (
                            "pin",
                            &control.review,
                            json!({"field":p.field,"pinned":p.pinned}),
                        )
                    }
                    _ => return Err(HostError::Revoked),
                };
                publish(&locked, next, review, purpose, view)
            })
        }
    }
}

fn publish(
    locked: &Locked<'_>,
    next: State,
    review: &DodReview,
    purpose: &str,
    view: Value,
) -> Result<Value> {
    if next.preferences == locked.current.preferences {
        return Ok(json!({"state":"unchanged","revision":locked.current.revision,"details":view}));
    }
    let details = json!({"operation":purpose,"projection":view,"local_only":true,
        "enforcement":false,"delegation_changed":false,"answers_automatically":false});
    commit(locked, next, "preference", review, details)
}
