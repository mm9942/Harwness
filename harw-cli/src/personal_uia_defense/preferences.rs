//! Optional, explicit owner observations. This module has no answer,
//! notification, policy, control, model, command or privileged service port.
//! All rows live in the same fenced commit as their original decision.

mod lessons;
mod projection;
pub(super) use lessons::suggest;
use lessons::{Lesson, MAX_DECLINED, MAX_LESSONS, Standing, learns};
pub(super) use projection::{actor, advice, retained};

use std::{cmp::Reverse, collections::BTreeSet};

use super::{
    Action, Assignment, ContentDigest, DodOccurrence, DodReview, Evidence, Frame, HostError,
    Locked, Result, Session, State, Value,
    assessment::{self, Decision},
    commit, denied, digest, expiry, json, now,
    reflection::LearningCandidate,
    show_end,
};
use crate::cli::{
    DodDecisionUse, DodPreferenceAction as Change, DodPreferenceField as Field,
    DodPreferenceValue as Choice,
};
use harw_protocol::dod::{AnswerReceipt, FindingBasis, InboxPage};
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

    /// The observation which a command names, for the tests of this store.
    #[cfg(test)]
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
        self.observe(
            revision,
            decision,
            (*field, *value),
            replaces.as_deref(),
            at,
        )
    }

    fn observe(
        &mut self,
        revision: u64,
        decision: &Decision,
        (field, value): (Field, Choice),
        replaces: Option<&str>,
        at: i64,
    ) -> Result<Value> {
        self.permits(&decision.receipt, Some(field))?;
        let p = self.active_mut(field, at)?;
        if p.pinned
            || !accepts(field, value)
            || decision.usage == DodDecisionUse::Ignore
            || decision.actor.is_none()
            || decision.expires_unix <= at
            || decision.receipt.accepted_unix > at
        {
            return Err(HostError::Revoked);
        }
        let source = source(decision)?;
        let old = p.rows.iter().find(|row| row.source == source);
        if old.map(|row| row.id.to_string()).as_deref() != replaces {
            return Err(denied(
                "Nur die aktuelle Feldbeobachtung kann ersetzt werden.",
            ));
        }
        if old.is_some_and(|row| row.value == value) {
            return Ok(json!({"unchanged":true,"id":old.map(|row|row.id)}));
        }
        let row = Observation {
            source,
            value,
            revision,
            id: id(p, source, value, revision)?,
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
        if value == Choice::OneOff {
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

/// What one field holds, as far as it decides about a change.
pub(super) struct Facts {
    /// False after its end.
    pub active: bool,
    pub pinned: bool,
    /// Whether no further observation or lesson has room.
    pub full: bool,
}

pub(super) struct SeenObservation<'s> {
    pub id: ContentDigest,
    pub value: Choice,
    pub receipt: &'s AnswerReceipt,
}

/// One field as an owner device may see it. None is not shown, never empty.
pub(super) struct SeenField<'s> {
    pub field: Field,
    pub expires_unix: i64,
    pub active: bool,
    pub pinned: bool,
    pub observations: Option<Vec<SeenObservation<'s>>>,
    /// With whether the owner gave it an own wording.
    pub lessons: Option<Vec<(&'s LearningCandidate, bool)>>,
}

impl Preferences {
    pub(super) fn facts(&self, field: Field, at: i64) -> Option<Facts> {
        let policy = self.fields.iter().find(|p| p.field == field)?;
        Some(Facts {
            active: at < policy.expires_unix,
            pinned: policy.pinned,
            full: if learns(field) {
                policy.lessons.len() >= MAX_LESSONS
            } else {
                policy.rows.len() >= MAX_SOURCES
            },
        })
    }

    pub(super) fn expires(&self, field: Field) -> Option<i64> {
        self.fields
            .iter()
            .find(|p| p.field == field)
            .map(|p| p.expires_unix)
    }

    /// Whether the field already holds an observation about this decision.
    pub(super) fn observes(&self, field: Field, decision: &Decision) -> Result<bool> {
        let key = source(decision)?;
        Ok(self
            .fields
            .iter()
            .any(|p| p.field == field && p.rows.iter().any(|row| row.source == key)))
    }

    /// Field of an accepted lesson, and whether it has an own wording.
    pub(super) fn holding(&self, lesson: &str) -> Option<(Field, bool)> {
        self.fields.iter().find_map(|p| {
            let held = p
                .lessons
                .iter()
                .find(|held| held.candidate.id.to_string() == lesson)?;
            Some((p.field, held.wording.is_some()))
        })
    }

    /// How many observations and lessons `next` no longer has. A corrected or
    /// reworded one is still there.
    pub(super) fn lost(&self, next: &Self) -> usize {
        self.fields
            .iter()
            .map(|p| {
                let kept = next.fields.iter().find(|other| other.field == p.field);
                let rows = p.rows.iter().filter(|row| {
                    kept.is_none_or(|kept| kept.rows.iter().all(|other| other.source != row.source))
                });
                let lessons = p.lessons.iter().filter(|lesson| {
                    kept.is_none_or(|kept| {
                        kept.lessons
                            .iter()
                            .all(|other| other.candidate.id != lesson.candidate.id)
                    })
                });
                rows.count() + lessons.count()
            })
            .sum()
    }

    /// `own` are the decisions which the asking person may see. None hides
    /// every observation.
    pub(super) fn seen<'s>(&'s self, own: Option<&[&'s Decision]>, at: i64) -> Vec<SeenField<'s>> {
        self.fields
            .iter()
            .map(|p| {
                let active = at < p.expires_unix;
                let observations = if p.rows.is_empty() {
                    Some(Vec::new())
                } else {
                    own.filter(|_| active).map(|own| {
                        p.rows
                            .iter()
                            .filter_map(|row| {
                                let decision = own
                                    .iter()
                                    .copied()
                                    .find(|d| source(d).is_ok_and(|id| id == row.source))?;
                                Some(SeenObservation {
                                    id: row.id,
                                    value: row.value,
                                    receipt: &decision.receipt,
                                })
                            })
                            .collect()
                    })
                };
                let lessons = active.then(|| {
                    p.lessons
                        .iter()
                        .map(|lesson| (&lesson.candidate, lesson.wording.is_some()))
                        .collect()
                });
                SeenField {
                    field: p.field,
                    expires_unix: p.expires_unix,
                    active,
                    pinned: p.pinned,
                    observations,
                    lessons,
                }
            })
            .collect()
    }
}

/// Whether retractions and live entries leave no room for a new one.
pub(super) fn exhausted(state: &State) -> bool {
    let preferences = &state.preferences;
    let rows = preferences
        .fields
        .iter()
        .map(|p| p.rows.len())
        .sum::<usize>();
    let decisions = state.assignment.as_ref().map_or(0, |a| a.decisions.len());
    preferences.removed.len() + rows + decisions > MAX_TOMBSTONES
}

/// Whether an addition still fits. A smaller state always does.
pub(super) fn fits(locked: &Locked<'_>, next: &State) -> bool {
    lessons::fits(locked, next).is_ok()
}

/// The person whose answers this inbox shows, as [`actor`] names it. None
/// without the right to answer.
pub(super) fn person(inbox: &InboxPage) -> Result<Option<ContentDigest>> {
    inbox
        .answer_scope
        .as_deref()
        .filter(|scope| !scope.is_empty())
        .map(|scope| digest(&("harw.dod.preference.actor/v1", &inbox.owner_epoch, scope)))
        .transpose()
}

/// Without a date exactly the end of the learning grant.
pub(super) fn enabled(
    current: &State,
    a: &Assignment,
    field: Field,
    expires_at: Option<&str>,
) -> Result<(State, Value)> {
    let mut next = current.revised()?;
    if next.preferences.fields.iter().any(|p| p.field == field) {
        return Err(denied(
            "Vor einer neuen Feldfreigabe die bisherige mit disable entziehen.",
        ));
    }
    let limit = a.grant.as_ref().ok_or(HostError::Revoked)?.expires_unix;
    let end = expires_at.map_or(Ok(limit), |value| expiry(value, now()))?;
    if end > limit {
        return Err(HostError::Revoked);
    }
    next.preferences.fields.push(Policy {
        field,
        enrollment: enrollment(a)?,
        expires_unix: end,
        pinned: false,
        rows: Vec::new(),
        lessons: Vec::new(),
    });
    let mut view = json!({"field":field});
    show_end(&mut view, "expires_unix", end);
    Ok((next, view))
}

pub(super) fn pinned(current: &State, field: Field, pinned: bool) -> Result<(State, Value)> {
    let mut next = current.revised()?;
    let p = next.preferences.active_mut(field, now())?;
    p.pinned = pinned;
    let view = json!({"field":p.field,"pinned":p.pinned});
    Ok((next, view))
}

/// Stays available to the matching owner even when the dispatcher is
/// unavailable or the assignment expired.
pub(super) fn cleared(locked: &Locked<'_>, field: Field, disable: bool) -> Result<(State, Value)> {
    let mut next = locked.current.clone();
    let a = next
        .assignment
        .as_ref()
        .filter(|a| a.principal.assistant.key == locked.principal.assistant.key)
        .ok_or(HostError::Revoked)?;
    next.preferences.clear(field, &a.decisions, disable)?;
    next.revision = next.next_revision()?.get();
    Ok((next, json!({"field":field})))
}

pub(super) fn observed(
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
    receipt: &str,
    choice: (Field, Choice),
    replaces: Option<&str>,
) -> Result<(State, Value)> {
    let decision = receipt_context(locked, frame, evidence, receipt)?;
    let mut next = locked.current.revised()?;
    let revision = next.revision;
    let view = next
        .preferences
        .observe(revision, &decision, choice, replaces, now())?;
    Ok((next, view))
}

/// The candidate as the named incident supports it now.
pub(super) fn suggested(
    locked: &Locked<'_>,
    a: &Assignment,
    incident: &str,
    candidate: &str,
) -> Result<LearningCandidate> {
    lessons::offered(locked, a, incident, candidate)
}

pub(super) fn accepted(
    current: &State,
    candidate: LearningCandidate,
    wording: Option<&str>,
) -> Result<State> {
    let mut next = current.revised()?;
    let revision = next.revision;
    next.preferences
        .accept(candidate, wording, revision, now())?;
    Ok(next)
}

pub(super) fn declined(current: &State, candidate: &LearningCandidate) -> Result<State> {
    let mut next = current.revised()?;
    next.preferences.reject(candidate, now())?;
    Ok(next)
}

pub(super) fn reworded(current: &State, lesson: &str, wording: Option<&str>) -> Result<State> {
    let mut next = current.revised()?;
    let revision = next.revision;
    next.preferences.reword(lesson, wording, revision, now())?;
    Ok(next)
}

/// Like [`cleared`], for the matching owner in every state of the assistant.
pub(super) fn removed(locked: &Locked<'_>, lesson: &str) -> Result<State> {
    let mut next = locked.current.revised()?;
    next.edit(&locked.principal)?;
    next.preferences.remove(lesson)?;
    Ok(next)
}

/// Where a suggestion for an enabled field stands with the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Suggested {
    Open,
    UpdatesAccepted,
    Declined,
}

/// The open and then the declined suggestions of all stored incidents, at most
/// `room`, and how many more there are.
pub(super) fn suggestions(
    locked: &Locked<'_>,
    a: &Assignment,
    room: usize,
) -> Result<(Vec<(Suggested, LearningCandidate)>, usize)> {
    lessons::entitled(locked, a)?;
    let mut records = assessment::recorded(locked)?;
    records.retain(|record| lessons::concerns(record, &locked.rule));
    records.sort_by_key(|record| (Reverse(record.updated_unix), record.id));
    let at = now();
    let mut seen = BTreeSet::new();
    let mut list = Vec::new();
    for record in &records {
        for candidate in lessons::reflected(locked, a, record)? {
            // The newest incident speaks for a lesson of several ones.
            if !seen.insert(candidate.id) {
                continue;
            }
            let state = match locked.current.preferences.standing(&candidate, at) {
                Standing::Open { updates: true } => Suggested::UpdatesAccepted,
                Standing::Open { updates: false } => Suggested::Open,
                Standing::Declined => Suggested::Declined,
                Standing::Accepted | Standing::Disabled => continue,
            };
            list.push((state, candidate));
        }
    }
    list.sort_by_key(|(state, _)| *state == Suggested::Declined);
    let omitted = list.len().saturating_sub(room);
    list.truncate(room);
    Ok((list, omitted))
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
            replaces,
            review,
        } => {
            let (prior, occurrence) = selected(session, receipt, *field, *value)?;
            let (state, frame, evidence) = session.acquire(&occurrence)?;
            if prior != state {
                return Err(HostError::Revoked);
            }
            session.locked(|locked| {
                let assignment = session.require(&locked, &state)?;
                frame.revalidate(&assignment.source)?;
                let (next, view) = observed(
                    &locked,
                    &frame,
                    &evidence,
                    receipt,
                    (*field, *value),
                    replaces.as_deref(),
                )?;
                publish(&locked, next, review, "record", view)
            })
        }
        Change::Clear(control) | Change::Disable(control) => session.locked(|locked| {
            let disable = matches!(change, Change::Disable(_));
            let (next, view) = cleared(&locked, control.field, disable)?;
            let purpose = if disable { "disable" } else { "clear" };
            publish(&locked, next, &control.review, purpose, view)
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
                let (purpose, review, (next, view)) = match change {
                    Change::Show => return projection::show(&locked, &frame),
                    Change::Enable {
                        control,
                        expires_at,
                    } => (
                        "enable",
                        &control.review,
                        enabled(&locked.current, a, control.field, expires_at.as_deref())?,
                    ),
                    Change::Pin(control) | Change::Unpin(control) => {
                        let pin = matches!(change, Change::Pin(_));
                        (
                            "pin",
                            &control.review,
                            pinned(&locked.current, control.field, pin)?,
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

#[cfg(test)]
mod device_tests {
    use harw_protocol::dod::{TriageAnswer, incident::Uncertainty};

    use super::*;
    use crate::personal_uia_defense::{
        Duty, controls,
        reflection::{
            LessonKind,
            tests::{decision, record},
        },
        state::{fixture, unlimited},
    };

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const GAP: Uncertainty = Uncertainty::SensorUnbound;

    /// May learn, holds two decisions and has these fields enabled.
    fn learning(fields: &[Field]) -> TestResult<State> {
        let principal = fixture::principal("assistant-a", "exec")?;
        let state = fixture::assigned(&principal, None, unlimited())?;
        let mut state = state.granted(&principal, &[Duty::Learn], unlimited(), now())?;
        let mut decisions = vec![
            decision(7, TriageAnswer::AllowCurrent),
            decision(2, TriageAnswer::AllowCurrent),
        ];
        for row in &mut decisions {
            row.expires_unix = unlimited();
        }
        state.edit(&principal)?.decisions = decisions;
        for field in fields {
            let a = state.current(&principal)?;
            state = enabled(&state, a, *field, None)?.0;
        }
        state.preferences.validate(&state)?;
        Ok(state)
    }

    fn decisions(state: &State) -> TestResult<&[Decision]> {
        Ok(&state.assignment.as_ref().ok_or("assignment")?.decisions)
    }

    #[test]
    fn a_field_is_enabled_pinned_cleared_and_disabled() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let field = Field::WorkingStyle;
        let state = learning(&[field])?;
        let a = state.current(&principal)?;
        assert!(enabled(&state, a, field, None).is_err());
        assert_eq!(state.preferences.expires(field), Some(unlimited()));
        assert!(pinned(&state, Field::ReviewFocus, true).is_err());

        let choice = (field, Choice::SummaryFirst);
        let first = &decisions(&state)?[0];
        let mut next = state.revised()?;
        let revision = next.revision;
        next.preferences
            .observe(revision, first, choice, None, now())?;
        next.preferences.validate(&next)?;
        assert!(next.preferences.observes(field, first)?);
        assert_eq!(state.preferences.lost(&next.preferences), 0);

        let (held, _) = pinned(&next, field, true)?;
        let facts = held.preferences.facts(field, now()).ok_or("facts")?;
        assert!(facts.active && facts.pinned && !facts.full);
        let second = &decisions(&state)?[1];
        let mut refused = held.clone();
        assert!(
            refused
                .preferences
                .observe(held.revision, second, choice, None, now())
                .is_err()
        );
        let (open, _) = pinned(&held, field, false)?;
        assert!(open.preferences == next.preferences);

        // Taking back also works on a pinned field.
        for disable in [false, true] {
            let mut cleared = held.revised()?;
            cleared
                .preferences
                .clear(field, decisions(&held)?, disable)?;
            cleared.preferences.validate(&cleared)?;
            assert_eq!(held.preferences.lost(&cleared.preferences), 1);
            assert_eq!(cleared.preferences.facts(field, now()).is_none(), disable);
        }
        Ok(())
    }

    #[test]
    fn a_correction_names_exactly_the_shown_observation() -> TestResult {
        let field = Field::ReviewFocus;
        let state = learning(&[field])?;
        let first = &decisions(&state)?[0];
        let mut next = state.revised()?;
        let revision = next.revision;
        let impact = (field, Choice::ExplainImpact);
        next.preferences
            .observe(revision, first, impact, None, now())?;
        let own = [first];
        let shown = next.preferences.seen(Some(&own), now());
        let rows = shown[0].observations.as_ref().ok_or("observations")?;
        assert_eq!((rows.len(), rows[0].value), (1, Choice::ExplainImpact));
        let id = rows[0].id.to_string();
        let doubt = (field, Choice::ExplainUncertainty);
        for replaces in [None, Some("other")] {
            let mut wrong = next.clone();
            assert!(
                wrong
                    .preferences
                    .observe(revision, first, doubt, replaces, now())
                    .is_err()
            );
        }
        let mut corrected = next.revised()?;
        let revision = corrected.revision;
        corrected
            .preferences
            .observe(revision, first, doubt, Some(&id), now())?;
        corrected.preferences.validate(&corrected)?;
        assert_eq!(next.preferences.lost(&corrected.preferences), 0);
        // The same value once more is no change.
        let same = corrected.preferences.clone();
        let shown = same.seen(Some(&own), now());
        let rows = shown[0].observations.as_ref().ok_or("observations")?;
        let id = rows[0].id.to_string();
        corrected
            .preferences
            .observe(revision, first, doubt, Some(&id), now())?;
        assert!(corrected.preferences == same);
        Ok(())
    }

    #[test]
    fn observations_are_shown_only_for_own_decisions() -> TestResult {
        let field = Field::DecisionPattern;
        let state = learning(&[field, Field::Limitation])?;
        let mut next = state.revised()?;
        let revision = next.revision;
        for row in decisions(&state)? {
            next.preferences
                .observe(revision, row, (field, Choice::Observed), None, now())?;
        }
        let hidden = next.preferences.seen(None, now());
        assert!(hidden[0].observations.is_none());
        // This one is known to hold none.
        assert!(hidden[1].observations.as_ref().is_some_and(Vec::is_empty));
        let own = [&decisions(&state)?[1]];
        let shown = next.preferences.seen(Some(&own), now());
        let rows = shown[0].observations.as_ref().ok_or("observations")?;
        assert_eq!(rows.len(), 1);
        assert!(*rows[0].receipt == own[0].receipt);
        next.preferences.fields[0].expires_unix = 1;
        let ended = next.preferences.seen(Some(&own), now());
        assert!(!ended[0].active && ended[0].observations.is_none());
        assert!(ended[0].lessons.is_none());
        Ok(())
    }

    #[test]
    fn retractions_leave_room_only_for_themselves() -> TestResult {
        let mut state = learning(&[])?;
        assert!(!exhausted(&state));
        let used = MAX_TOMBSTONES - decisions(&state)?.len();
        state.preferences.removed = (0..used)
            .map(|index| ContentDigest::of(&index.to_be_bytes()))
            .collect();
        assert!(!exhausted(&state));
        state.preferences.validate(&state)?;
        state
            .preferences
            .removed
            .insert(ContentDigest::of(b"one more"));
        assert!(exhausted(&state));
        assert!(state.preferences.validate(&state).is_err());
        Ok(())
    }

    #[test]
    fn a_device_accepts_declines_rewords_and_removes_a_lesson() -> TestResult {
        let root = tempfile::tempdir()?;
        let directory = std::fs::File::open(root.path())?;
        let field = Field::Limitation;
        let state = learning(&[field, Field::IncidentLesson, Field::DecisionPattern])?;
        let record = record(&[(60, &[GAP]), (70, &[GAP])])?;
        let principal = fixture::principal("assistant-a", "exec")?;
        let name = principal.slot()?;
        let locked = |state: &State| {
            Locked::at(
                &directory,
                principal.clone(),
                state.clone(),
                name.clone(),
                "exec".into(),
            )
        };
        let a = state.current(&principal)?;
        let list = lessons::reflected(&locked(&state), a, &record)?;
        let of = |kind: LessonKind| list.iter().find(|row| row.kind == kind).cloned();
        let gap = of(LessonKind::KnownGap { gap: GAP }).ok_or("gap")?;
        let alarm = of(LessonKind::FalseAlarm).ok_or("alarm")?;

        let (closed, _) = pinned(&state, field, true)?;
        assert!(accepted(&closed, gap.clone(), None).is_err());
        assert!(declined(&closed, &gap).is_err());
        let refused = declined(&state, &gap)?;
        assert!(refused.preferences != state.preferences);
        assert_eq!(state.preferences.lost(&refused.preferences), 0);

        let id = gap.id.to_string();
        let held = accepted(&state, gap.clone(), None)?;
        held.preferences.validate(&held)?;
        assert_eq!(held.preferences.holding(&id), Some((field, false)));
        // The same acceptance once more is no change.
        let again = accepted(&held, gap.clone(), None)?;
        assert!(again.preferences == held.preferences);
        assert!(declined(&held, &gap).is_err());
        let worded = reworded(&held, &id, Some("Eigene Worte"))?;
        assert_eq!(worded.preferences.holding(&id), Some((field, true)));
        assert_eq!(held.preferences.lost(&worded.preferences), 0);

        let (closed, _) = pinned(&worded, field, true)?;
        assert!(reworded(&closed, &id, None).is_err());
        let gone = removed(&locked(&closed), &id)?;
        assert!(gone.preferences.holding(&id).is_none());
        assert_eq!(closed.preferences.lost(&gone.preferences), 1);
        assert!(removed(&locked(&closed), "other").is_err());

        // An excluded decision takes the lesson with it that relies on it.
        let alarm_id = alarm.id.to_string();
        let mut next = accepted(&state, alarm, None)?;
        let before = next.preferences.clone();
        let revision = next.revision;
        let first = &decisions(&state)?[0];
        let once = (Field::DecisionPattern, Choice::OneOff);
        next.preferences
            .observe(revision, first, once, None, now())?;
        assert_eq!(before.lost(&next.preferences), 1);
        assert!(next.preferences.holding(&alarm_id).is_none());
        Ok(())
    }

    /// The digest which `projection::actor` stores with a decision.
    #[test]
    fn a_person_is_named_as_in_stored_decisions() -> TestResult {
        let epoch = "00000000-0000-4000-8000-000000000003";
        let expected = digest(&("harw.dod.preference.actor/v1", epoch, "phone"))?;
        let mut inbox = controls::tests::inbox(epoch);
        assert!(person(&inbox)?.is_none());
        inbox.answer_scope = Some(String::new());
        assert!(person(&inbox)?.is_none());
        inbox.answer_scope = Some("phone".into());
        assert_eq!(person(&inbox)?, Some(expected));
        Ok(())
    }
}
