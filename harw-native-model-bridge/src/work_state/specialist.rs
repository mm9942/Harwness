//! Host policy for the linked V1 reviewer. The private resource, assignment
//! and evidence views have no registered tensor ABI. They can veto a hint,
//! never generate one. No evidence reference grants a worker or verifier right.
use super::{NativeWorkAdvice, WorkAdmission, WorkRefusal};
use harw_plan::Plan;
use harw_plan_bridge::native_work_state::{
    HistoricalCheck, NativeWorkFence, NativeWorkSpecialistInput, project_specialist_input,
};
use harw_plan_bridge::work_driver::WorkDriveInput;

pub(super) fn observe(
    admission: &WorkAdmission,
    input: &WorkDriveInput<'_>,
    plan: &Plan,
    expected: NativeWorkFence,
    checks: &[HistoricalCheck],
    mut read: impl FnMut() -> Result<NativeWorkFence, WorkRefusal>,
) -> Result<NativeWorkSpecialistInput, WorkRefusal> {
    // Preserve the owner's exact refusal through the projection's bool API.
    let mut refusal = None;
    let projected = project_specialist_input(input, plan, expected, checks, |_, _| {
        match read() {
            Ok(live) if live == expected && admission.matches(input, plan) => true,
            Ok(_) => { refusal = Some(WorkRefusal::Stale); false }
            Err(error) => { refusal = Some(error); false }
        }
    });
    if let Some(error) = refusal {
        return Err(error);
    }
    let snapshot = projected.map_err(WorkRefusal::Projection)?;
    if snapshot.fence != expected || snapshot.goal_revision != admission.goal_revision()
        || snapshot.plan_revision != admission.plan_revision()
        || snapshot.iteration != admission.iteration() || snapshot.checks != checks
    {
        return Err(WorkRefusal::Stale);
    }
    if let Some(work) = snapshot.work_view() {
        let [Some(used), Some(limit), Some(configured), provider] = work.resources().fields()
            else { return Err(WorkRefusal::Denied) };
        // A missing provider limit leaves the configured cap in force. It
        // supplies neither an observed zero nor an extra worker entitlement.
        if used >= limit || configured == 0 || provider.is_some_and(|cap| cap < configured)
            || work.nodes().len() != snapshot.nodes.len()
        {
            return Err(WorkRefusal::Denied);
        }
    }
    Ok(snapshot)
}

fn ambiguous_evidence(snapshot: &NativeWorkSpecialistInput) -> bool {
    // No pre-verdict view can be reconstructed after seeing a verdict.
    let Some(judge) = snapshot.judge_view() else { return true };
    let [Some(total), Some(digests), Some(jobs)] = judge.evidence().fields()
        else { return true };
    if jobs > total || total != digests { return true; }
    // The ordered reduction includes invariant commands after the node
    // ranges. A node-only scan would silently skip those obligations.
    if snapshot.command_history.is_some_and(|check| check != HistoricalCheck::Met) {
        return true;
    }
    snapshot.nodes.iter().enumerate().any(|(i, node)| {
        snapshot.node_known.get(i).is_none_or(|mask| !mask[12] || !mask[13])
            || (!node.commands.is_empty() && !node.criterion_met)
    })
}

/// The V1 engine sees neither missing assignment attempts nor all evidence
/// kinds. Do not retain a hint that would rely on one of those ambiguities.
pub(super) fn restrict(
    snapshot: &NativeWorkSpecialistInput,
    hint: NativeWorkAdvice,
) -> NativeWorkAdvice {
    use NativeWorkAdvice::*;
    match hint {
        ReviewJudge | ReviewCompletion if snapshot.verification == Some(false)
            || snapshot.judge == Some(false) || ambiguous_evidence(snapshot) => Abstain,
        ReviewContinue | ReviewRespawn if snapshot.work_view().is_none_or(|work| {
            work.nodes().iter().enumerate().any(|(i, row)| {
                let [_, _, _, _, _, attempt, has_job] = row.fields();
                // No assignment is different from an assignment with an
                // unknown attempt, or a job link with no observed worker.
                has_job.is_some() && (attempt.is_none()
                    || (has_job == Some(1) && snapshot.node_known.get(i).is_none_or(|mask| !mask[16])))
            })
        }) => Abstain,
        _ => hint,
    }
}
