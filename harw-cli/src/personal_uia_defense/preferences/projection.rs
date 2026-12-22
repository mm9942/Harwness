//! A recommendation keeps its current evidence and independent approvals.
//! These past-tense annotations cannot change its action or disposition.

use super::*;
use harw_protocol::dod::{FeedCursor, TriageAnswer};

pub(in crate::personal_uia_defense) fn actor(
    frame: &Frame,
    receipt: &AnswerReceipt,
) -> Result<ContentDigest> {
    let inbox = frame.inbox()?;
    let actor = inbox
        .answer_scope
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or(HostError::Revoked)?;
    if inbox.receipt.as_ref() != Some(receipt)
        || receipt.validate().is_err()
        || receipt.accepted_unix > inbox.as_of_unix
        || receipt.request.ticket.owner_epoch != inbox.owner_epoch
    {
        return Err(HostError::Revoked);
    }
    digest(&("harw.dod.preference.actor/v1", &inbox.owner_epoch, actor))
}

fn current_actor(a: &Assignment, frame: &Frame, at: i64) -> Result<ContentDigest> {
    let receipt = frame.inbox()?.receipt.as_ref().ok_or(HostError::Revoked)?;
    let subject = actor(frame, receipt)?;
    if !a
        .decisions
        .iter()
        .any(|d| d.actor == Some(subject) && d.receipt == *receipt && at < d.expires_unix)
        || !a
            .grant
            .as_ref()
            .is_some_and(|grant| grant.learn && at < grant.expires_unix)
    {
        return Err(HostError::Revoked);
    }
    Ok(subject)
}

pub(in crate::personal_uia_defense) fn retained<'s>(
    a: &'s Assignment,
    frame: &Frame,
    at: i64,
) -> Result<Vec<&'s Decision>> {
    frame.revalidate(&a.source)?;
    if a.decisions.is_empty() {
        return Ok(vec![]);
    }
    let subject = current_actor(a, frame, at)?;
    Ok(a.decisions
        .iter()
        .filter(|d| d.actor == Some(subject) && d.expires_unix > at)
        .collect())
}

pub(super) fn show(locked: &Locked<'_>, frame: &Frame) -> Result<Value> {
    let at = now();
    let a = locked.current.current(&locked.principal)?;
    let decisions = retained(a, frame, at)?;
    let fields=locked.current.preferences.fields.iter().map(|p|{
        let rows=p.rows.iter().filter_map(|row|{
            if p.expires_unix<=at {return None;}
            let d=matching(&a.decisions,row).ok()?;
            if !decisions.contains(&d) {return None;}
            Some(json!({"id":row.id,"revision":row.revision,"value":row.value,"context":d.context,
                "position":d.position,"request_id":d.receipt.request.request_id,"accepted_unix":d.receipt.accepted_unix}))
        }).collect::<Vec<_>>();
        let mut view=json!({"field":p.field,"active":at<p.expires_unix,"pinned":p.pinned,"observations":rows});
        if learns(p.field) && at<p.expires_unix {
            view["lessons"]=json!(p.lessons.iter().map(Lesson::view).collect::<Vec<_>>());
        }
        show_end(&mut view,"expires_unix",p.expires_unix);
        view
    }).collect::<Vec<_>>();
    let decisions: Vec<_> = decisions.into_iter().map(Decision::view).collect();
    Ok(
        json!({"state":"reviewed_local_history","revision":locked.current.revision,
        "scope":locked.principal,"fields":fields,"decision_receipts":decisions,
        "automatic_answer":false,"defense_authority":false,"delegation_changed":false}),
    )
}

struct Holdout<'a> {
    context: ContentDigest,
    position: &'a FeedCursor,
    finding: &'a str,
    record: &'a str,
    observed_unix: i64,
    now: i64,
    actor: ContentDigest,
}

impl Holdout<'_> {
    fn eligible(&self, d: &Decision) -> bool {
        d.actor == Some(self.actor)
            && d.usage != DodDecisionUse::Ignore
            && d.context == self.context
            && d.position.instance == self.position.instance
            && d.position.sequence < self.position.sequence
            && d.receipt.request.ticket.finding_id != self.finding
            && d.receipt.request.ticket.record_digest != self.record
            && d.receipt.accepted_unix <= self.observed_unix
            && d.expires_unix > self.now
    }
}

fn one_off(policy: &Policy, d: &Decision) -> bool {
    policy.field == Field::DecisionPattern
        && policy
            .rows
            .iter()
            .any(|row| row.value == Choice::OneOff && source(d).is_ok_and(|id| row.source == id))
}

fn summarize(p: &Policy, prior: &[&Decision], at: i64) -> Option<Value> {
    if p.expires_unix <= at {
        return None;
    }
    let mut support = Vec::new();
    let mut first: Option<(Choice, Option<TriageAnswer>)> = None;
    let mut conflict = false;
    for row in &p.rows {
        let Some(decision) = prior
            .iter()
            .find(|d| source(d).is_ok_and(|id| id == row.source))
        else {
            continue;
        };
        if row.value == Choice::OneOff {
            continue;
        }
        let value = (
            row.value,
            (row.value == Choice::Observed).then_some(decision.receipt.request.answer),
        );
        conflict |= first.is_some_and(|earlier| earlier != value);
        first = Some(value);
        support.push(
            json!({"request_id":decision.receipt.request.request_id,"observation":row.id,
            "decided_unix":decision.receipt.accepted_unix,"occurrence":decision.position}),
        );
    }
    let (choice, answer) = first?;
    let evidence_only = answer.is_some() && support.len() < 2;
    let confidence = if conflict {
        "conflicting_evidence"
    } else if evidence_only {
        "single_decision"
    } else if answer.is_some() {
        "tentative_pattern"
    } else {
        "explicit_owner_preference"
    };
    let mut view = json!({"field":p.field,"support":support,"confidence":confidence});
    show_end(&mut view, "valid_until_unix", p.expires_unix);
    if !conflict && !evidence_only {
        if let Some(answer) = answer {
            view["historical_choice"] = json!(answer);
        } else {
            view["presentation"] = json!(choice);
        }
    }
    Some(view)
}

fn project(a: &Assignment, policies: &Preferences, target: Holdout<'_>) -> (Value, Value) {
    let mut visible: Vec<_> = a
        .decisions
        .iter()
        .filter(|decision| {
            target.eligible(decision)
                && !policies
                    .fields
                    .iter()
                    .any(|p| p.expires_unix > target.now && one_off(p, decision))
        })
        .collect();
    visible.sort_by_key(|decision| decision.usage != DodDecisionUse::Pin);
    let summary = policies
        .fields
        .iter()
        .filter_map(|p| summarize(p, &visible, target.now))
        .collect::<Vec<_>>();
    let visible: Vec<_> = visible.into_iter().map(Decision::view).collect();
    (
        json!(visible),
        json!({"fields":summary,"automatic_answer":false,"changes_proposal":false,
        "requires_independent_review":true,"authority_changed":false}),
    )
}

impl Preferences {
    /// Whether the owner excluded this decision as a precedent.
    pub(in crate::personal_uia_defense) fn is_one_off(&self, decision: &Decision, at: i64) -> bool {
        self.fields
            .iter()
            .any(|policy| policy.expires_unix > at && one_off(policy, decision))
    }

    /// The usable decisions, as long as they all belong to one person. None
    /// for several people and for none. One-off decisions are left out.
    pub(super) fn attributable<'s>(
        &self,
        a: &'s Assignment,
        at: i64,
    ) -> Option<Vec<&'s Decision>> {
        let usable: Vec<_> = a
            .decisions
            .iter()
            .filter(|d| {
                d.expires_unix > at && d.usage != DodDecisionUse::Ignore && d.actor.is_some()
            })
            .collect();
        let actor = usable.first()?.actor;
        if usable.iter().any(|d| d.actor != actor) {
            return None;
        }
        Some(
            usable
                .into_iter()
                .filter(|d| !self.is_one_off(d, at))
                .collect(),
        )
    }

    /// Reviewed choices to explain in the chat, one entry per live field, then
    /// accepted lessons as kinds and counts only. A chat has no receipt of the
    /// current operator, so this only accepts decisions of one person and
    /// names none of them. None without such a person and without a lesson.
    /// Unlike [`advice`] it never accompanies a proposal. This can leave the
    /// machine, so no text, note, id, digest or incident belongs in here.
    pub(in crate::personal_uia_defense) fn reviewed(
        &self,
        a: &Assignment,
        at: i64,
    ) -> Option<Value> {
        let grant = a
            .grant
            .as_ref()
            .filter(|grant| grant.learn && at < grant.expires_unix)?;
        let lessons: Vec<_> = self
            .fields
            .iter()
            .filter(|p| p.expires_unix > at && !p.lessons.is_empty())
            .map(counted)
            .collect();
        let Some(prior) = self.attributable(a, at) else {
            if lessons.is_empty() {
                return None;
            }
            let mut fields = Vec::new();
            if !a.decisions.is_empty() {
                let mut entry =
                    json!({"field":Field::DecisionPattern, "confidence":"not_attributable"});
                show_end(&mut entry, "valid_until_unix", grant.expires_unix);
                fields.push(entry);
            }
            fields.extend(lessons);
            return Some(json!(fields));
        };
        let mut fields: Vec<_> = self
            .fields
            .iter()
            .filter_map(|p| {
                let mut view = summarize(p, &prior, at)?;
                view["support"] = json!(view["support"].as_array().map_or(0, Vec::len));
                Some(view)
            })
            .collect();
        fields.extend(lessons);
        Some(json!(fields))
    }
}

/// The lessons of one field without anything that names a case or a text.
fn counted(policy: &Policy) -> Value {
    let rows: Vec<_> = policy
        .lessons
        .iter()
        .map(|lesson| {
            let candidate = &lesson.candidate;
            let mut row = json!(candidate.kind);
            row["support"] = json!(candidate.sources.len());
            row["conflicts"] = json!(candidate.conflicts.len());
            row["confidence"] = json!(candidate.confidence());
            row
        })
        .collect();
    let mut view = json!({"field":policy.field, "lessons":rows});
    show_end(&mut view, "valid_until_unix", policy.expires_unix);
    view
}

/// Accepted lessons of other incidents, beside the unchanged proposal.
pub(super) fn accepted(
    preferences: &Preferences,
    incident: Option<ContentDigest>,
    at: i64,
) -> Option<Value> {
    let lessons: Vec<_> = preferences
        .fields
        .iter()
        .filter(|p| p.expires_unix > at)
        .flat_map(|p| &p.lessons)
        .filter(|lesson| Some(lesson.candidate.incident) != incident)
        .map(Lesson::view)
        .collect();
    (!lessons.is_empty()).then(|| json!({"lessons":lessons, "changes_proposal":false}))
}

/// `incident` is the record of this finding, None while it is unknown.
pub(in crate::personal_uia_defense) fn advice(
    result: &mut Value,
    locked: &Locked<'_>,
    action: &Action,
    frame: &Frame,
    evidence: &Evidence,
    incident: Option<ContentDigest>,
) -> Result<()> {
    let a = locked.current.current(&locked.principal)?;
    let at = now();
    if a.grant
        .as_ref()
        .is_some_and(|g| g.learn && g.recommend && at < g.expires_unix)
        && locked.rule == a.principal.rule
        && let Some(lessons) = accepted(&locked.current.preferences, incident, at)
    {
        result["accepted_lessons"] = lessons;
    }
    if !a
        .grant
        .as_ref()
        .is_some_and(|g| g.learn && g.recommend && at < g.expires_unix)
        || evidence.gap
        || !evidence.sensor_bound
        || evidence.coverage_incomplete
        || evidence.unresolved()
        || evidence.basis != Some(FindingBasis::Observed)
        || evidence.target.is_none()
        || evidence.live.is_none()
        || a.decisions.is_empty()
    {
        return Ok(());
    }
    let Ok(subject) = current_actor(a, frame, at) else {
        return Ok(());
    };
    let record = evidence.record.to_string();
    let target = Holdout {
        context: evidence.context()?,
        position: &evidence.position,
        finding: &evidence.finding,
        record: &record,
        observed_unix: evidence.observed_unix,
        now: at,
        actor: subject,
    };
    let (decisions, summary) = project(a, &locked.current.preferences, target);
    frame.revalidate(&a.source)?;
    a.authorize(&locked.principal, action, now())?;
    result["previous_one_off_decisions"] = decisions;
    result["preference_context"] = summary;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod reviewed_tests {
    use harw_protocol::dod::{AnswerDisposition, AnswerRequest, QuestionTicket};

    use super::*;
    use crate::personal_uia_defense::{Duty, state::fixture};

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const ALLOW: TriageAnswer = TriageAnswer::AllowCurrent;
    const LOW: TriageAnswer = TriageAnswer::TreatAsLow;

    fn decision(index: u8, answer: TriageAnswer) -> Decision {
        let dispatcher = "0b4dac99-8300-42da-bb65-c44740a638d4";
        Decision {
            context: ContentDigest::of(b"context"),
            position: FeedCursor {
                instance: dispatcher.into(),
                sequence: index.into(),
            },
            receipt: AnswerReceipt {
                request: AnswerRequest {
                    request_id: format!("01234567-89ab-4cde-afe1-{index:012}"),
                    ticket: QuestionTicket {
                        owner_epoch: dispatcher.into(),
                        finding_id: format!("01234567-89ab-4cde-aed1-{index:012}"),
                        record_digest: ContentDigest::of(&[index]).to_string(),
                        revision: index.into(),
                    },
                    answer,
                },
                accepted_unix: 10 + i64::from(index),
                disposition: AnswerDisposition::SkippedCurrentTriage,
            },
            expires_unix: 80,
            usage: DodDecisionUse::Normal,
            actor: Some(ContentDigest::of(b"operator")),
            rationale: None,
            outcome: None,
        }
    }

    /// Every decision is an observed choice of one field until 70.
    fn learned(duty: Duty, decisions: Vec<Decision>) -> TestResult<(Assignment, Preferences)> {
        let principal = fixture::principal("assistant-a", "exec")?;
        let state =
            fixture::assigned(&principal, None, 90)?.granted(&principal, &[duty], 80, 10)?;
        let mut a = state.current(&principal)?.clone();
        a.decisions = decisions;
        let mut rows = Vec::new();
        for d in &a.decisions {
            rows.push(Observation {
                source: source(d)?,
                value: Choice::Observed,
                revision: 1,
                id: ContentDigest::of(b"row"),
            });
        }
        let mut preferences = Preferences::default();
        preferences.fields.push(Policy {
            field: Field::DecisionPattern,
            enrollment: ContentDigest::of(b"enrollment"),
            expires_unix: 70,
            pinned: false,
            rows,
            lessons: Vec::new(),
        });
        Ok((a, preferences))
    }

    fn view(decisions: Vec<Decision>) -> TestResult<Option<Value>> {
        let (a, preferences) = learned(Duty::Learn, decisions)?;
        Ok(preferences.reviewed(&a, 50))
    }

    #[test]
    fn a_chat_learns_the_strength_of_past_choices_but_no_receipt() -> TestResult {
        let single = view(vec![decision(1, ALLOW)])?.ok_or("single")?;
        assert_eq!(single[0]["confidence"], "single_decision");
        assert_eq!(single[0]["support"], 1);
        assert!(single[0].get("historical_choice").is_none());

        let pattern = view(vec![decision(1, ALLOW), decision(2, ALLOW)])?.ok_or("pattern")?;
        assert_eq!(pattern[0]["confidence"], "tentative_pattern");
        assert_eq!(pattern[0]["historical_choice"], "allow_current");
        assert_eq!(pattern[0]["support"], 2);
        assert_eq!(pattern[0]["valid_until_unix"], 70);
        let text = pattern.to_string();
        for hidden in ["01234567", "request_id", "occurrence", "decided_unix"] {
            assert!(!text.contains(hidden), "{hidden}");
        }

        let conflict = view(vec![decision(1, ALLOW), decision(2, LOW)])?.ok_or("conflict")?;
        assert_eq!(conflict[0]["confidence"], "conflicting_evidence");
        assert!(conflict[0].get("historical_choice").is_none());
        Ok(())
    }

    #[test]
    fn only_usable_decisions_of_one_person_count() -> TestResult {
        let mut other = decision(2, ALLOW);
        other.actor = Some(ContentDigest::of(b"another operator"));
        assert!(view(vec![decision(1, ALLOW), other.clone()])?.is_none());

        // An ignored or expired decision neither supports nor contradicts.
        other.usage = DodDecisionUse::Ignore;
        let mut expired = decision(3, LOW);
        expired.expires_unix = 50;
        let kept = view(vec![decision(1, ALLOW), other.clone(), expired.clone()])?;
        let kept = kept.ok_or("kept")?;
        assert_eq!(kept[0]["confidence"], "single_decision");
        assert_eq!(kept[0]["support"], 1);
        assert!(view(vec![other, expired])?.is_none());

        // Neither another duty nor an ended grant or field shows anything.
        let (a, preferences) = learned(Duty::Orient, vec![decision(1, ALLOW)])?;
        assert!(preferences.reviewed(&a, 50).is_none());
        let (a, preferences) = learned(Duty::Learn, vec![decision(1, ALLOW)])?;
        assert_eq!(preferences.reviewed(&a, 70), Some(json!([])));
        assert!(preferences.reviewed(&a, 80).is_none());
        Ok(())
    }
}
