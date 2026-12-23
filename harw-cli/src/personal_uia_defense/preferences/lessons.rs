//! Lessons from stored incidents, and the owner commands around them. An open
//! candidate is derived again on every read and never stored. Only a confirmed
//! command of the owner writes, and no code decides anything from a lesson.

use std::cmp::Reverse;

use harw_protocol::dod::incident::IncidentRecord;

use super::*;
use crate::personal_uia_defense::{
    DodFinding, Duty, assessment, recovery,
    reflection::{
        self, LearningCandidate, LessonSource, MAX_SUPPORT, Material, Origin, Recovery, note,
    },
};

/// For each field.
pub(super) const MAX_LESSONS: usize = 6;
pub(super) const MAX_DECLINED: usize = 64;
/// Open and declined candidates of one review together.
const MAX_SHOWN: usize = 16;
/// The file ends at 64 KiB. The rest stays free for withdrawals.
const MAX_STORED: usize = 48 * 1024;

const FIELDS: [Field; 3] = [
    Field::Limitation,
    Field::IncidentLesson,
    Field::PolicyImprovement,
];

/// Whether this field holds lessons instead of observations.
pub(super) fn learns(field: Field) -> bool {
    FIELDS.contains(&field)
}

/// An accepted candidate exactly as the owner saw it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lesson {
    pub(super) candidate: LearningCandidate,
    /// The owner's own text. It never leaves this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) wording: Option<String>,
    /// Instead of a time, which would change every confirmation.
    pub(super) revision: u64,
}

fn holds(rows: &[LessonSource], decision: ContentDigest) -> bool {
    rows.iter()
        .any(|row| row.origin == Origin::OperatorDecision && row.digest == decision)
}

fn distinct(rows: &[LessonSource]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].iter().any(|held| held.digest == row.digest))
}

fn described(candidate: &LearningCandidate) -> Value {
    // The kind also names its gap.
    let mut view = json!(candidate.kind);
    view["id"] = json!(candidate.id);
    view["field"] = json!(candidate.kind.field());
    view["text"] = json!(candidate.kind.text());
    view["incident"] = json!(candidate.incident);
    view["sources"] = json!(candidate.sources);
    view["conflicts"] = json!(candidate.conflicts);
    view["incomplete"] = json!(candidate.incomplete);
    view["confidence"] = json!(candidate.confidence());
    view
}

fn offer(candidate: &LearningCandidate, updates: bool) -> Value {
    let mut view = described(candidate);
    if updates {
        view["updates_accepted"] = json!(true);
    }
    view
}

impl Lesson {
    fn is(&self, id: &str) -> bool {
        self.candidate.id.to_string() == id
    }

    pub(super) fn relies_on(&self, decision: ContentDigest) -> bool {
        holds(&self.candidate.sources, decision)
    }

    pub(super) fn names(&self, decision: ContentDigest) -> bool {
        self.relies_on(decision) || holds(&self.candidate.conflicts, decision)
    }

    /// For the owner only, because of the own wording.
    pub(super) fn view(&self) -> Value {
        let mut view = described(&self.candidate);
        view["wording"] = json!(self.wording);
        view["revision"] = json!(self.revision);
        view
    }

    /// `revision` is that of the state which holds this lesson.
    pub(super) fn valid(&self, field: Field, a: &Assignment, revision: u64) -> Result<bool> {
        let candidate = &self.candidate;
        let decided = |row: &LessonSource| {
            a.decisions.iter().find(|d| {
                d.usage != DodDecisionUse::Ignore && source(d).is_ok_and(|id| id == row.digest)
            })
        };
        let of_operator = |row: &&LessonSource| row.origin == Origin::OperatorDecision;
        let context = candidate
            .sources
            .iter()
            .find(of_operator)
            .and_then(decided)
            .map(|d| d.context);
        let subject = candidate.kind.subject(candidate.incident, context);
        Ok(candidate.kind.field() == field
            // A forgotten or ignored decision leaves no lesson behind.
            && candidate
                .sources
                .iter()
                .chain(&candidate.conflicts)
                .filter(of_operator)
                .all(|row| decided(row).is_some())
            && (1..=MAX_SUPPORT).contains(&candidate.sources.len())
            && candidate.conflicts.len() <= MAX_SUPPORT
            && distinct(&candidate.sources)
            && distinct(&candidate.conflicts)
            && self.wording.as_deref().is_none_or(note)
            && (1..=revision).contains(&self.revision)
            && candidate.id == candidate.kind.id(&a.principal.rule, subject)?)
    }
}

/// Where a derived candidate stands with the owner.
pub(super) enum Standing {
    Open { updates: bool },
    Accepted,
    Declined,
    Disabled,
}

fn own_text(text: Option<&str>) -> Result<Option<String>> {
    if text.is_some_and(|text| !note(text)) {
        return Err(denied(
            "Eigener Text benötigt 1 bis 240 Byte ohne Steuerzeichen und ohne Leerzeichen am Rand.",
        ));
    }
    Ok(text.map(str::to_owned))
}

impl Preferences {
    fn live(&self, field: Field, at: i64) -> Option<&Policy> {
        self.fields
            .iter()
            .find(|p| p.field == field && at < p.expires_unix)
    }

    pub(super) fn standing(&self, candidate: &LearningCandidate, at: i64) -> Standing {
        let Some(policy) = self.live(candidate.kind.field(), at) else {
            return Standing::Disabled;
        };
        let held = policy
            .lessons
            .iter()
            .find(|lesson| lesson.candidate.id == candidate.id);
        match held {
            Some(lesson) if lesson.candidate.same_basis(candidate) => Standing::Accepted,
            Some(_) => Standing::Open { updates: true },
            None if self.declined.contains(&candidate.id) => Standing::Declined,
            None => Standing::Open { updates: false },
        }
    }

    /// Keeps an answered candidate from coming back as open. The oldest entry
    /// makes room, so this never refuses.
    pub(super) fn decline(&mut self, id: ContentDigest) {
        if self.declined.contains(&id) {
            return;
        }
        self.declined.push(id);
        let over = self.declined.len().saturating_sub(MAX_DECLINED);
        self.declined.drain(..over);
    }

    fn changeable(&mut self, field: Field, at: i64) -> Result<&mut Policy> {
        let policy = self.active_mut(field, at).map_err(|_| {
            denied("Dieses Lernfeld ist nicht freigegeben oder abgelaufen. Zuerst das Feld mit preferences enable freigeben.")
        })?;
        if policy.pinned {
            return Err(denied(
                "Dieses Feld ist vor Änderungen geschützt. Zuerst den Schutz mit preferences unpin lösen.",
            ));
        }
        Ok(policy)
    }

    /// Without a new wording an earlier one of the same lesson stays.
    pub(super) fn accept(
        &mut self,
        candidate: LearningCandidate,
        wording: Option<&str>,
        revision: u64,
        at: i64,
    ) -> Result<Value> {
        let wording = own_text(wording)?;
        let id = candidate.id;
        let policy = self.changeable(candidate.kind.field(), at)?;
        let held = policy
            .lessons
            .iter()
            .position(|lesson| lesson.candidate.id == id);
        if held.is_none() && policy.lessons.len() >= MAX_LESSONS {
            return Err(denied(
                "Das Feld hat die Höchstzahl von 6 Einträgen erreicht. Zuerst einen Eintrag mit preferences remove entfernen.",
            ));
        }
        let wording =
            wording.or_else(|| held.and_then(|index| policy.lessons[index].wording.clone()));
        let lesson = Lesson {
            candidate,
            wording,
            revision,
        };
        let mut view = json!({
            "lesson":lesson.view(), "updates_accepted":held.is_some(), "changes_proposal":false,
        });
        show_end(&mut view, "expires_unix", policy.expires_unix);
        if let Some(index) = held {
            let old = &mut policy.lessons[index];
            if old.candidate != lesson.candidate || old.wording != lesson.wording {
                *old = lesson;
            }
        } else {
            policy.lessons.push(lesson);
        }
        self.declined.retain(|declined| *declined != id);
        Ok(view)
    }

    pub(super) fn reject(&mut self, candidate: &LearningCandidate, at: i64) -> Result<Value> {
        let policy = self.changeable(candidate.kind.field(), at)?;
        if policy
            .lessons
            .iter()
            .any(|lesson| lesson.candidate.id == candidate.id)
        {
            return Err(denied(
                "Dieser Vorschlag ist bereits angenommen. Den Eintrag mit preferences remove entfernen.",
            ));
        }
        self.decline(candidate.id);
        Ok(json!({"rejected":described(candidate), "changes_proposal":false}))
    }

    pub(super) fn reword(
        &mut self,
        id: &str,
        wording: Option<&str>,
        revision: u64,
        at: i64,
    ) -> Result<Value> {
        let wording = own_text(wording)?;
        let field = self
            .fields
            .iter()
            .find(|p| p.lessons.iter().any(|lesson| lesson.is(id)))
            .map(|p| p.field)
            .ok_or(HostError::NotFound)?;
        let lesson = self
            .changeable(field, at)?
            .lessons
            .iter_mut()
            .find(|lesson| lesson.is(id))
            .ok_or(HostError::NotFound)?;
        let previous = lesson.wording.clone();
        if previous != wording {
            lesson.wording = wording;
            lesson.revision = revision;
        }
        Ok(json!({"lesson":lesson.view(), "previous_wording":previous, "changes_proposal":false}))
    }

    /// Also for a pinned or ended field.
    pub(super) fn remove(&mut self, id: &str) -> Result<Value> {
        let lesson = self
            .fields
            .iter_mut()
            .find_map(|p| {
                let index = p.lessons.iter().position(|lesson| lesson.is(id))?;
                Some(p.lessons.remove(index))
            })
            .ok_or(HostError::NotFound)?;
        self.decline(lesson.candidate.id);
        Ok(json!({"removed":lesson.view()}))
    }
}

/// Whether this assignment lets its stored incidents be used for learning.
pub(super) fn entitled(locked: &Locked<'_>, a: &Assignment) -> Result<()> {
    if locked.rule != a.principal.rule {
        return Err(denied(&format!(
            "Lernen ist nur für die führende Regel {} dieser Zuweisung verfügbar.",
            a.principal.rule
        )));
    }
    if a.terms
        .as_ref()
        .is_some_and(|terms| !terms.scope.sources.is_empty())
    {
        return Err(denied(
            "Diese Zuweisung gilt nur für einzelne Sensoren. Ein gespeicherter Vorfall nennt keinen Sensor, deshalb sind damit keine Lernvorschläge möglich.",
        ));
    }
    let finding = DodFinding {
        rule: &locked.rule,
        sensor: None,
    };
    a.authorize_duty(&locked.principal, Some(Duty::Learn), &finding, now())
        .map(|_| ())
}

pub(super) fn concerns(record: &IncidentRecord, rule: &str) -> bool {
    record.occurrences.iter().any(|row| row.rule == rule)
}

fn named(locked: &Locked<'_>, incident: &str) -> Result<IncidentRecord> {
    let record = assessment::named(locked, incident)?;
    if !concerns(&record, &locked.rule) {
        return Err(denied("Der Vorfall enthält keinen Befund dieser Regel."));
    }
    Ok(record)
}

/// Only a plan which was verified once. No plan and an unreadable one give no
/// lesson, and without the duty to recover it is not even read.
fn verified(locked: &Locked<'_>, a: &Assignment, record: &IncidentRecord) -> Option<Recovery> {
    a.grant.as_ref().filter(|grant| grant.recover)?;
    let view = recovery::view(locked, Some(record));
    let reopened = match view["state"].as_str()? {
        "recovered" => false,
        "reopened" => true,
        _ => return None,
    };
    Some(Recovery {
        reopened,
        plan: view["plan_digest"].as_str()?.parse().ok()?,
        verified_unix: view["verification"]["at"].as_i64(),
    })
}

pub(super) fn reflected(
    locked: &Locked<'_>,
    a: &Assignment,
    record: &IncidentRecord,
) -> Result<Vec<LearningCandidate>> {
    let preferences = &locked.current.preferences;
    // Decisions of several people are no input. The other rules still run.
    let decisions = preferences.attributable(a, now()).unwrap_or_default();
    reflection::reflect(&Material {
        record,
        rule: &locked.rule,
        decisions: &decisions,
        recovery: verified(locked, a, record),
    })
}

/// Shows the candidates which an incident leaves open, right after it changed.
/// It stores nothing, and a failure never ends the command.
pub(in crate::personal_uia_defense) fn suggest(
    result: &mut Value,
    locked: &Locked<'_>,
    a: &Assignment,
    record: &IncidentRecord,
) {
    let at = now();
    let preferences = &locked.current.preferences;
    if !FIELDS
        .iter()
        .any(|field| preferences.live(*field, at).is_some())
        || !concerns(record, &locked.rule)
        || entitled(locked, a).is_err()
    {
        return;
    }
    let Ok(candidates) = reflected(locked, a, record) else {
        result["learning"] = json!({"state":"unknown"});
        return;
    };
    let open: Vec<_> = candidates
        .iter()
        .filter_map(|candidate| match preferences.standing(candidate, at) {
            Standing::Open { updates } => Some(offer(candidate, updates)),
            Standing::Accepted | Standing::Declined | Standing::Disabled => None,
        })
        .collect();
    if !open.is_empty() {
        result["learning"] = json!({
            "open":open, "changes_proposal":false, "approval":"preferences accept",
        });
    }
}

/// Runs under a state that is confirmed again after the gateway was asked.
fn confirmed<T>(
    session: &Session<'_>,
    receipt: Option<&str>,
    operation: impl FnOnce(&Locked<'_>, &Assignment, &Frame) -> Result<T>,
) -> Result<T> {
    let state = session.locked(|locked| {
        let a = session.require(&locked, &locked.current)?;
        if receipt.is_some_and(|id| {
            !a.decisions
                .iter()
                .any(|d| d.receipt.request.request_id == id)
        }) {
            return Err(HostError::NotFound);
        }
        Ok(locked.current)
    })?;
    let frame = session.frame(receipt.map(str::to_owned))?;
    session.locked(|locked| {
        let a = session.require(&locked, &state)?;
        frame.revalidate(&a.source)?;
        operation(&locked, a, &frame)
    })
}

/// The candidate as the incident supports it now.
pub(super) fn offered(
    locked: &Locked<'_>,
    a: &Assignment,
    incident: &str,
    candidate: &str,
) -> Result<LearningCandidate> {
    entitled(locked, a)?;
    let record = named(locked, incident)?;
    reflected(locked, a, &record)?
        .into_iter()
        .find(|row| row.id.to_string() == candidate)
        .ok_or(HostError::NotFound)
}

/// Only for commands which add content. One that shrinks the state passes.
pub(super) fn fits(locked: &Locked<'_>, next: &State) -> Result<()> {
    let size = |state: &State| {
        serde_json::to_vec(state)
            .map(|bytes| bytes.len())
            .map_err(|_| denied("DoD-Prüfdaten sind ungültig."))
    };
    let wanted = size(next)?;
    if wanted > MAX_STORED && wanted > size(&locked.current)? {
        return Err(denied(
            "Der Lernspeicher ist voll. Zuerst nicht mehr benötigte Einträge entfernen.",
        ));
    }
    Ok(())
}

fn review(locked: &Locked<'_>, a: &Assignment, incident: Option<&str>) -> Result<Value> {
    entitled(locked, a)?;
    let at = now();
    let preferences = &locked.current.preferences;
    let records = if let Some(id) = incident {
        vec![named(locked, id)?]
    } else {
        let mut records = assessment::recorded(locked)?;
        records.retain(|record| concerns(record, &locked.rule));
        records.sort_by_key(|record| (Reverse(record.updated_unix), record.id));
        records
    };
    let mut seen = BTreeSet::new();
    let (mut open, mut declined) = (Vec::new(), Vec::new());
    for record in &records {
        for candidate in reflected(locked, a, record)? {
            // The newest incident speaks for a lesson of several ones.
            if !seen.insert(candidate.id) {
                continue;
            }
            match preferences.standing(&candidate, at) {
                Standing::Open { updates } => open.push(offer(&candidate, updates)),
                Standing::Declined => declined.push(offer(&candidate, false)),
                Standing::Accepted | Standing::Disabled => {}
            }
        }
    }
    let total = open.len() + declined.len();
    open.truncate(MAX_SHOWN);
    declined.truncate(MAX_SHOWN - open.len());
    let omitted = total - open.len() - declined.len();
    let (live, disabled): (Vec<Field>, Vec<Field>) = FIELDS
        .iter()
        .copied()
        .partition(|field| preferences.live(*field, at).is_some());
    let accepted: Vec<_> = live
        .iter()
        .filter_map(|field| preferences.live(*field, at))
        .flat_map(|policy| &policy.lessons)
        .map(Lesson::view)
        .collect();
    Ok(json!({
        "state":"lesson_review", "revision":locked.current.revision, "open":open,
        "declined":declined, "omitted":omitted, "accepted":accepted,
        "disabled_fields":disabled, "changes_proposal":false, "automatic_answer":false,
        "approval":"preferences accept",
    }))
}

/// The outcome which the stored incidents show for this decision.
fn proven(locked: &Locked<'_>, decision: &Decision) -> Result<Option<reflection::DecisionOutcome>> {
    let records = assessment::recorded(locked)?;
    let Some(record) = records
        .iter()
        .find(|record| reflection::answered(record, decision).is_some())
    else {
        return Ok(None);
    };
    reflection::outcome(record, decision)
}

/// Changes only the note and the read outcome. The decision itself, its receipt
/// and every observation of it stay as they are.
fn annotate(
    locked: &Locked<'_>,
    decision: &Decision,
    rationale: Option<&str>,
    clear: bool,
    review: &DodReview,
) -> Result<Value> {
    let text = own_text(rationale)?;
    let read = match proven(locked, decision) {
        // Taking the own text back needs no readable incident store.
        Err(_) if clear => None,
        read => read?,
    };
    let receipt = &decision.receipt.request.request_id;
    let mut next = locked.current.revised()?;
    let noted = next
        .edit(&locked.principal)?
        .decisions
        .iter_mut()
        .find(|d| d.receipt.request.request_id == *receipt)
        .ok_or(HostError::NotFound)?;
    if clear || text.is_some() {
        noted.rationale = text;
    }
    // A receipt which is no longer retained takes nothing back.
    if read.is_some() {
        noted.outcome = read;
    }
    let details = json!({
        "request_id":receipt, "rationale":noted.rationale, "outcome":noted.outcome,
        "original_decision_changed":false, "authority_changed":false,
    });
    // `publish` compares only the preferences.
    if next.assignment == locked.current.assignment {
        return Ok(json!({
            "state":"unchanged", "revision":locked.current.revision, "details":details,
        }));
    }
    // A newly read outcome must not block the withdrawal of the own text.
    if !clear {
        fits(locked, &next)?;
    }
    commit(locked, next, "decision_note", review, details)
}

pub(super) fn run(session: &Session<'_>, change: &Change) -> Result<Value> {
    match change {
        Change::Review { incident } => confirmed(session, None, |locked, a, _| {
            review(locked, a, incident.as_deref())
        }),
        Change::Accept {
            incident,
            candidate,
            wording,
            review,
        } => confirmed(session, None, |locked, a, _| {
            let found = offered(locked, a, incident, candidate)?;
            let mut next = locked.current.revised()?;
            let view = next
                .preferences
                .accept(found, wording.as_deref(), next.revision, now())?;
            fits(locked, &next)?;
            publish(locked, next, review, "accept_lesson", view)
        }),
        Change::Reject {
            incident,
            candidate,
            review,
        } => confirmed(session, None, |locked, a, _| {
            let found = offered(locked, a, incident, candidate)?;
            let mut next = locked.current.revised()?;
            let view = next.preferences.reject(&found, now())?;
            publish(locked, next, review, "reject_lesson", view)
        }),
        Change::Reword {
            lesson,
            wording,
            review,
        } => confirmed(session, None, |locked, _, _| {
            let mut next = locked.current.revised()?;
            let view = next
                .preferences
                .reword(lesson, wording.as_deref(), next.revision, now())?;
            fits(locked, &next)?;
            publish(locked, next, review, "reword_lesson", view)
        }),
        // Like Clear, for the matching owner in every state of the assistant.
        Change::Remove { lesson, review } => session.locked(|locked| {
            let mut next = locked.current.revised()?;
            next.edit(&locked.principal)?;
            let view = next.preferences.remove(lesson)?;
            publish(&locked, next, review, "remove_lesson", view)
        }),
        Change::Annotate {
            receipt,
            rationale,
            clear_rationale,
            review,
        } => confirmed(session, Some(receipt.as_str()), |locked, a, frame| {
            let decision = retained(a, frame, now())?
                .into_iter()
                .find(|d| d.receipt.request.request_id == *receipt)
                .ok_or(HostError::Revoked)?;
            annotate(
                locked,
                decision,
                rationale.as_deref(),
                *clear_rationale,
                review,
            )
        }),
        _ => Err(HostError::Revoked),
    }
}

#[cfg(test)]
mod tests;
