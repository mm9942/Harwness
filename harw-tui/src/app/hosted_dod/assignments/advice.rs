//! One text for the context beside an assigned incident, for this pane and the
//! assistant pane. It names no digest or id, offers no control and never
//! suggests an answer. Everything unknown keeps its own words.

use harw_config::UiLanguage;
use harw_protocol::dod::{
    AssignedCandidate, AssignedCandidateState, AssignedIncidentDetail, AssignedOperation,
    AssignedPrior, AssignedReference, CandidateProgress, PriorDecision, ReviewedPreference,
    TriageAnswer,
    incident::{Consequence, EvidenceSource, RequiredApproval, Reversibility, Uncertainty},
};
use harw_types::dod_audit::DefenseAction;

use crate::i18n::{tr_args_for, tr_for};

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
