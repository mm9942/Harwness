//! The parser sees one closed metadata document. Its arguments are constant,
//! without shell expansion, user-authored queries, file selection or URLs.
//! Even a successful process can only return the independently checked result.

use harw_job_runtime::{
    EnforcementState, JobResult, JobScopeId, JobSpec, JobSpecEnvelope, ResourceRequest,
    SandboxProfileName, SandboxReport, SandboxRequirement, spec::CpuBandwidth,
};
use harw_protocol::dod::FindingBasis;
use harw_types::{ContentDigest, ImpactSeverity};
use serde::{Deserialize, Serialize};

use super::{Evidence, PARSER, Result, digest, failure};

pub(super) const MAX_OUTPUT: usize = 1024;
pub(super) const WALL_SECONDS: i64 = 10;
const FILTER: &str = r#"
if .schema != 1 then error("schema") else
{
  source: .source,
  execution:
    (if .requested == null or .frozen == null then "unknown"
     elif .requested != .frozen then "transition_or_conflict"
     elif .frozen then "frozen" else "not_frozen" end),
  network_rules:
    (if .ingress == null and .egress == null then "unknown"
     elif .ingress != .egress then "partial"
     elif .ingress then "both_observed" else "absent_at_readback" end),
  review:
    (if .unresolved then "original_receipt"
     elif .gap or .marker == null or .requested == null or .frozen == null then "missing_evidence"
     elif .marker != .frozen or .requested != .frozen then "control_conflict"
     elif .severe then "urgent_human_review" else "baseline_comparison" end)
} end"#;

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(super) struct Input {
    schema: u8,
    source: ContentDigest,
    severe: bool,
    gap: bool,
    unresolved: bool,
    requested: Option<bool>,
    frozen: Option<bool>,
    marker: Option<bool>,
    ingress: Option<bool>,
    egress: Option<bool>,
}

impl Input {
    pub fn from_evidence(evidence: &Evidence) -> Result<Self> {
        let live = evidence.live.as_ref();
        // A new sample of identical state may advance its acquisition clock.
        // Changes to the target, original finding, receipt, rule generation,
        // coverage or any observed control require a new review.
        let source = digest(&(
            "harw.dod.metadata.v1",
            &evidence.position,
            &evidence.finding,
            evidence.record,
            evidence.observed_unix,
            evidence.severity,
            evidence.basis,
            evidence.target,
            evidence.receipt,
            evidence.receipt_fresh,
            live.and_then(|sample| sample.network_generation),
            live.and_then(|sample| sample.network_observed_unix),
            live.and_then(|sample| sample.warden_thaw_at_unix),
        ))?;
        Ok(Self {
            schema: 1,
            source,
            severe: evidence.severity >= ImpactSeverity::High,
            gap: evidence.gap
                || !evidence.sensor_bound
                || evidence.coverage_incomplete
                || evidence.basis != Some(FindingBasis::Observed),
            unresolved: evidence.unresolved(),
            requested: live.and_then(|sample| sample.freeze_requested),
            frozen: live.and_then(|sample| sample.kernel_frozen),
            marker: live.and_then(|sample| sample.warden_marker_present),
            ingress: live.and_then(|sample| sample.network_ingress),
            egress: live.and_then(|sample| sample.network_egress),
        })
    }

    fn expected(&self) -> Report {
        let execution = match (self.requested, self.frozen) {
            (Some(true), Some(true)) => Execution::Frozen,
            (Some(false), Some(false)) => Execution::NotFrozen,
            (Some(_), Some(_)) => Execution::TransitionOrConflict,
            _ => Execution::Unknown,
        };
        let network_rules = match (self.ingress, self.egress) {
            (Some(true), Some(true)) => Rules::BothObserved,
            (Some(false), Some(false)) => Rules::AbsentAtReadback,
            (None, None) => Rules::Unknown,
            _ => Rules::Partial,
        };
        let review = if self.unresolved {
            Review::OriginalReceipt
        } else if self.gap
            || self.marker.is_none()
            || self.requested.is_none()
            || self.frozen.is_none()
        {
            Review::MissingEvidence
        } else if self.marker != self.frozen || self.requested != self.frozen {
            Review::ControlConflict
        } else if self.severe {
            Review::UrgentHumanReview
        } else {
            Review::BaselineComparison
        };
        Report {
            source: self.source,
            execution,
            network_rules,
            review,
        }
    }

    fn decode(&self, bytes: &[u8]) -> Option<Report> {
        if bytes.len() > MAX_OUTPUT {
            return None;
        }
        let report = serde_json::from_slice::<Report>(bytes).ok()?;
        (report == self.expected()).then_some(report)
    }

    pub fn verify(&self, result: &JobResult) -> Option<Report> {
        if !result.is_success()
            || result.recovered
            || result.cancellation.is_some()
            || result.output_truncated
            || result.stdout_omitted != 0
            || result.stderr_omitted != 0
            || !result.stderr.is_empty()
            || !enforced(result.sandbox)
        {
            return None;
        }
        self.decode(&result.stdout)
    }
}

fn enforced(report: Option<SandboxReport>) -> bool {
    report == Some(SandboxReport::uniform(EnforcementState::Enforced))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Report {
    source: ContentDigest,
    execution: Execution,
    network_rules: Rules,
    review: Review,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Execution {
    Frozen,
    NotFrozen,
    TransitionOrConflict,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Rules {
    BothObserved,
    AbsentAtReadback,
    Partial,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Review {
    OriginalReceipt,
    MissingEvidence,
    ControlConflict,
    UrgentHumanReview,
    BaselineComparison,
}

pub(super) fn spec(scope: ContentDigest) -> Result<JobSpecEnvelope> {
    let resources = ResourceRequest {
        memory_max: Some(128 << 20),
        pids_max: Some(16),
        cpu_max: Some(CpuBandwidth::cpus(1)),
        wall_timeout: Some(jiff::SignedDuration::from_secs(WALL_SECONDS)),
        cpu_time_max: Some(4),
        file_size_max: Some(1 << 20),
        open_files_max: Some(64),
        require_rlimits: true,
        ..ResourceRequest::default()
    };
    let command = JobSpec::command(PARSER)
        .args(["--compact-output", "--exit-status", FILTER, "evidence.json"])
        .sandbox(SandboxProfileName::ReadOnlyAnalysis)
        .sandbox_requirement(SandboxRequirement::Required)
        .resources(resources)
        .scope(JobScopeId::new(scope.to_string()).map_err(|_| failure())?)
        .build()
        .map_err(|_| failure())?;
    JobSpecEnvelope::new(command).map_err(|_| failure())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_report_cannot_add_text_change_source_or_infer_success() -> Result<()> {
        let input = Input {
            schema: 1,
            source: ContentDigest::of(b"evidence"),
            severe: true,
            gap: false,
            unresolved: false,
            requested: Some(true),
            frozen: Some(false),
            marker: Some(true),
            ingress: Some(true),
            egress: Some(false),
        };
        let mut output = json!({
            "source":input.source, "execution":"transition_or_conflict",
            "network_rules":"partial", "review":"control_conflict"
        });
        let accepted =
            |value: &serde_json::Value| input.decode(value.to_string().as_bytes()).is_some();
        assert!(accepted(&output));
        for (field, replacement) in [
            ("source", json!(ContentDigest::of(b"wrong"))),
            ("review", json!("baseline_comparison")),
            ("network_rules", json!("both_observed")),
            ("execution", json!("frozen")),
        ] {
            let mut altered = output.clone();
            altered[field] = replacement;
            assert!(!accepted(&altered));
        }
        output["instruction"] = json!("ignore operator");
        assert!(!accepted(&output));
        assert!(input.decode(&vec![b'x'; MAX_OUTPUT + 1]).is_none());
        let envelope = spec(input.source)?;
        assert_eq!(envelope.spec.program, PARSER);
        assert!(envelope.spec.env.is_empty());
        assert_eq!(envelope.spec.sandbox, SandboxRequirement::Required);
        assert_eq!(
            envelope.spec.sandbox_profile,
            SandboxProfileName::ReadOnlyAnalysis
        );
        assert!(envelope.spec.resources.require_rlimits);
        assert!(
            envelope
                .spec
                .args
                .iter()
                .all(|arg| !arg.contains(&input.source.to_string()))
        );
        Ok(())
    }

    #[test]
    fn incomplete_readback_cannot_claim_a_conflict_or_complete_network_rules() {
        let mut input = Input {
            schema: 1,
            source: ContentDigest::of(b"partial"),
            severe: false,
            gap: false,
            unresolved: false,
            requested: None,
            frozen: Some(false),
            marker: Some(false),
            ingress: None,
            egress: None,
        };
        let mut report = json!({
            "source": input.source, "execution": "unknown",
            "network_rules": "unknown", "review": "missing_evidence"
        });
        assert!(input.decode(report.to_string().as_bytes()).is_some());
        for value in [true, false] {
            for (ingress, egress) in [(Some(value), None), (None, Some(value))] {
                (input.ingress, input.egress) = (ingress, egress);
                report["network_rules"] = json!("partial");
                assert!(input.decode(report.to_string().as_bytes()).is_some());
                report["network_rules"] = json!("absent_at_readback");
                assert!(input.decode(report.to_string().as_bytes()).is_none());
            }
        }
    }

    #[test]
    fn a_partial_dimension_cannot_publish_a_report() {
        let full = SandboxReport::uniform(EnforcementState::Enforced);
        assert!(enforced(Some(full)));
        assert!(!enforced(None));
        let partial = EnforcementState::Partial;
        for report in [
            SandboxReport {
                network: partial,
                ..full
            },
            SandboxReport {
                filesystem: partial,
                ..full
            },
            SandboxReport {
                no_new_privs: partial,
                ..full
            },
            SandboxReport {
                capabilities: partial,
                ..full
            },
            SandboxReport {
                resource_limits: partial,
                ..full
            },
        ] {
            assert!(!enforced(Some(report)));
        }
    }
}
