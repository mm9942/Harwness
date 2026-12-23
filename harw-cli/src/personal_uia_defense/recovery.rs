//! The recovery plan of one incident. The assistant view only proposes. Every
//! change is an owner command with its own preview and confirmation, and the
//! steps themselves happen outside of Harw. Nothing here starts, stops or
//! releases anything, and only an own reading of the new target counts as
//! recovered.

mod plan;
mod store;
mod target;
#[cfg(test)]
mod tests;

use harw_protocol::dod::{
    Snapshot,
    incident::{EvidenceSource, IncidentReceipt, IncidentRecord, RecoveryPlanRef},
};
use harw_runtime::dod_watch::record_recovery;
use harw_session_host::HostError;
use harw_types::ContentDigest;
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    DodFinding, DodReview, Result, Session, assessment, commit, denied, digest,
    state::{Assignment, Duty, Locked, State, now},
};
use crate::{
    cli::{
        DodRecoveryAction, DodRecoveryExecutor, DodRecoveryOmission, DodRecoveryOutcome,
        DodRecoveryReferences,
    },
    personal_uia_grant::require_delegate_owner,
};
use plan::{Baseline, Blocker, MAX_STEPS, RecoveryPlan, StepEvent, StepKind, Verification};
use store::{Found, Writer};
use target::{Reading, Unmet};

/// How long a fresh start has to last before it can be verified.
const STABLE_SECS: i64 = 60;

/// Never part of the check. The output names them, so that a passed one is not
/// read as more than it is.
const NOT_CHECKED: [&str; 3] = ["service_answer", "network_state", "filesystem"];

pub(super) fn run(session: &Session<'_>, action: &DodRecoveryAction) -> Result<Value> {
    match action {
        DodRecoveryAction::Plan {
            incident,
            references,
            review,
        } => plan(session, incident, references, review),
        DodRecoveryAction::ApproveStep {
            incident,
            step,
            review,
        } => approve(session, incident, step, review),
        DodRecoveryAction::RecordStep {
            incident,
            step,
            outcome,
            executor,
            evidence,
            review,
        } => {
            let report = Report {
                outcome: *outcome,
                executor: *executor,
                evidence: evidence.as_deref(),
            };
            record_step(session, incident, step, &report, review)
        }
        DodRecoveryAction::Verify { incident, review } => verify(session, incident, review),
    }
}

/// The duty and the incident for one command, checked under the same lock.
fn entitled<'s>(
    session: &Session<'_>,
    locked: &'s Locked<'_>,
    expected: &State,
    incident: &str,
) -> Result<(&'s Assignment, IncidentRecord)> {
    let assignment = session.require(locked, expected)?;
    let record = assessment::named(locked, incident)?;
    permitted(assignment, locked, &record)?;
    Ok((assignment, record))
}

fn permitted(assignment: &Assignment, locked: &Locked<'_>, record: &IncidentRecord) -> Result<()> {
    if !record.occurrences.iter().any(|row| row.rule == locked.rule) {
        return Err(denied("Der Vorfall enthält keinen Befund dieser Regel."));
    }
    if assignment
        .terms
        .as_ref()
        .is_some_and(|terms| !terms.scope.sources.is_empty())
    {
        return Err(denied(
            "Diese Zuweisung gilt nur für einzelne Sensoren. Ein gespeicherter Vorfall nennt keinen Sensor, deshalb ist damit kein Wiederherstellungsplan möglich.",
        ));
    }
    let finding = DodFinding {
        rule: &locked.rule,
        sensor: None,
    };
    assignment
        .authorize_duty(&locked.principal, Some(Duty::Recover), &finding, now())
        .map(|_| ())
}

fn exact(id: &str) -> Result<ContentDigest> {
    id.parse::<ContentDigest>()
        .ok()
        .filter(|digest| digest.to_string() == id)
        .ok_or_else(|| denied("Schritt und Beleg benötigen ihre exakte ID."))
}

fn missing() -> HostError {
    denied("Zu diesem Vorfall gibt es noch keinen Wiederherstellungsplan.")
}

/// The one way to store a plan. A preview creates no file. The confirmation is
/// used up before the only write, and a failed write is never repeated.
fn change(
    locked: &Locked<'_>,
    record: &IncidentRecord,
    found: &Found,
    next: &RecoveryPlan,
    purpose: &str,
    review: &DodReview,
    requested: Value,
) -> Result<Value> {
    if !next.valid(record.id) {
        return Err(denied(
            "Angaben oder Umfang des Wiederherstellungsplans sind nicht zulässig.",
        ));
    }
    let held = found.plan.as_ref();
    // No time in here, otherwise the confirmation would never match.
    let details = json!({
        "incident":record.id, "held_plan":held.map(digest).transpose()?,
        "requested":requested, "executed":false,
    });
    let state = locked.current.revised()?;
    let mut view = if review.confirm.is_some() {
        let writer = Writer::hold(locked, record, held)?;
        let mut view = commit(locked, state, purpose, review, details)?;
        writer.save(next)?;
        view["state"] = json!("recovery_saved");
        // The plan is stored already, so a failure here is only shown.
        view["incident_reference"] = json!(refer(locked, record, next).is_ok());
        view
    } else {
        commit(locked, state, purpose, review, details)?
    };
    view["recovery"] = shown(Some(next), found.joined, record);
    Ok(view)
}

/// Lets a reader of the incident see that a plan exists and which one.
fn refer(locked: &Locked<'_>, record: &IncidentRecord, plan: &RecoveryPlan) -> Result<()> {
    let reference = RecoveryPlanRef {
        revision: plan.revision,
        digest: digest(plan)?,
    };
    record_recovery(&assessment::incident_owner(locked)?, record.id, reference)
        .map_err(assessment::incident_error)
}

type Named = fn(String, String, String) -> StepKind;

/// Every named reference as a step. A missing one stays missing.
fn steps(references: &DodRecoveryReferences, at: i64) -> Result<Vec<StepKind>> {
    let incomplete = || denied("Eine Referenz ist unvollständig.");
    let mut kinds = Vec::new();
    let known: [(&[String], Named); 3] = [
        (&references.package, |name, version, digest| {
            StepKind::Package {
                name,
                version,
                digest,
            }
        }),
        (&references.image, |name, version, digest| StepKind::Image {
            name,
            version,
            digest,
        }),
        (&references.configuration, |name, version, digest| {
            StepKind::Configuration {
                name,
                version,
                digest,
            }
        }),
    ];
    for (values, kind) in known {
        for row in values.chunks(3) {
            let [name, version, digest] = row else {
                return Err(incomplete());
            };
            kinds.push(kind(name.clone(), version.clone(), digest.clone()));
        }
    }
    for row in references.backup.chunks(4) {
        let [backup, scope, taken, digest] = row else {
            return Err(incomplete());
        };
        let taken_unix = taken
            .parse::<jiff::Timestamp>()
            .ok()
            .map(jiff::Timestamp::as_second)
            .filter(|taken| (1..at).contains(taken))
            .ok_or_else(|| {
                denied(
                    "Der Zeitpunkt der Sicherung muss ein RFC-3339-Zeitstempel in der Vergangenheit sein.",
                )
            })?;
        kinds.push(StepKind::RestoreData {
            backup: backup.clone(),
            scope: scope.clone(),
            taken_unix,
            digest: digest.clone(),
        });
    }
    kinds.extend(
        references
            .credential
            .iter()
            .map(|name| StepKind::RenewCredential { name: name.clone() }),
    );
    kinds.extend(references.target.iter().map(|target| StepKind::FreshStart {
        target: target.clone(),
    }));
    Ok(kinds)
}

fn accepted(references: &DodRecoveryReferences, at: i64) -> Result<Vec<StepKind>> {
    if *references == DodRecoveryReferences::default() {
        return Err(denied("Der Plan benötigt mindestens eine Angabe."));
    }
    let kinds = steps(references, at)?;
    if kinds.len() > MAX_STEPS {
        return Err(denied("Ein Plan umfasst höchstens 16 Schritte."));
    }
    if let Some(kind) = kinds.iter().find(|kind| !kind.valid()) {
        return Err(denied(if kind.fresh_start() {
            "Das Ziel benötigt seinen vollständigen Pfad unter /sys/fs/cgroup."
        } else {
            "Namen, Versionen und Umfang müssen kurz und eindeutig sein. Ein Digest beginnt mit sha256: oder sha512:."
        }));
    }
    let doubled = |index: usize, kind: &StepKind| kinds[..index].contains(kind);
    let omitted = &references.not_needed;
    if kinds
        .iter()
        .enumerate()
        .any(|(index, kind)| doubled(index, kind))
        || omitted
            .iter()
            .enumerate()
            .any(|(index, subject)| omitted[..index].contains(subject))
    {
        return Err(denied("Eine Angabe ist doppelt."));
    }
    for (subject, given) in [
        (
            DodRecoveryOmission::Configuration,
            !references.configuration.is_empty(),
        ),
        (DodRecoveryOmission::Data, !references.backup.is_empty()),
        (
            DodRecoveryOmission::Credentials,
            !references.credential.is_empty(),
        ),
    ] {
        if given && omitted.contains(&subject) {
            return Err(denied(
                "Ein Teil ist zugleich angegeben und als unnötig erklärt.",
            ));
        }
    }
    Ok(kinds)
}

fn plan(
    session: &Session<'_>,
    incident: &str,
    references: &DodRecoveryReferences,
    review: &DodReview,
) -> Result<Value> {
    session.locked(|locked| {
        let (_, record) = entitled(session, &locked, &locked.current, incident)?;
        let at = now();
        let kinds = accepted(references, at)?;
        let found = store::find(&locked, &record)?;
        let newest = record
            .occurrences
            .iter()
            .map(|row| row.observed_unix)
            .max()
            .unwrap_or(record.updated_unix);
        let next = RecoveryPlan::revise(
            found.plan.as_ref(),
            record.id,
            kinds,
            references.not_needed.clone(),
            newest,
            at,
            locked.principal.membership,
        )?;
        let kinds: Vec<_> = next.steps.iter().map(|step| &step.kind).collect();
        let requested = json!({"steps":kinds, "not_needed":next.not_needed});
        change(
            &locked,
            &record,
            &found,
            &next,
            "recovery_plan",
            review,
            requested,
        )
    })
}

/// The state of the target before its fresh start. Unknown refuses.
fn baseline(plan: &RecoveryPlan, record: &IncidentRecord, scope: &str) -> Result<Baseline> {
    if !plan.prepared(record) {
        return Err(denied(
            "Vor dem frischen Start müssen alle Hindernisse beseitigt und alle anderen Schritte erledigt sein.",
        ));
    }
    Ok(match target::read(scope)? {
        Reading::Absent => Baseline::Absent,
        Reading::Present(sample) => Baseline::Present {
            target: sample.target,
        },
    })
}

fn approve(session: &Session<'_>, incident: &str, step: &str, review: &DodReview) -> Result<Value> {
    let id = exact(step)?;
    session.locked(|locked| {
        let (_, record) = entitled(session, &locked, &locked.current, incident)?;
        let found = store::find(&locked, &record)?;
        let plan = found.plan.as_ref().ok_or_else(missing)?;
        let step = plan.step(id)?;
        require_delegate_owner(session.target.remote_dir(), session.target.member())?;
        if review.confirm.is_some() {
            session.target.require_new_work()?;
        }
        let before = match &step.kind {
            StepKind::FreshStart { target } => Some(baseline(plan, &record, target)?),
            _ => None,
        };
        let requested = json!({"step":id, "kind":step.kind, "before":before});
        let actor = locked.principal.membership;
        let next = plan.with(record.id, id, StepEvent::Approved { before }, now(), actor)?;
        change(
            &locked,
            &record,
            &found,
            &next,
            "recovery_approve",
            review,
            requested,
        )
    })
}

/// What the owner reports about a step.
struct Report<'a> {
    outcome: DodRecoveryOutcome,
    executor: DodRecoveryExecutor,
    evidence: Option<&'a str>,
}

/// Only evidence which the incident already names.
fn preserved(record: &IncidentRecord, id: &str) -> Result<ContentDigest> {
    let id = exact(id)?;
    record
        .evidence
        .iter()
        .any(|item| {
            item.digest == id
                && matches!(
                    item.source,
                    EvidenceSource::PreservedSnapshot | EvidenceSource::IsolatedAnalysis
                )
        })
        .then_some(id)
        .ok_or_else(|| {
            denied(
                "Dieser Beleg ist im Vorfall nicht vermerkt. Zuerst den Beleg sichern und den Befund erneut ansehen.",
            )
        })
}

/// The identity after a fresh start. A target from before never counts.
fn fresh_target(
    plan: &RecoveryPlan,
    record: &IncidentRecord,
    reading: Reading,
) -> Result<ContentDigest> {
    let Reading::Present(sample) = reading else {
        return Err(denied(
            "Das neue Ziel existiert nicht. Der frische Start ist nicht bestätigt.",
        ));
    };
    if plan.knows(sample.target) || record.impact().targets.contains(&sample.target) {
        return Err(denied(
            "Am angegebenen Pfad liegt noch das alte Ziel. Es zählt nicht als frischer Start.",
        ));
    }
    Ok(sample.target)
}

fn record_step(
    session: &Session<'_>,
    incident: &str,
    step: &str,
    report: &Report<'_>,
    review: &DodReview,
) -> Result<Value> {
    let id = exact(step)?;
    session.locked(|locked| {
        let (_, record) = entitled(session, &locked, &locked.current, incident)?;
        let found = store::find(&locked, &record)?;
        let plan = found.plan.as_ref().ok_or_else(missing)?;
        let step = plan.step(id)?;
        let evidence = report
            .evidence
            .map(|id| preserved(&record, id))
            .transpose()?;
        let target = match &step.kind {
            StepKind::FreshStart { target } if report.outcome == DodRecoveryOutcome::Done => {
                Some(fresh_target(plan, &record, target::read(target)?)?)
            }
            _ => None,
        };
        let requested = json!({
            "step":id, "kind":step.kind, "outcome":report.outcome,
            "executor":report.executor, "evidence":evidence, "target":target,
        });
        let event = StepEvent::Recorded {
            outcome: report.outcome,
            executor: report.executor,
            evidence,
            target,
        };
        let next = plan.with(record.id, id, event, now(), locked.principal.membership)?;
        change(
            &locked,
            &record,
            &found,
            &next,
            "recovery_record",
            review,
            requested,
        )
    })
}

/// Everything that is still missing for a verified recovery, apart from the
/// blockers. No reading means that the target could not be read.
fn unmet(
    plan: &RecoveryPlan,
    record: &IncidentRecord,
    reading: Option<Reading>,
    snapshot: &Snapshot,
    at: i64,
) -> (Vec<Unmet>, usize) {
    let mut reasons = Vec::new();
    let started = plan.started();
    if started.is_none() || !plan.done() {
        reasons.push(Unmet::StepsOpen);
    }
    let Some((target, since)) = started else {
        return (reasons, 0);
    };
    match reading {
        None => reasons.push(Unmet::TargetUnreadable),
        Some(Reading::Absent) => reasons.push(Unmet::TargetAbsent),
        Some(Reading::Present(sample)) => {
            if sample.target != target {
                reasons.push(Unmet::TargetChanged);
            }
            if sample.running != Some(true) {
                reasons.push(Unmet::NotRunning);
            }
            if sample.frozen != Some(false) {
                reasons.push(Unmet::Frozen);
            }
        }
    }
    if at.saturating_sub(since) < STABLE_SECS {
        reasons.push(Unmet::TooEarly);
    }
    let (gaps, unassigned) = target::protection(snapshot, target, since);
    reasons.extend(gaps);
    if plan::reopened(plan, record) {
        reasons.push(Unmet::NewOccurrence);
    }
    (reasons, unassigned)
}

fn verify(session: &Session<'_>, incident: &str, review: &DodReview) -> Result<Value> {
    let state = session.locked(|locked| {
        entitled(session, &locked, &locked.current, incident)?;
        Ok(locked.current)
    })?;
    // Outside of every lock, this contacts the gateway.
    let frame = session.frame(None)?;
    session.locked(|locked| {
        let (assignment, record) = entitled(session, &locked, &state, incident)?;
        frame.revalidate(&assignment.source)?;
        let found = store::find(&locked, &record)?;
        let plan = found.plan.as_ref().ok_or_else(missing)?;
        let reading = plan.steps.iter().find_map(|step| match &step.kind {
            StepKind::FreshStart { target } => target::read(target).ok(),
            _ => None,
        });
        let at = now();
        let blockers = plan::blockers(Some(plan), &record);
        let (unmet, unassigned) = unmet(plan, &record, reading, &frame.snapshot, at);
        let target = match plan.started() {
            Some((target, _)) if blockers.is_empty() && unmet.is_empty() => target,
            _ if review.confirm.is_some() => {
                return Err(denied(
                    "Die Prüfung des neuen Ziels ist nicht bestanden. Ohne --confirm zeigt sie, was fehlt.",
                ));
            }
            _ => {
                return Ok(json!({
                    "state":"not_recovered", "recovered":false,
                    "unmet":listed(&unmet, Unmet::text), "blockers":listed(&blockers, Blocker::text),
                    "unassigned_findings":unassigned, "not_checked":NOT_CHECKED,
                    "recovery":shown(Some(plan), found.joined, &record),
                }));
            }
        };
        let mut next = plan.clone();
        next.incident = record.id;
        next.verification = Some(Verification {
            at,
            actor: locked.principal.membership,
            revision: next.revision,
            target,
            snapshot_unix: frame.snapshot.as_of_unix,
        });
        let requested = json!({"target":target, "not_checked":NOT_CHECKED});
        let mut view = change(
            &locked,
            &record,
            &found,
            &next,
            "recovery_verify",
            review,
            requested,
        )?;
        if review.confirm.is_none() {
            // A passed check counts only once it is confirmed and stored.
            view["recovery"] = shown(Some(plan), found.joined, &record);
        }
        view["unassigned_findings"] = json!(unassigned);
        Ok(view)
    })
}

fn listed<T: Copy + Serialize>(rows: &[T], text: fn(T) -> &'static str) -> Vec<Value> {
    rows.iter()
        .map(|row| json!({"code":row, "text":text(*row)}))
        .collect()
}

/// The fixed promises of every view, also of an unknown plan.
fn outline(state: &str) -> Value {
    json!({
        "state":state, "recovered":null, "automatic_resume":false, "automatic_retry":false,
        "preserve_holds":true, "executed_by_assistant":false,
    })
}

/// The plan of an incident for the owner. An unreadable one is unknown.
pub(super) fn view(locked: &Locked<'_>, record: Option<&IncidentRecord>) -> Value {
    let Some(record) = record else {
        return outline("unknown");
    };
    store::find(locked, record).map_or_else(
        |_| outline("unknown"),
        |found| shown(found.plan.as_ref(), found.joined, record),
    )
}

fn shown(plan: Option<&RecoveryPlan>, joined: usize, record: &IncidentRecord) -> Value {
    let recovered = plan.is_some_and(|plan| plan::recovered(plan, record));
    let state = match plan {
        None => "no_plan",
        Some(_) if recovered => "recovered",
        Some(plan) if plan.verification.is_some() => "reopened",
        Some(_) => "planned",
    };
    let mut view = outline(state);
    view["recovered"] = json!(recovered);
    view["reconcile_original_receipt"] =
        json!(record.receipts.iter().any(IncidentReceipt::unresolved));
    view["blockers"] = json!(listed(&plan::blockers(plan, record), Blocker::text));
    view["joined_plans"] = json!(joined);
    view["steps"] = json!([]);
    let Some(plan) = plan else {
        return view;
    };
    view["revision"] = json!(plan.revision);
    view["plan_digest"] = json!(digest(plan).ok());
    view["not_needed"] = json!(plan.not_needed);
    view["verification"] = json!(plan.verification);
    view["not_checked"] = json!(NOT_CHECKED);
    view["proposed_next"] = json!(plan.proposed(record));
    view["steps"] = plan
        .steps
        .iter()
        .map(|step| {
            let last = |approval: bool| {
                let wanted = |event: &StepEvent| matches!(event, StepEvent::Approved { .. });
                step.log
                    .iter()
                    .rev()
                    .find(|entry| wanted(&entry.event) == approval)
            };
            let mut row = json!(step.kind);
            row["id"] = json!(step.id);
            row["state"] = json!(step.state(plan.revision));
            row["approval"] = json!(last(true));
            row["result"] = json!(last(false));
            row["omitted"] = json!(step.omitted);
            row["recorded_by_owner"] = json!(true);
            row["human_path"] = json!(step.kind.human_path());
            row
        })
        .collect();
    view
}
