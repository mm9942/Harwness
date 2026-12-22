//! One text for the context beside an assigned incident, for this pane and the
//! assistant pane. It names no digest and no id except the author of a second
//! opinion, offers no control and never suggests an answer. Everything unknown
//! keeps its own words.

use harw_config::UiLanguage;
use harw_protocol::dod::{
    AssignedCandidate, AssignedCandidateState, AssignedIncidentDetail, AssignedOperation,
    AssignedPrior, AssignedReference, AssignedReview, CandidateProgress, PriorDecision,
    ReviewedPreference, TriageAnswer,
    containment_plan::{
        AssignedContainment, PlanStepState, ProtectedTarget, StepBlock, TargetClass,
    },
    incident::{
        Consequence, ContainmentDimension, DimensionState, EvidenceSource, RequiredApproval,
        Reversibility, ReviewOutcome, ReviewReading, Uncertainty,
    },
};
use harw_types::dod_audit::DefenseAction;

use crate::i18n::{tr_args_for, tr_for};
use crate::sanitize::sanitize_inline;

// Status marks. The colour only repeats the words behind it.
const GOOD: &str = "🟢";
const LOOK: &str = "🟡";
const OPEN: &str = "⚪";

/// Every limit is named, because one that the host left out is unknown.
const LIMITS: [ContainmentDimension; 10] = [
    ContainmentDimension::FreezeRequested,
    ContainmentDimension::KernelFrozen,
    ContainmentDimension::WardenMarker,
    ContainmentDimension::NetworkIngress,
    ContainmentDimension::NetworkEgress,
    ContainmentDimension::Filesystem,
    ContainmentDimension::Ipc,
    ContainmentDimension::Devices,
    ContainmentDimension::InheritedHandles,
    ContainmentDimension::PriorSideEffects,
];

/// Lines for `detail`. None means that the host released or confirmed nothing,
/// which is not the same as a finding without evidence.
#[must_use]
pub fn detail_lines(language: UiLanguage, detail: Option<&AssignedIncidentDetail>) -> Vec<String> {
    let text = Text(language);
    let Some(detail) = detail else {
        return vec![text.label(
            "uia_defense.advice_missing",
            "No details released or confirmed for this incident.",
        )];
    };
    let mut lines = vec![text.label("uia_defense.advice_heading", "Assessment for this incident")];
    text.recommendation(&detail.candidate, &mut lines);
    if let Some(plan) = &detail.containment {
        text.containment(plan, detail.observed_unix >= plan.deadline_unix, &mut lines);
    }
    text.reviews(&detail.reviews, &mut lines);
    let evidence = &detail.evidence;
    lines.push(text.label("uia_defense.advice_supporting", "Supporting evidence"));
    text.references(&evidence.supporting, false, &mut lines);
    lines.push(text.label("uia_defense.advice_contradicting", "Contradicting evidence"));
    text.references(
        &evidence.contradicting,
        evidence.answers_withheld,
        &mut lines,
    );
    lines.push(if detail.coverage.is_empty() {
        text.label(
            "uia_defense.advice_coverage_ok",
            "No known gap in the current data",
        )
    } else {
        text.fill(
            "uia_defense.advice_coverage_gap",
            "Current gaps: {reasons}",
            &[("reasons", &text.reasons(&detail.coverage))],
        )
    });
    text.prior(&detail.prior, &mut lines);
    lines.push(text.label(
        "uia_defense.advice_context",
        "Past decisions are only context. They do not preselect an answer.",
    ));
    lines
}

struct Text(UiLanguage);

impl Text {
    fn label(&self, key: &str, english: &'static str) -> String {
        tr_for(self.0, key, english).to_owned()
    }

    fn fill(&self, key: &str, english: &str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.0, key, english, args)
    }

    fn time(&self, second: Option<i64>) -> String {
        second
            .filter(|second| *second > 0)
            .and_then(|second| jiff::Timestamp::from_second(second).ok())
            .map_or_else(
                || self.label("uia_defense.advice_time_unknown", "time unknown"),
                |at| at.to_string(),
            )
    }

    fn recommendation(&self, state: &AssignedCandidateState, lines: &mut Vec<String>) {
        let candidate = match state {
            AssignedCandidateState::NotGranted => {
                lines.push(self.label(
                    "uia_defense.advice_not_granted",
                    "Recommendation: not released",
                ));
                return;
            }
            AssignedCandidateState::Unreadable => {
                lines.push(self.label(
                    "uia_defense.advice_unreadable",
                    "Recommendation: unknown, the incident record is not readable",
                ));
                return;
            }
            AssignedCandidateState::NoneStored => {
                lines.push(self.label("uia_defense.advice_none", "Recommendation: none stored"));
                return;
            }
            AssignedCandidateState::Stored(candidate) => candidate.as_ref(),
        };
        lines.extend(self.candidate(candidate));
    }

    fn candidate(&self, candidate: &AssignedCandidate) -> Vec<String> {
        let mut lines = vec![
            self.fill(
                "uia_defense.advice_recommendation",
                "Recommendation: {operation}",
                &[("operation", &self.operation(candidate.operation))],
            ),
            self.fill(
                "uia_defense.advice_effect",
                "Effect: {effect} · {reversibility}",
                &[
                    ("effect", &self.effect(candidate.consequence)),
                    (
                        "reversibility",
                        &self.reversibility(candidate.reversibility),
                    ),
                ],
            ),
            self.fill(
                "uia_defense.advice_approval",
                "Needs: {approval}",
                &[("approval", &self.approval(candidate.approval))],
            ),
            self.fill(
                "uia_defense.advice_times",
                "Created {created} · Deadline {deadline}",
                &[
                    ("created", &self.time(Some(candidate.created_unix))),
                    ("deadline", &self.time(Some(candidate.deadline_unix))),
                ],
            ),
            self.fill(
                "uia_defense.advice_progress",
                "State: {progress}",
                &[("progress", &self.progress(candidate.progress))],
            ),
        ];
        if candidate.stale {
            lines.push(self.label(
                "uia_defense.advice_stale",
                "Outdated: facts or deadline have changed.",
            ));
        }
        if !candidate.uncertainty.is_empty() {
            lines.push(self.fill(
                "uia_defense.advice_uncertain",
                "Uncertain: {reasons}",
                &[("reasons", &self.reasons(&candidate.uncertainty))],
            ));
        }
        lines
    }

    fn action(&self, action: DefenseAction) -> String {
        match action {
            DefenseAction::Freeze => {
                self.label("uia_defense.advice_action_freeze", "Pause processes")
            }
            DefenseAction::Thaw => self.label("uia_defense.advice_action_thaw", "Resume processes"),
            DefenseAction::IsolateNetwork => {
                self.label("uia_defense.advice_action_isolate", "Block the network")
            }
            DefenseAction::LiftIsolation => {
                self.label("uia_defense.advice_action_lift", "Restore the network")
            }
            DefenseAction::KillProcessTree => {
                self.label("uia_defense.advice_action_kill", "End processes")
            }
        }
    }

    fn operation(&self, operation: AssignedOperation) -> String {
        match operation {
            AssignedOperation::VerifyEvidence => {
                self.label("uia_defense.advice_op_verify", "Check the evidence")
            }
            AssignedOperation::ReconcileReceipt { action } => self.fill(
                "uia_defense.advice_op_reconcile",
                "Clarify the original receipt for \"{action}\"",
                &[("action", &self.action(action))],
            ),
            AssignedOperation::Classification => self.label(
                "uia_defense.advice_op_classify",
                "Compare with approved normal activity",
            ),
            AssignedOperation::HumanQuestion => {
                self.label("uia_defense.advice_op_question", "Review the open question")
            }
            AssignedOperation::EnforcementProposal { action } => self.fill(
                "uia_defense.advice_op_enforce",
                "Consider the protective measure \"{action}\"",
                &[("action", &self.action(action))],
            ),
        }
    }

    fn effect(&self, consequence: Consequence) -> String {
        match consequence {
            Consequence::NoTargetChange => {
                self.label("uia_defense.advice_effect_none", "no change to the target")
            }
            Consequence::TriageRoutingOnly => self.label(
                "uia_defense.advice_effect_routing",
                "only the triage route changes",
            ),
            Consequence::PausesProcesses => self.action(DefenseAction::Freeze),
            Consequence::ResumesProcesses => self.action(DefenseAction::Thaw),
            Consequence::BlocksNetwork => self.action(DefenseAction::IsolateNetwork),
            Consequence::RestoresNetwork => self.action(DefenseAction::LiftIsolation),
            Consequence::EndsProcesses => self.action(DefenseAction::KillProcessTree),
        }
    }

    fn reversibility(&self, reversibility: Reversibility) -> String {
        match reversibility {
            Reversibility::NotApplicable => {
                self.label("uia_defense.advice_rev_na", "nothing to undo")
            }
            Reversibility::Reversible => self.label("uia_defense.advice_rev_yes", "can be undone"),
            Reversibility::Irreversible => {
                self.label("uia_defense.advice_rev_no", "cannot be undone")
            }
        }
    }

    fn approval(&self, approval: RequiredApproval) -> String {
        match approval {
            RequiredApproval::OwnerReview => {
                self.label("uia_defense.advice_approval_owner", "your review")
            }
            RequiredApproval::OperatorAnswer => self.label(
                "uia_defense.advice_approval_answer",
                "an answer to the original question",
            ),
            RequiredApproval::SignedOperatorAction => self.label(
                "uia_defense.advice_approval_signed",
                "a signed operator action",
            ),
        }
    }

    fn progress(&self, progress: CandidateProgress) -> String {
        match progress {
            CandidateProgress::Open => self.label("uia_defense.advice_progress_open", "open"),
            CandidateProgress::Underway => {
                self.label("uia_defense.advice_progress_underway", "underway")
            }
            CandidateProgress::Completed => self.label(
                "uia_defense.advice_progress_completed",
                "completed, not verified",
            ),
            CandidateProgress::Verified => {
                self.label("uia_defense.advice_progress_verified", "verified")
            }
            CandidateProgress::Failed => self.label("uia_defense.advice_progress_failed", "failed"),
            CandidateProgress::Uncertain => {
                self.label("uia_defense.advice_progress_uncertain", "outcome unclear")
            }
        }
    }

    /// What the last readback shows. `outdated` leaves nothing marked as good.
    fn containment(&self, plan: &AssignedContainment, outdated: bool, lines: &mut Vec<String>) {
        let good = if outdated { OPEN } else { GOOD };
        let unknown = || self.label("uia_defense.advice_plan_unknown", "unknown");
        lines.push(self.label(
            "uia_defense.advice_plan_heading",
            "Protection of the target",
        ));
        if outdated {
            lines.push(self.label(
                "uia_defense.advice_stale",
                "Outdated: facts or deadline have changed.",
            ));
        }
        let count = plan
            .impact
            .tasks
            .map_or_else(unknown, |tasks| tasks.to_string());
        lines.push(self.fill(
            "uia_defense.advice_plan_target",
            "Target: {class} · Running tasks: {count}",
            &[("class", &self.target_class(plan.class)), ("count", &count)],
        ));
        let protected = if !plan.protected.is_empty() {
            let list: Vec<_> = plan
                .protected
                .iter()
                .map(|target| self.protected_target(*target))
                .collect();
            list.join(", ")
        } else if plan.class.is_some() {
            self.label("uia_defense.advice_plan_protected_none", "nothing known")
        } else {
            unknown()
        };
        let line = self.fill(
            "uia_defense.advice_plan_protected",
            "Must keep running: {list}",
            &[("list", &protected)],
        );
        lines.push(if plan.protected.is_empty() {
            line
        } else {
            format!("{LOOK} {line}")
        });

        let applied = self.limits(plan, DimensionState::Applied);
        let (mark, list) = if applied.is_empty() {
            let none = self.label("uia_defense.advice_plan_applied_none", "none confirmed");
            (OPEN, none)
        } else {
            (good, applied.join(", "))
        };
        let line = self.fill(
            "uia_defense.advice_plan_applied",
            "Applied: {list}",
            &[("list", &list)],
        );
        lines.push(format!("{mark} {line}"));
        let missing = self.limits(plan, DimensionState::NotApplied);
        if !missing.is_empty() {
            let line = self.fill(
                "uia_defense.advice_plan_not_applied",
                "Not applied: {list}",
                &[("list", &missing.join(", "))],
            );
            lines.push(format!("{LOOK} {line}"));
        }
        let open = self.limits(plan, DimensionState::Unknown);
        if !open.is_empty() {
            let line = self.fill(
                "uia_defense.advice_plan_not_known",
                "Unknown: {list}",
                &[("list", &open.join(", "))],
            );
            lines.push(format!("{OPEN} {line}"));
        }
        // The oldest reading counts. One without a time sorts first and stays
        // unknown.
        let oldest = plan
            .dimensions
            .iter()
            .filter(|row| row.state != DimensionState::Unknown)
            .map(|row| row.observed_unix)
            .min();
        if let Some(at) = oldest {
            lines.push(self.fill(
                "uia_defense.advice_plan_checked",
                "State read: {time}",
                &[("time", &self.time(at))],
            ));
        }

        for (index, step) in plan.steps.iter().enumerate() {
            let mark = match step.status {
                PlanStepState::Applied => good,
                PlanStepState::AwaitingApproval
                | PlanStepState::Uncertain
                | PlanStepState::Blocked { .. } => LOOK,
                PlanStepState::Waiting => OPEN,
            };
            let line = self.fill(
                "uia_defense.advice_plan_step",
                "Step {number}, {action}: {state}",
                &[
                    ("number", &(index + 1).to_string()),
                    ("action", &self.action(step.action)),
                    ("state", &self.step(step.action, step.status)),
                ],
            );
            lines.push(format!("{mark} {line}"));
        }
    }

    /// Names of all limits in `wanted`. A partly applied one says so.
    fn limits(&self, plan: &AssignedContainment, wanted: DimensionState) -> Vec<String> {
        LIMITS
            .into_iter()
            .filter_map(|limit| {
                let row = plan.dimensions.iter().find(|row| row.dimension == limit);
                let state = row.map_or(DimensionState::Unknown, |row| row.state);
                if state != wanted {
                    return None;
                }
                let name = self.limit(limit);
                Some(if row.is_some_and(|row| row.partial) {
                    self.fill(
                        "uia_defense.advice_plan_partly",
                        "{name} (only partly)",
                        &[("name", &name)],
                    )
                } else {
                    name
                })
            })
            .collect()
    }

    fn target_class(&self, class: Option<TargetClass>) -> String {
        match class {
            Some(TargetClass::JobCgroup) => {
                self.label("uia_defense.advice_plan_class_job", "one job")
            }
            Some(TargetClass::ServiceGroup) => self.label(
                "uia_defense.advice_plan_class_service",
                "one service, app or container",
            ),
            Some(TargetClass::SharedGroup) => self.label(
                "uia_defense.advice_plan_class_shared",
                "a group with several services",
            ),
            Some(TargetClass::Unsupported) => self.label(
                "uia_defense.advice_plan_class_unsupported",
                "a kind that is not supported",
            ),
            None => self.label("uia_defense.advice_plan_unknown", "unknown"),
        }
    }

    fn protected_target(&self, target: ProtectedTarget) -> String {
        match target {
            ProtectedTarget::DefenseService => self.label(
                "uia_defense.advice_plan_protected_defense",
                "security service",
            ),
            ProtectedTarget::SystemService => {
                self.label("uia_defense.advice_plan_protected_system", "system service")
            }
            ProtectedTarget::Init => self.label(
                "uia_defense.advice_plan_protected_init",
                "system start process",
            ),
            ProtectedTarget::UserManager => self.label(
                "uia_defense.advice_plan_protected_manager",
                "user service manager",
            ),
            ProtectedTarget::UserSession => {
                self.label("uia_defense.advice_plan_protected_session", "user session")
            }
        }
    }

    fn limit(&self, limit: ContainmentDimension) -> String {
        match limit {
            ContainmentDimension::FreezeRequested => {
                self.label("uia_defense.advice_plan_limit_request", "pause request")
            }
            ContainmentDimension::KernelFrozen => {
                self.label("uia_defense.advice_plan_limit_frozen", "processes paused")
            }
            ContainmentDimension::WardenMarker => self.label(
                "uia_defense.advice_plan_limit_marker",
                "pause mark of the security service",
            ),
            ContainmentDimension::NetworkIngress => self.label(
                "uia_defense.advice_plan_limit_ingress",
                "block on incoming connections",
            ),
            ContainmentDimension::NetworkEgress => self.label(
                "uia_defense.advice_plan_limit_egress",
                "block on outgoing connections",
            ),
            ContainmentDimension::Filesystem => self.label(
                "uia_defense.advice_plan_limit_files",
                "limit on file access",
            ),
            ContainmentDimension::Ipc => self.label(
                "uia_defense.advice_plan_limit_ipc",
                "limit on contact with other programs",
            ),
            ContainmentDimension::Devices => self.label(
                "uia_defense.advice_plan_limit_devices",
                "limit on device access",
            ),
            ContainmentDimension::InheritedHandles => self.label(
                "uia_defense.advice_plan_limit_handles",
                "limit on files that were already open",
            ),
            ContainmentDimension::PriorSideEffects => self.label(
                "uia_defense.advice_plan_limit_earlier",
                "containment of earlier effects",
            ),
        }
    }

    /// Only a readback makes a step applied, so only that is called done.
    fn step(&self, action: DefenseAction, state: PlanStepState) -> String {
        match state {
            PlanStepState::Applied => match action {
                DefenseAction::Freeze => self.label(
                    "uia_defense.advice_plan_done_freeze",
                    "done. A new look at the target shows its processes paused.",
                ),
                DefenseAction::IsolateNetwork => self.label(
                    "uia_defense.advice_plan_done_isolate",
                    "done. A new look at the target shows the network blocked in both directions.",
                ),
                DefenseAction::Thaw
                | DefenseAction::LiftIsolation
                | DefenseAction::KillProcessTree => self.label(
                    "uia_defense.advice_plan_done_other",
                    "done. A new look at the target confirms it.",
                ),
            },
            PlanStepState::AwaitingApproval => self.label(
                "uia_defense.advice_plan_step_ready",
                "ready, but not approved. \
                 Only the registered approver can confirm it, not this view.",
            ),
            PlanStepState::Waiting => self.label(
                "uia_defense.advice_plan_step_waiting",
                "not started. The step before it comes first.",
            ),
            PlanStepState::Uncertain => self.label(
                "uia_defense.advice_plan_step_uncertain",
                "result unknown. An earlier action is not settled.",
            ),
            PlanStepState::Blocked { reason } => self.fill(
                "uia_defense.advice_plan_step_blocked",
                "not possible, {reason}",
                &[("reason", &self.block(reason))],
            ),
        }
    }

    fn block(&self, reason: StepBlock) -> String {
        match reason {
            StepBlock::TargetUnknown => self.label(
                "uia_defense.advice_plan_block_target",
                "the target is unknown",
            ),
            StepBlock::UnsupportedTarget => self.label(
                "uia_defense.advice_plan_block_kind",
                "this kind of target is not supported",
            ),
            StepBlock::SharedTarget => self.label(
                "uia_defense.advice_plan_block_shared",
                "it would also hit other services",
            ),
            StepBlock::ProtectedTarget => self.label(
                "uia_defense.advice_plan_block_protected",
                "it would hit something that must keep running",
            ),
            StepBlock::EvidenceIncomplete => self.label(
                "uia_defense.advice_plan_block_evidence",
                "the evidence is incomplete",
            ),
            StepBlock::ControlUnknown => self.label(
                "uia_defense.advice_plan_block_control",
                "the current protection is unknown",
            ),
        }
    }

    /// Second opinions without their free texts.
    fn reviews(&self, reviews: &[AssignedReview], lines: &mut Vec<String>) {
        if reviews.is_empty() {
            return;
        }
        lines.push(self.label("uia_defense.advice_opinion_heading", "Second opinions"));
        lines.extend(reviews.iter().map(|review| self.review(review)));
    }

    fn review(&self, review: &AssignedReview) -> String {
        let mark = if review.stale {
            OPEN
        } else {
            match review.outcome {
                ReviewOutcome::Agrees => GOOD,
                ReviewOutcome::Disagrees => LOOK,
                ReviewOutcome::Unresolved | ReviewOutcome::NotCompared => OPEN,
            }
        };
        let outcome = match review.outcome {
            ReviewOutcome::Agrees => self.label(
                "uia_defense.advice_opinion_agrees",
                "agrees with the first assessment",
            ),
            ReviewOutcome::Disagrees => self.label(
                "uia_defense.advice_opinion_disagrees",
                "disagrees with the first assessment",
            ),
            ReviewOutcome::Unresolved => self.label(
                "uia_defense.advice_opinion_unresolved",
                "cannot say whether the first assessment is right",
            ),
            ReviewOutcome::NotCompared => self.label(
                "uia_defense.advice_opinion_not_compared",
                "not compared, there was no first assessment on the same facts",
            ),
        };
        let reading = match review.reading {
            ReviewReading::Harmful => {
                self.label("uia_defense.advice_opinion_harmful", "sees it as harmful")
            }
            ReviewReading::NotHarmful => {
                self.label("uia_defense.advice_opinion_harmless", "sees it as harmless")
            }
            ReviewReading::Unresolved => self.label(
                "uia_defense.advice_opinion_unsure",
                "cannot tell if it is harmful",
            ),
        };
        let mut line = self.fill(
            "uia_defense.advice_opinion_row",
            "{author}: {outcome} · {reading} · {time}",
            &[
                ("author", &sanitize_inline(&review.author)),
                ("outcome", &outcome),
                ("reading", &reading),
                ("time", &self.time(Some(review.created_unix))),
            ],
        );
        if review.conclusion_included {
            line.push_str(" · ");
            line.push_str(&self.label(
                "uia_defense.advice_opinion_informed",
                "knew the first assessment",
            ));
        }
        if review.stale {
            line.push_str(" · ");
            line.push_str(&self.label("uia_defense.advice_mark_stale", "outdated"));
        }
        format!("{mark} {line}")
    }

    fn reasons(&self, reasons: &[Uncertainty]) -> String {
        reasons
            .iter()
            .map(|reason| match reason {
                Uncertainty::SourceGap => {
                    self.label("uia_defense.advice_un_gap", "gap in the source")
                }
                Uncertainty::SensorUnbound => {
                    self.label("uia_defense.advice_un_sensor", "sensor not confirmed")
                }
                Uncertainty::CoverageIncomplete => {
                    self.label("uia_defense.advice_un_coverage", "coverage incomplete")
                }
                Uncertainty::IndirectBasis => {
                    self.label("uia_defense.advice_un_basis", "not observed directly")
                }
                Uncertainty::TargetUnknown => {
                    self.label("uia_defense.advice_un_target", "target unknown")
                }
                Uncertainty::ReceiptUnresolved => {
                    self.label("uia_defense.advice_un_receipt", "receipt unresolved")
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn source(&self, source: EvidenceSource) -> String {
        match source {
            EvidenceSource::FindingRecord => {
                self.label("uia_defense.advice_src_finding", "Finding record")
            }
            EvidenceSource::SensorCoverage => {
                self.label("uia_defense.advice_src_coverage", "Sensor coverage")
            }
            EvidenceSource::LiveContainment => {
                self.label("uia_defense.advice_src_live", "Current state of the target")
            }
            EvidenceSource::DefenseReceipt => {
                self.label("uia_defense.advice_src_receipt", "Defense receipt")
            }
            EvidenceSource::TriageVerdict => {
                self.label("uia_defense.advice_src_verdict", "Triage result")
            }
            EvidenceSource::OperatorAnswer => {
                self.label("uia_defense.advice_src_answer", "Operator answer")
            }
            EvidenceSource::PreservedSnapshot => {
                self.label("uia_defense.advice_src_snapshot", "Preserved evidence")
            }
            EvidenceSource::IsolatedAnalysis => {
                self.label("uia_defense.advice_src_analysis", "Isolated analysis")
            }
        }
    }

    /// `withheld` makes a missing answer unknown, so it is never "none".
    fn references(&self, rows: &[AssignedReference], withheld: bool, lines: &mut Vec<String>) {
        for row in rows {
            let reference = &row.reference;
            let mut line = self.fill(
                "uia_defense.advice_evidence_row",
                "{source} · {time}",
                &[
                    ("source", &self.source(reference.source)),
                    ("time", &self.time(reference.observed_unix)),
                ],
            );
            if reference.incomplete {
                line.push_str(" · ");
                line.push_str(&self.label("uia_defense.advice_mark_incomplete", "incomplete"));
            }
            if row.stale {
                line.push_str(" · ");
                line.push_str(&self.label("uia_defense.advice_mark_stale", "outdated"));
            }
            lines.push(format!("- {line}"));
        }
        if withheld {
            lines.push(format!(
                "- {}",
                self.label(
                    "uia_defense.advice_answers_withheld",
                    "Operator answers are not visible in this view.",
                )
            ));
        } else if rows.is_empty() {
            lines.push(format!(
                "- {}",
                self.label("uia_defense.advice_evidence_none", "none known")
            ));
        }
    }

    fn prior(&self, prior: &AssignedPrior, lines: &mut Vec<String>) {
        let (decisions, omitted, preferences) = match prior {
            AssignedPrior::NotGranted => {
                lines.push(self.label(
                    "uia_defense.advice_prior_not_granted",
                    "Past decisions: not released",
                ));
                return;
            }
            AssignedPrior::NotComparable => {
                lines.push(self.label(
                    "uia_defense.advice_prior_not_comparable",
                    "Past decisions: not comparable with the current evidence",
                ));
                return;
            }
            AssignedPrior::Compared {
                decisions,
                omitted,
                preferences,
            } => (decisions, *omitted, preferences),
        };
        if decisions.is_empty() && omitted == 0 {
            lines.push(self.label(
                "uia_defense.advice_prior_none",
                "Past decisions: no comparable case",
            ));
        } else {
            lines.push(self.label(
                "uia_defense.advice_prior",
                "Past decisions in comparable cases",
            ));
            lines.extend(decisions.iter().map(|decision| self.decision(decision)));
        }
        if omitted > 0 {
            let more = self.fill(
                "uia_defense.advice_prior_more",
                "{count} more not shown",
                &[("count", &omitted.to_string())],
            );
            lines.push(format!("- {more}"));
        }
        if !preferences.is_empty() {
            let list: Vec<_> = preferences
                .iter()
                .map(|row| self.preference(*row))
                .collect();
            lines.push(self.fill(
                "uia_defense.advice_preferences",
                "Your reviewed preferences: {list}",
                &[("list", &list.join(", "))],
            ));
        }
    }

    fn decision(&self, decision: &PriorDecision) -> String {
        let answer = match decision.answer {
            TriageAnswer::AllowCurrent => {
                self.label("uia_defense.advice_ans_allow", "Allowed, check skipped")
            }
            TriageAnswer::TreatAsLow => self.label("uia_defense.advice_ans_low", "Treated as low"),
            TriageAnswer::TreatNormally => {
                self.label("uia_defense.advice_ans_normal", "Checked normally")
            }
        };
        let mut line = format!("- {answer} · {}", self.time(Some(decision.decided_unix)));
        if decision.pinned {
            line.push_str(" · ");
            line.push_str(&self.label("uia_defense.advice_pinned", "pinned"));
        }
        line
    }

    fn preference(&self, preference: ReviewedPreference) -> String {
        match preference {
            ReviewedPreference::EvidenceFirst => {
                self.label("uia_defense.advice_pref_evidence", "evidence first")
            }
            ReviewedPreference::SummaryFirst => {
                self.label("uia_defense.advice_pref_summary", "summary first")
            }
            ReviewedPreference::ExplainImpact => {
                self.label("uia_defense.advice_pref_impact", "explain effects")
            }
            ReviewedPreference::ExplainUncertainty => {
                self.label("uia_defense.advice_pref_uncertainty", "explain uncertainty")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn lines(containment: Value, reviews: Value) -> serde_json::Result<Vec<String>> {
        let mut value = json!({
            "incident": {"instance": "00000000-0000-4000-8000-000000000002", "sequence": 10},
            "observed_unix": 150,
            "candidate": {"state": "none_stored"},
            "evidence": {"answers_withheld": false},
            "prior": {"state": "not_granted"},
        });
        if !containment.is_null() {
            value["containment"] = containment;
        }
        if !reviews.is_null() {
            value["reviews"] = reviews;
        }
        let detail = serde_json::from_value(value)?;
        Ok(detail_lines(UiLanguage::English, Some(&detail)))
    }

    fn dimension(name: &str, state: &str, partial: bool, observed: i64) -> Value {
        json!({
            "dimension": name, "state": state, "partial": partial, "desired": true,
            "observed_unix": observed,
        })
    }

    fn step(action: &str, status: Value) -> Value {
        json!({
            "action": action,
            "terms": {
                "consequence": "pauses_processes", "reversibility": "reversible",
                "approval": "signed_operator_action",
                "verification": ["original_receipt", "kernel_frozen_state"],
            },
            "status": status,
        })
    }

    fn plan(dimensions: Value, steps: Value) -> Value {
        json!({
            "class": "job_cgroup", "impact": {"tasks": 3}, "dimensions": dimensions,
            "steps": steps, "deadline_unix": 200,
        })
    }

    fn review(outcome: &str, stale: bool) -> Value {
        json!({
            "author": "second-01", "outcome": outcome, "reading": "harmful",
            "findings": ["free model text"], "conclusion_included": false, "stale": stale,
            "created_unix": 100,
        })
    }

    fn has(lines: &[String], text: &str) -> bool {
        lines.iter().any(|line| line == text)
    }

    #[test]
    fn an_older_host_shows_neither_a_plan_nor_an_opinion() -> serde_json::Result<()> {
        let old = lines(Value::Null, Value::Null)?;
        assert!(!has(&old, "Protection of the target") && !has(&old, "Second opinions"));
        assert!(!old.iter().any(|line| line.contains(['🟢', '🟡', '⚪'])));
        assert_eq!(lines(Value::Null, json!([]))?, old);
        Ok(())
    }

    #[test]
    fn applied_not_applied_and_unknown_limits_stay_apart() -> serde_json::Result<()> {
        let dimensions = json!([
            dimension("network_egress", "not_applied", true, 85),
            dimension("kernel_frozen", "applied", false, 90),
            dimension("network_ingress", "not_applied", false, 80),
            {"dimension": "filesystem", "state": "unknown", "partial": false, "desired": false},
        ]);
        let shown = lines(plan(dimensions, json!([])), Value::Null)?;
        assert_eq!(
            shown[1..9],
            [
                "Recommendation: none stored",
                "Protection of the target",
                "Target: one job · Running tasks: 3",
                "Must keep running: nothing known",
                "🟢 Applied: processes paused",
                "🟡 Not applied: block on incoming connections, \
                 block on outgoing connections (only partly)",
                "⚪ Unknown: pause request, pause mark of the security service, \
                 limit on file access, limit on contact with other programs, \
                 limit on device access, limit on files that were already open, \
                 containment of earlier effects",
                "State read: 1970-01-01T00:01:20Z",
            ]
        );
        assert_eq!(shown[9], "Supporting evidence");
        Ok(())
    }

    #[test]
    fn missing_facts_are_unknown_and_zero_is_a_number() -> serde_json::Result<()> {
        let mut value = plan(json!([]), json!([]));
        value["impact"]["tasks"] = 0.into();
        value["protected"] = json!(["system_service", "user_session"]);
        let shown = lines(value.clone(), Value::Null)?;
        assert!(has(&shown, "Target: one job · Running tasks: 0"));
        assert!(has(
            &shown,
            "🟡 Must keep running: system service, user session"
        ));

        if let Some(fields) = value.as_object_mut() {
            for name in ["class", "protected", "impact"] {
                fields.remove(name);
            }
        }
        let shown = lines(value, Value::Null)?;
        assert!(has(&shown, "Target: unknown · Running tasks: unknown"));
        assert!(has(&shown, "Must keep running: unknown"));
        assert!(has(&shown, "⚪ Applied: none confirmed"));
        assert!(!shown.iter().any(|line| line.contains(GOOD)));
        assert!(!shown.iter().any(|line| line.starts_with("State read")));
        Ok(())
    }

    #[test]
    fn a_reading_without_a_time_leaves_the_time_unknown() -> serde_json::Result<()> {
        let dimensions = json!([
            dimension("kernel_frozen", "applied", false, 90),
            {"dimension": "ipc", "state": "not_applied", "partial": false, "desired": false},
        ]);
        let shown = lines(plan(dimensions, json!([])), Value::Null)?;
        assert!(has(&shown, "State read: time unknown"));
        Ok(())
    }

    #[test]
    fn only_a_step_seen_in_the_readback_is_done() -> serde_json::Result<()> {
        let blocked = |reason: &str| json!({"state": "blocked", "reason": reason});
        for (action, status, expected) in [
            (
                "freeze",
                json!({"state": "applied"}),
                "🟢 Step 1, Pause processes: done. \
                 A new look at the target shows its processes paused.",
            ),
            (
                "isolate_network",
                json!({"state": "applied"}),
                "🟢 Step 1, Block the network: done. \
                 A new look at the target shows the network blocked in both directions.",
            ),
            (
                "thaw",
                json!({"state": "applied"}),
                "🟢 Step 1, Resume processes: done. A new look at the target confirms it.",
            ),
            (
                "freeze",
                json!({"state": "awaiting_approval"}),
                "🟡 Step 1, Pause processes: ready, but not approved. \
                 Only the registered approver can confirm it, not this view.",
            ),
            (
                "freeze",
                json!({"state": "waiting"}),
                "⚪ Step 1, Pause processes: not started. The step before it comes first.",
            ),
            (
                "freeze",
                json!({"state": "uncertain"}),
                "🟡 Step 1, Pause processes: result unknown. An earlier action is not settled.",
            ),
            (
                "freeze",
                blocked("target_unknown"),
                "🟡 Step 1, Pause processes: not possible, the target is unknown",
            ),
            (
                "freeze",
                blocked("unsupported_target"),
                "🟡 Step 1, Pause processes: not possible, \
                 this kind of target is not supported",
            ),
            (
                "freeze",
                blocked("shared_target"),
                "🟡 Step 1, Pause processes: not possible, it would also hit other services",
            ),
            (
                "freeze",
                blocked("protected_target"),
                "🟡 Step 1, Pause processes: not possible, \
                 it would hit something that must keep running",
            ),
            (
                "freeze",
                blocked("evidence_incomplete"),
                "🟡 Step 1, Pause processes: not possible, the evidence is incomplete",
            ),
            (
                "freeze",
                blocked("control_unknown"),
                "🟡 Step 1, Pause processes: not possible, the current protection is unknown",
            ),
        ] {
            let shown = lines(plan(json!([]), json!([step(action, status)])), Value::Null)?;
            assert!(has(&shown, expected), "{expected}");
            assert_eq!(
                shown.iter().filter(|line| line.contains(GOOD)).count(),
                usize::from(expected.starts_with(GOOD))
            );
        }
        Ok(())
    }

    #[test]
    fn nothing_in_an_outdated_plan_is_marked_as_good() -> serde_json::Result<()> {
        let mut value = plan(
            json!([dimension("kernel_frozen", "applied", false, 90)]),
            json!([step("freeze", json!({"state": "applied"}))]),
        );
        value["deadline_unix"] = 150.into();
        let shown = lines(value, Value::Null)?;
        assert_eq!(shown[2], "Protection of the target");
        assert_eq!(shown[3], "Outdated: facts or deadline have changed.");
        assert!(has(&shown, "⚪ Applied: processes paused"));
        assert!(!shown.iter().any(|line| line.contains(GOOD)));
        Ok(())
    }

    #[test]
    fn opinions_name_their_author_and_leave_out_the_free_text() -> serde_json::Result<()> {
        let mut hidden = review("disagrees", false);
        hidden["author"] = "second\u{202e}\n02".into();
        hidden["conclusion_included"] = true.into();
        let shown = lines(
            Value::Null,
            json!([
                review("agrees", false),
                hidden,
                review("agrees", true),
                review("unresolved", false),
                review("not_compared", false),
            ]),
        )?;
        let time = "1970-01-01T00:01:40Z";
        assert_eq!(
            shown[2..8],
            [
                "Second opinions".to_owned(),
                format!(
                    "🟢 second-01: agrees with the first assessment · \
                     sees it as harmful · {time}"
                ),
                format!(
                    "🟡 second⟨U+202E⟩ 02: disagrees with the first assessment · \
                     sees it as harmful · {time} · knew the first assessment"
                ),
                format!(
                    "⚪ second-01: agrees with the first assessment · \
                     sees it as harmful · {time} · outdated"
                ),
                format!(
                    "⚪ second-01: cannot say whether the first assessment is right · \
                     sees it as harmful · {time}"
                ),
                format!(
                    "⚪ second-01: not compared, there was no first assessment on the same \
                     facts · sees it as harmful · {time}"
                ),
            ]
        );
        assert!(!shown.iter().any(|line| line.contains("free model text")));
        Ok(())
    }
}
