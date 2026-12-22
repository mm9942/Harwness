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

pub(in crate::personal_uia_defense) fn advice(
    result: &mut Value,
    locked: &Locked<'_>,
    action: &Action,
    frame: &Frame,
    evidence: &Evidence,
) -> Result<()> {
    let a = locked.current.current(&locked.principal)?;
    let at = now();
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
