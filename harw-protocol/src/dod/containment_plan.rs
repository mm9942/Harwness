//! A containment plan for review. It proposes only: it holds no approval,
//! signature, admission or result, and nothing here carries out a step. Every
//! step needs the independent human path.

use harw_types::{ContentDigest, dod_audit::DefenseAction};
use serde::{Deserialize, Serialize};

use super::incident::{
    CandidateOperation, CandidateTerms, ContainmentDimension, DimensionState, FactRevisions,
    MAX_CANDIDATE_SECS, VerificationCriterion,
};

pub const MAX_PLAN_DIMENSIONS: usize = 10;
pub const MAX_PLAN_STEPS: usize = 4;

/// What the exact target is. An unknown class is absent, never one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetClass {
    /// The own cgroup of one job.
    JobCgroup,
    /// One service, application scope or container.
    ServiceGroup,
    /// Holds several of them, so a measure would hit all.
    SharedGroup,
    Unsupported,
}

/// Something that a measure on the target would hit and that must keep running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectedTarget {
    DefenseService,
    SystemService,
    Init,
    UserManager,
    UserSession,
}

/// None is an unknown count, not zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetImpact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_groups: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanDimension {
    pub dimension: ContainmentDimension,
    pub state: DimensionState,
    /// Only with `NotApplied`. A partly enforced limit is never applied.
    pub partial: bool,
    /// Whether the plan aims at this limit.
    pub desired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_unix: Option<i64>,
}

/// Why no measure is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepBlock {
    TargetUnknown,
    UnsupportedTarget,
    SharedTarget,
    ProtectedTarget,
    EvidenceIncomplete,
    ControlUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum PlanStepState {
    /// Ready for the independent human path, not approved.
    AwaitingApproval,
    /// Only from a readback, never from a receipt.
    Applied,
    /// An earlier step is not applied.
    Waiting,
    /// The outcome of an earlier action is not settled.
    Uncertain,
    Blocked {
        reason: StepBlock,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub action: DefenseAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<DefenseAction>,
    pub terms: CandidateTerms,
    pub status: PlanStepState,
}

/// What the host read before it prepares a plan. This has no wire form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFacts {
    pub target: Option<ContentDigest>,
    pub class: Option<TargetClass>,
    pub protected: Vec<ProtectedTarget>,
    pub impact: TargetImpact,
    pub dimensions: Vec<PlanDimension>,
    pub bound: FactRevisions,
    pub evidence_complete: bool,
    pub unresolved_receipt: bool,
    pub created_unix: i64,
    pub deadline_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainmentPlan {
    pub revision: u64,
    pub bound: FactRevisions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<TargetClass>,
    /// Empty means none only while the class is known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected: Vec<ProtectedTarget>,
    pub impact: TargetImpact,
    pub dimensions: Vec<PlanDimension>,
    pub steps: Vec<PlanStep>,
    /// Undoes the steps, latest first.
    pub rollback: Vec<DefenseAction>,
    pub verification: Vec<VerificationCriterion>,
    pub created_unix: i64,
    pub deadline_unix: i64,
}

fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

/// The limits which have to be seen before `action` counts as applied.
const fn aims(action: DefenseAction) -> &'static [ContainmentDimension] {
    match action {
        DefenseAction::Freeze => &[ContainmentDimension::KernelFrozen],
        DefenseAction::IsolateNetwork => &[
            ContainmentDimension::NetworkIngress,
            ContainmentDimension::NetworkEgress,
        ],
        DefenseAction::Thaw | DefenseAction::LiftIsolation | DefenseAction::KillProcessTree => &[],
    }
}

/// None for an action which no plan may contain.
const fn undo(action: DefenseAction) -> Option<DefenseAction> {
    match action {
        DefenseAction::Freeze => Some(DefenseAction::Thaw),
        DefenseAction::IsolateNetwork => Some(DefenseAction::LiftIsolation),
        DefenseAction::Thaw | DefenseAction::LiftIsolation | DefenseAction::KillProcessTree => None,
    }
}

fn state(dimensions: &[PlanDimension], wanted: ContainmentDimension) -> DimensionState {
    dimensions
        .iter()
        .find(|row| row.dimension == wanted)
        .map_or(DimensionState::Unknown, |row| row.state)
}

/// Whether the readback shows everything `action` aims at.
fn shown(dimensions: &[PlanDimension], action: DefenseAction) -> bool {
    let aims = aims(action);
    !aims.is_empty()
        && aims
            .iter()
            .all(|aim| state(dimensions, *aim) == DimensionState::Applied)
}

/// Whether some limit `action` aims at is known to be missing.
fn open(dimensions: &[PlanDimension], action: DefenseAction) -> bool {
    aims(action)
        .iter()
        .any(|aim| state(dimensions, *aim) == DimensionState::NotApplied)
}

fn refusal(
    target: Option<ContentDigest>,
    class: Option<TargetClass>,
    protected: &[ProtectedTarget],
) -> Option<StepBlock> {
    match class.filter(|_| target.is_some()) {
        None => Some(StepBlock::TargetUnknown),
        Some(TargetClass::Unsupported) => Some(StepBlock::UnsupportedTarget),
        Some(TargetClass::SharedGroup) => Some(StepBlock::SharedTarget),
        Some(TargetClass::JobCgroup | TargetClass::ServiceGroup) => {
            (!protected.is_empty()).then_some(StepBlock::ProtectedTarget)
        }
    }
}

fn terms(action: DefenseAction) -> CandidateTerms {
    CandidateOperation::EnforcementProposal { action }.terms()
}

fn rollback(steps: &[PlanStep]) -> Vec<DefenseAction> {
    steps
        .iter()
        .rev()
        .filter_map(|step| undo(step.action))
        .collect()
}

fn verification(steps: &[PlanStep]) -> Vec<VerificationCriterion> {
    let mut list = Vec::new();
    for check in steps.iter().flat_map(|step| &step.terms.verification) {
        if !list.contains(check) {
            list.push(*check);
        }
    }
    list
}

impl PlanFacts {
    /// The first reason that holds decides.
    fn status(&self, action: DefenseAction, after: Option<DefenseAction>) -> PlanStepState {
        let dimensions = &self.dimensions;
        if shown(dimensions, action) {
            return PlanStepState::Applied;
        }
        if self.unresolved_receipt {
            return PlanStepState::Uncertain;
        }
        let refused = refusal(self.target, self.class, &self.protected)
            .or_else(|| (!self.evidence_complete).then_some(StepBlock::EvidenceIncomplete));
        if let Some(reason) = refused {
            PlanStepState::Blocked { reason }
        } else if after.is_some_and(|before| !shown(dimensions, before)) {
            PlanStepState::Waiting
        } else if open(dimensions, action) {
            PlanStepState::AwaitingApproval
        } else {
            PlanStepState::Blocked {
                reason: StepBlock::ControlUnknown,
            }
        }
    }
}

impl ContainmentPlan {
    /// The first revision: hold the processes, then cut the network. A plan
    /// never ends a process. None when the facts are not consistent.
    #[must_use]
    pub fn prepare(facts: PlanFacts) -> Option<Self> {
        let steps: Vec<_> = [
            (DefenseAction::Freeze, None),
            (DefenseAction::IsolateNetwork, Some(DefenseAction::Freeze)),
        ]
        .into_iter()
        .map(|(action, after)| PlanStep {
            action,
            after,
            terms: terms(action),
            status: facts.status(action, after),
        })
        .collect();
        let mut dimensions = facts.dimensions;
        for row in &mut dimensions {
            row.desired = steps
                .iter()
                .any(|step| aims(step.action).contains(&row.dimension));
        }
        let plan = Self {
            revision: 1,
            bound: facts.bound,
            target: facts.target,
            class: facts.class,
            protected: facts.protected,
            impact: facts.impact,
            dimensions,
            rollback: rollback(&steps),
            verification: verification(&steps),
            steps,
            created_unix: facts.created_unix,
            deadline_unix: facts.deadline_unix,
        };
        plan.valid().then_some(plan)
    }

    /// The one measure which a human can review now.
    #[must_use]
    pub fn offered(&self) -> Option<DefenseAction> {
        self.steps
            .iter()
            .find(|step| step.status == PlanStepState::AwaitingApproval)
            .map(|step| step.action)
    }

    /// Whether its facts or its time have moved on.
    #[must_use]
    pub fn stale(&self, facts: FactRevisions, at: i64) -> bool {
        self.bound != facts || at >= self.deadline_unix || at < self.created_unix
    }

    /// Without the revision and every time.
    fn content(&self) -> Self {
        let mut content = self.clone();
        content.revision = 0;
        content.created_unix = 0;
        content.deadline_unix = 0;
        for row in &mut content.dimensions {
            row.observed_unix = None;
        }
        content
    }

    /// Numbers this plan after the one held so far. The same content keeps its
    /// revision. None when the counter is exhausted.
    #[must_use]
    pub fn following(mut self, held: Option<&Self>) -> Option<Self> {
        if let Some(held) = held {
            self.revision = if self.content() == held.content() {
                held.revision
            } else {
                held.revision.checked_add(1)?
            };
        }
        Some(self)
    }

    /// Also holds a stored plan to the rules, so that a changed file cannot
    /// bring in a step which is ready.
    #[must_use]
    pub fn valid(&self) -> bool {
        let refused = refusal(self.target, self.class, &self.protected).is_some();
        self.revision > 0
            && self.created_unix > 0
            && self
                .deadline_unix
                .checked_sub(self.created_unix)
                .is_some_and(|secs| (1..=MAX_CANDIDATE_SECS).contains(&secs))
            && distinct(&self.protected)
            && valid_dimensions(&self.dimensions)
            && valid_steps(&self.steps)
            && self.rollback == rollback(&self.steps)
            && self.verification == verification(&self.steps)
            && self.steps.iter().enumerate().all(|(index, step)| {
                let earlier = &self.steps[..index];
                let applied = shown(&self.dimensions, step.action);
                undo(step.action).is_some()
                    && step.terms == terms(step.action)
                    && step
                        .after
                        .is_none_or(|before| earlier.iter().any(|row| row.action == before))
                    && match step.status {
                        PlanStepState::Applied => applied,
                        PlanStepState::AwaitingApproval => {
                            !applied
                                && !refused
                                && open(&self.dimensions, step.action)
                                && earlier
                                    .iter()
                                    .all(|row| row.status == PlanStepState::Applied)
                        }
                        PlanStepState::Waiting
                        | PlanStepState::Uncertain
                        | PlanStepState::Blocked { .. } => !applied,
                    }
            })
    }
}

fn valid_dimensions(rows: &[PlanDimension]) -> bool {
    let names: Vec<_> = rows.iter().map(|row| row.dimension).collect();
    rows.len() <= MAX_PLAN_DIMENSIONS
        && distinct(&names)
        && rows
            .iter()
            .all(|row| !row.partial || row.state == DimensionState::NotApplied)
}

fn valid_steps(rows: &[PlanStep]) -> bool {
    let actions: Vec<_> = rows.iter().map(|row| row.action).collect();
    rows.len() <= MAX_PLAN_STEPS && distinct(&actions)
}

/// The plan for a client, without its target, digests or counters. Later
/// optional fields stay readable for an older reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignedContainment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<TargetClass>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected: Vec<ProtectedTarget>,
    #[serde(default)]
    pub impact: TargetImpact,
    pub dimensions: Vec<PlanDimension>,
    pub steps: Vec<PlanStep>,
    pub deadline_unix: i64,
}

impl From<&ContainmentPlan> for AssignedContainment {
    fn from(plan: &ContainmentPlan) -> Self {
        Self {
            class: plan.class,
            protected: plan.protected.clone(),
            impact: plan.impact,
            dimensions: plan.dimensions.clone(),
            steps: plan.steps.clone(),
            deadline_unix: plan.deadline_unix,
        }
    }
}

impl AssignedContainment {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.deadline_unix > 0
            && distinct(&self.protected)
            && valid_dimensions(&self.dimensions)
            && valid_steps(&self.steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const fn blocked(reason: StepBlock) -> PlanStepState {
        PlanStepState::Blocked { reason }
    }

    fn facts(kernel: Option<bool>, ingress: Option<bool>, egress: Option<bool>) -> PlanFacts {
        let row = |dimension, seen: Option<bool>| PlanDimension {
            dimension,
            state: seen.into(),
            partial: false,
            desired: false,
            observed_unix: seen.map(|_| 90),
        };
        PlanFacts {
            target: Some(ContentDigest::of(b"target")),
            class: Some(TargetClass::JobCgroup),
            protected: Vec::new(),
            impact: TargetImpact {
                tasks: Some(3),
                child_groups: None,
            },
            dimensions: vec![
                row(ContainmentDimension::KernelFrozen, kernel),
                row(ContainmentDimension::NetworkIngress, ingress),
                row(ContainmentDimension::NetworkEgress, egress),
                row(ContainmentDimension::Filesystem, None),
            ],
            bound: FactRevisions::FIRST,
            evidence_complete: true,
            unresolved_receipt: false,
            created_unix: 100,
            deadline_unix: 200,
        }
    }

    fn prepared(facts: PlanFacts) -> TestResult<ContainmentPlan> {
        ContainmentPlan::prepare(facts).ok_or_else(|| "plan".into())
    }

    fn states(plan: &ContainmentPlan) -> Vec<PlanStepState> {
        plan.steps.iter().map(|step| step.status).collect()
    }

    #[test]
    fn a_step_is_ready_only_after_a_known_open_control() -> TestResult {
        use PlanStepState::{Applied, AwaitingApproval, Waiting};
        let unknown = blocked(StepBlock::ControlUnknown);
        let (yes, no) = (Some(true), Some(false));
        let (freeze, isolate) = (DefenseAction::Freeze, DefenseAction::IsolateNetwork);
        for (kernel, ingress, egress, expected, offered) in [
            (no, None, None, [AwaitingApproval, Waiting], Some(freeze)),
            (no, yes, yes, [AwaitingApproval, Applied], Some(freeze)),
            (yes, no, yes, [Applied, AwaitingApproval], Some(isolate)),
            (yes, None, no, [Applied, AwaitingApproval], Some(isolate)),
            (yes, yes, yes, [Applied, Applied], None),
            (yes, None, None, [Applied, unknown], None),
            (yes, yes, None, [Applied, unknown], None),
            (None, no, no, [unknown, Waiting], None),
        ] {
            let plan = prepared(facts(kernel, ingress, egress))?;
            assert_eq!(states(&plan), expected);
            assert_eq!(plan.offered(), offered);
            assert_eq!(
                plan.rollback,
                [DefenseAction::LiftIsolation, DefenseAction::Thaw]
            );
            assert_eq!(
                plan.verification,
                [
                    VerificationCriterion::OriginalReceipt,
                    VerificationCriterion::KernelFrozenState,
                    VerificationCriterion::BothNetworkDirections,
                ]
            );
            let desired: Vec<_> = plan.dimensions.iter().map(|row| row.desired).collect();
            assert_eq!(desired, [true, true, true, false]);
        }
        Ok(())
    }

    #[test]
    fn an_unclear_or_shared_target_is_never_offered() -> TestResult {
        let running = || facts(Some(false), None, None);
        let class = |class| PlanFacts { class, ..running() };
        for (facts, reason) in [
            (
                class(Some(TargetClass::SharedGroup)),
                StepBlock::SharedTarget,
            ),
            (
                class(Some(TargetClass::Unsupported)),
                StepBlock::UnsupportedTarget,
            ),
            (class(None), StepBlock::TargetUnknown),
            (
                PlanFacts {
                    target: None,
                    ..running()
                },
                StepBlock::TargetUnknown,
            ),
            (
                PlanFacts {
                    protected: vec![ProtectedTarget::UserSession],
                    ..running()
                },
                StepBlock::ProtectedTarget,
            ),
            (
                PlanFacts {
                    evidence_complete: false,
                    ..running()
                },
                StepBlock::EvidenceIncomplete,
            ),
        ] {
            let plan = prepared(facts)?;
            assert_eq!(states(&plan), [blocked(reason), blocked(reason)]);
            assert_eq!(plan.offered(), None);
        }
        Ok(())
    }

    #[test]
    fn an_unresolved_receipt_never_hides_a_readback() -> TestResult {
        let unresolved = |kernel| PlanFacts {
            unresolved_receipt: true,
            ..facts(kernel, None, None)
        };
        let plan = prepared(unresolved(Some(false)))?;
        assert_eq!(states(&plan), [PlanStepState::Uncertain; 2]);
        let plan = prepared(unresolved(Some(true)))?;
        assert_eq!(
            states(&plan),
            [PlanStepState::Applied, PlanStepState::Uncertain]
        );
        assert_eq!(plan.offered(), None);
        Ok(())
    }

    #[test]
    fn a_stored_plan_cannot_bring_in_a_ready_step() -> TestResult {
        let plan = prepared(facts(Some(false), None, None))?;
        let stored = serde_json::to_value(&plan)?;
        let back: ContainmentPlan = serde_json::from_value(stored.clone())?;
        assert_eq!(back, plan);
        for (field, value) in [
            ("class", serde_json::json!("shared_group")),
            ("class", serde_json::json!("unsupported")),
            ("class", serde_json::Value::Null),
            ("target", serde_json::Value::Null),
            ("protected", serde_json::json!(["init"])),
            ("dimensions", serde_json::json!([])),
            ("rollback", serde_json::json!(["kill_process_tree"])),
            ("revision", serde_json::json!(0)),
            ("deadline_unix", serde_json::json!(100)),
        ] {
            let mut changed = stored.clone();
            changed[field] = value;
            let changed: ContainmentPlan = serde_json::from_value(changed)?;
            assert!(!changed.valid(), "{field}");
        }
        let mut early = plan.clone();
        early.steps[1].status = PlanStepState::AwaitingApproval;
        assert!(!early.valid());
        let mut claimed = plan.clone();
        claimed.steps[0].status = PlanStepState::Applied;
        assert!(!claimed.valid());
        let mut kill = plan.clone();
        kill.steps[1].action = DefenseAction::KillProcessTree;
        kill.steps[1].terms = terms(DefenseAction::KillProcessTree);
        assert!(!kill.valid());
        let mut partial = plan;
        partial.dimensions[3].partial = true;
        assert!(!partial.valid());
        partial.dimensions[3].state = DimensionState::NotApplied;
        assert!(partial.valid());
        Ok(())
    }

    #[test]
    fn only_new_content_raises_the_revision() -> TestResult {
        let held = ContainmentPlan {
            revision: 4,
            ..prepared(facts(Some(false), None, None))?
        };
        let mut later = facts(Some(false), None, None);
        later.created_unix = 150;
        later.deadline_unix = 250;
        later.dimensions[0].observed_unix = Some(140);
        let same = prepared(later)?;
        assert_eq!(same.clone().following(None).as_ref(), Some(&same));
        let same = same.following(Some(&held)).ok_or("same")?;
        assert_eq!((same.revision, same.created_unix), (4, 150));
        let next = prepared(facts(Some(true), None, None))?;
        let raised = next.clone().following(Some(&held)).ok_or("raised")?;
        assert_eq!(raised.revision, 5);
        let last = ContainmentPlan {
            revision: u64::MAX,
            ..held
        };
        assert!(next.following(Some(&last)).is_none());
        Ok(())
    }

    #[test]
    fn a_plan_ends_with_its_facts_or_its_time() -> TestResult {
        let plan = prepared(facts(Some(false), None, None))?;
        let moved = FactRevisions {
            target: 2,
            ..FactRevisions::FIRST
        };
        assert!(!plan.stale(FactRevisions::FIRST, 199));
        assert!(plan.stale(FactRevisions::FIRST, 200));
        assert!(plan.stale(FactRevisions::FIRST, 99));
        assert!(plan.stale(moved, 150));
        let mut endless = facts(Some(false), None, None);
        endless.deadline_unix = i64::MAX;
        assert!(ContainmentPlan::prepare(endless).is_none());
        Ok(())
    }

    #[test]
    fn a_client_sees_no_target_digest() -> TestResult {
        let plan = prepared(facts(Some(false), None, None))?;
        let target = plan.target.ok_or("target")?.to_string();
        let assigned = AssignedContainment::from(&plan);
        assert!(assigned.valid());
        let text = serde_json::to_string(&assigned)?;
        assert!(!text.contains(&target));
        assert!(!text.contains("bound") && !text.contains("revision"));
        assert_eq!(serde_json::from_str::<AssignedContainment>(&text)?, assigned);
        let mut repeated = assigned;
        repeated.dimensions.push(repeated.dimensions[0]);
        assert!(!repeated.valid());
        Ok(())
    }
}
