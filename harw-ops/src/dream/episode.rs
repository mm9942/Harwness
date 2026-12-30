//! Read-only, single-task slice of a Dream session. No transcript, text output,
//! model input deserialization, storage, scheduling or promotion.
//!
//! Plan events and diary entries have no session key. Only a trusted host with
//! an independent association to this session can supply them. Never join on
//! timestamps alone or re-pin old verifier results against a newer snapshot.

use harw_knowledge::diary::{DiaryDay, DiaryTrigger};
use harw_knowledge::{AgentId, KnowledgeOrigin, OriginProjectId, VisibilityScope};
use harw_plan::task_pin::TaskPin;
use harw_plan::{
    InvalidationCondition, Plan, PlanAction, PlanEvent, PlanMeta, PlanNode, PlanNodeStatus,
};
use harw_plan_bridge::verify_exec::{
    NativeExpectation, StepReport, VerifyOutcome, native_command_step_digest,
};
use harw_types::{ContentDigest, SessionId, TenantId};
use serde::Serialize;

/// Authenticated host inputs. Release binds the owner, workspace and grant
/// generation. No scope, pin or model output authorizes access by itself.
pub struct Scope<'a> {
    pub tenant: &'a TenantId,
    pub project: &'a OriginProjectId,
    pub session: &'a SessionId,
    pub agent: &'a AgentId,
    /// Host-resolved visibility, never supplied by a model.
    pub caller: &'a VisibilityScope,
    pub release: ContentDigest,
}

impl Scope<'_> {
    /// Use this binding with TaskPin::capture at the source of each observation.
    #[must_use]
    pub fn binding(&self) -> Option<ContentDigest> {
        let parts = [
            self.tenant.as_str(),
            self.project.as_str(),
            self.session.as_str(),
            self.agent.as_str(),
        ];
        if parts.iter().any(|s| s.trim().is_empty() || s.chars().any(char::is_control)) {
            return None;
        }
        let mut bytes = b"harw/dream-episode/v1\0".to_vec();
        bytes.extend_from_slice(self.release.as_bytes());
        serde_json::to_writer(&mut bytes, &(parts, self.caller)).ok()?;
        Some(ContentDigest::of(&bytes))
    }
}

/// Independently pinned at observation time. Never constructed from model data.
pub struct Pinned<'a, T> {
    pub pin: &'a TaskPin,
    pub value: T,
}

/// One authorized snapshot. Missing channels stay unknown. The diary tuple
/// selects one record, never all records from the same day. Supply only
/// UpdateNode, SetStatus, AttachEvidence, Reopen or Invalidate events for
/// this task. Omit unrelated actions. An attachment is never a verdict.
pub struct Frame<'a> {
    pub plan: &'a Plan,
    pub meta: PlanMeta,
    pub pin: &'a TaskPin,
    pub event: Option<Pinned<'a, &'a PlanEvent>>,
    pub report: Option<Pinned<'a, &'a StepReport>>,
    pub diary: Option<Pinned<'a, (&'a DiaryDay, usize)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Change {
    Updated,
    ObjectiveSet,
    StatusSet,
    EvidenceAttached,
    Reopened,
    ContradictionRecorded,
    Invalidated,
}

/// Describes one command expectation only, never whole-task success or cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Check {
    Met,
    Violated,
}

/// Local hypothesis about the latest check, never a global capability rating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Hypothesis {
    NeedsSupport,
    PossibleCorrection,
    PossibleRecovery,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Observation {
    pub revision: u64,
    pub change: Option<Change>,
    /// One-based assignment attempt. A reopened unassigned task can start at 1.
    pub attempt: Option<u32>,
    pub check: Option<Check>,
    /// Only the presence of a Dream reflection, never its assertions as facts.
    pub reflection_recorded: Option<bool>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Episode {
    pub observations: Vec<Observation>,
    /// Latest frame only. Never carry an earlier inference over missing data.
    pub capability_hypothesis: Option<Hypothesis>,
}

fn change(event: &PlanEvent, node: &PlanNode, plan: &Plan) -> Option<Change> {
    if event.revision != plan.revision || event.applied_at != plan.updated_at {
        return None;
    }
    match &event.action {
        PlanAction::UpdateNode { id, patch } if id == &node.id => match &patch.objective {
            Some(value) if value == &node.objective => Some(Change::ObjectiveSet),
            Some(_) => None,
            None => Some(Change::Updated),
        },
        PlanAction::SetStatus { id, status, .. } if id == &node.id && status == &node.status => {
            Some(Change::StatusSet)
        }
        PlanAction::AttachEvidence { id, evidence } if id == &node.id => node.evidence.iter()
            .any(|item| item.kind == evidence.kind && item.locator == evidence.locator
                && item.actor == evidence.actor && item.digest == evidence.digest
                && item.attached_at == event.applied_at)
            .then_some(Change::EvidenceAttached),
        PlanAction::Reopen { id, .. }
            if id == &node.id && node.status == PlanNodeStatus::Draft =>
        {
            Some(Change::Reopened)
        }
        PlanAction::Invalidate { ids, condition }
            if ids.contains(&node.id) && node.status == PlanNodeStatus::Invalidated =>
        {
            match (condition, node.invalidation_conditions.last()?) {
                (
                    InvalidationCondition::FindingContradicts { question_id: a },
                    InvalidationCondition::FindingContradicts { question_id: b },
                ) if !a.trim().is_empty() && a == b => Some(Change::ContradictionRecorded),
                (InvalidationCondition::FindingContradicts { .. }, _)
                | (_, InvalidationCondition::FindingContradicts { .. }) => None,
                _ => Some(Change::Invalidated),
            }
        }
        _ => None,
    }
}

// Keep this deliberately narrow. A partial run over several requirements
// cannot be mistaken for a verified success. No trace leaves the verifier.
fn checked(plan: &Plan, node: &PlanNode, report: &StepReport) -> Option<(ContentDigest, Check)> {
    if matches!(node.status, PlanNodeStatus::Invalidated | PlanNodeStatus::Superseded) {
        return None;
    }
    let [criterion] = node.acceptance_criteria.as_slice() else {
        return None;
    };
    let [step] = criterion.verification.as_slice() else {
        return None;
    };
    if report.index != 0 || report.verified_command_terminal().is_none() {
        return None;
    }
    // A report that predates its purported snapshot cannot verify it.
    // Matching times alone establish no ownership. The host still has to
    // attest the exact run-to-pin association, including equal-clock replays.
    let evidence = match &report.outcome {
        VerifyOutcome::Passed { evidence }
        | VerifyOutcome::Failed { evidence: Some(evidence), .. } => evidence,
        _ => return None,
    };
    if evidence.actor != "runtime:work-driver" || evidence.attached_at < plan.updated_at {
        return None;
    }
    let observed = report.native_command_observation()?;
    if observed.step != native_command_step_digest(step)? {
        return None;
    }
    let outcome = match observed.expectation {
        NativeExpectation::Met => Check::Met,
        NativeExpectation::Violated => Check::Violated,
    };
    Some((observed.step, outcome))
}

/// Project at most 64 increasing historical snapshots of one task. Gaps do
/// not imply any particular change. The host must validate current ownership,
/// visibility, agent attribution, source membership and session association before
/// and after projection. Any denied or mismatched binding drops the batch.
/// Absent or unverifiable command evidence leaves the check unknown.
#[must_use]
pub fn project(
    scope: &Scope<'_>,
    frames: &[Frame<'_>],
    mut current: impl FnMut(&Scope<'_>, &[Frame<'_>]) -> bool,
) -> Option<Episode> {
    if !(1..=64).contains(&frames.len()) || !current(scope, frames) {
        return None;
    }
    let binding = scope.binding()?;
    let first = frames.first()?;
    let mut observations = Vec::with_capacity(frames.len());
    let mut task: Option<&harw_plan::TaskId> = None;
    let mut previous = None;
    let mut seen = std::collections::BTreeSet::new();
    let mut objective: Option<&str> = None;
    let mut failed = None;
    let mut capability_hypothesis = None;
    for frame in frames {
        let plan = frame.plan;
        let revision = plan.revision.value();
        if plan.id != first.plan.id || previous.is_some_and(|last| revision <= last) {
            return None;
        }
        previous = Some(revision);
        let node = frame.pin.resolve(&binding, scope.tenant, plan, frame.meta).ok()??;
        if task.is_some_and(|id| id != &node.id) {
            return None;
        }
        task = Some(&node.id);
        let change = match &frame.event {
            Some(e) if e.pin == frame.pin => Some(change(e.value, node, plan)?),
            Some(_) => return None,
            None => None,
        };
        let reflection_recorded = match &frame.diary {
            Some(d) if d.pin == frame.pin => {
                let (day, index) = d.value;
                let entry = day.entries.get(index)?;
                if !day.structured || entry.recorded_at.strftime("%Y-%m-%d").to_string() != day.date
                    || &day.agent_id != scope.agent || !day.visibility.visible_to_caller(scope.caller)
                    || !matches!(&entry.origin, KnowledgeOrigin::Project(p) if p == scope.project)
                {
                    return None;
                }
                Some(matches!(entry.trigger, DiaryTrigger::DreamReflection))
            }
            Some(_) => return None,
            None => None,
        };
        let attempt = node.assignment.as_ref().map(|a| a.attempt).filter(|&n| n > 0);
        let own_attempt = node.assignment.as_ref()
            .is_some_and(|a| a.worker == scope.agent.as_str() && a.attempt > 0);
        let result = match &frame.report {
            Some(r) if r.pin == frame.pin => {
                if let Some(terminal) = r.value.verified_command_terminal()
                    && !seen.insert((terminal.job.as_str(), terminal.attempt.as_str()))
                {
                    return None;
                }
                checked(plan, node, r.value)
            }
            Some(_) => return None,
            None => None,
        };
        capability_hypothesis = match result {
            _ if !own_attempt => {
                failed = None;
                None
            }
            Some((step, Check::Violated)) => {
                failed = attempt.map(|n| (step, n));
                Some(Hypothesis::NeedsSupport)
            }
            Some((step, Check::Met)) => {
                let recovered = failed.take().zip(attempt)
                    .is_some_and(|((old, before), now)| old == step && now > before);
                recovered.then_some(Hypothesis::PossibleRecovery)
            }
            None if failed.is_some()
                && change == Some(Change::ObjectiveSet)
                && objective.is_some_and(|old| old != node.objective.as_str()) =>
            {
                Some(Hypothesis::PossibleCorrection)
            }
            None => None,
        };
        objective = Some(node.objective.as_str());
        observations.push(Observation {
            revision,
            change,
            attempt,
            check: result.map(|(_, check)| check),
            reflection_recorded,
        });
    }
    current(scope, frames).then_some(Episode { observations, capability_hypothesis })
}

/// Project an already authorized WorkDriver history. The journal owner
/// has matched each historical TaskPin. No fabricated StepReport, event,
/// diary entry, turn, retry or worker attribution can be recovered here.
pub(super) fn consolidate(summary: &crate::work_driver::observations::Summary) -> Option<String> {
    use harw_plan_bridge::native_work_state::HistoricalCheck;
    let revision = summary.revision?;
    if revision == 0 || !(1..=512).contains(&summary.checks.len()) {
        return None;
    }
    let mut met = 0;
    let mut violated = 0;
    let mut conflicting = 0;
    let mut unknown = 0;
    for check in &summary.checks {
        match check {
            HistoricalCheck::Met => met += 1,
            HistoricalCheck::Violated => violated += 1,
            HistoricalCheck::Conflicting => conflicting += 1,
            HistoricalCheck::Unknown => unknown += 1,
        }
    }
    if unknown == summary.checks.len()
        || (met, violated, conflicting, unknown)
            != (summary.met, summary.violated, summary.conflicting, summary.unknown)
    {
        return None;
    }
    Some(format!(
        "Lokale Dream-Auswertung (Planrevision {revision})\n\
         Historische Prüferwartungen: {met} erfüllt, {violated} verletzt, \
         {conflicting} widersprüchlich, {unknown} unbekannt. \
         Der aktuelle Zielstand bleibt offen."
    ))
}

#[cfg(test)]
mod tests;
