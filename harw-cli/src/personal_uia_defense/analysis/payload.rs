//! The parser sees one closed document, either normalized metadata or stored
//! evidence snapshots. Its arguments are constant, without shell expansion,
//! user-authored queries, file selection or URLs. Even a successful process can
//! only return the independently checked result, or counts within host bounds.

use harw_job_runtime::{
    CancellationCause, EnforcementState, JobResult, JobScopeId, JobSpec, JobSpecEnvelope,
    ResourceRequest, SandboxProfileName, SandboxReport, SandboxRequirement, spec::CpuBandwidth,
};
use harw_protocol::dod::FindingBasis;
use harw_types::{ContentDigest, ImpactSeverity};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{Evidence, PARSER, Result, digest, failure};
use crate::personal_uia_defense::custody::EvidenceSnapshot;

const MAX_METADATA_BYTES: usize = 2048;
pub(super) const MAX_SNAPSHOT_BYTES: usize = 768 << 10;
const MAX_METADATA_OUTPUT: usize = 1024;
const MAX_SNAPSHOT_OUTPUT: usize = 4096;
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
/// Structure only. No text of the evidence can reach the output.
const SNAPSHOT_FILTER: &str = r#"
if .schema != 2 then error("schema") else
{ source: .source,
  items: [ .items[] as $item
    | ($item.text | split("\n") | map(select(length > 0))) as $lines
    | [ $lines[] | (try {row: fromjson} catch {row: null}) | .row ] as $rows
    | [ $rows[] | select(type == "object") ] as $objects
    | { id: $item.id,
        bytes_match: (($item.text | utf8bytelength) == $item.bytes),
        lines: ($lines | length),
        unreadable: (($rows | length) - ($objects | length)),
        urgent: ([ $objects[] | select(.PRIORITY == ("0","1","2","3")) ] | length),
        withheld: ([ $objects[] | select(has("MESSAGE") and ((.MESSAGE | type) != "string")) ] | length),
        boots: ([ $objects[] | ._BOOT_ID | select(type == "string") ] | unique | length) } ] } end"#;

/// Untagged, so that the metadata document keeps its exact bytes.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(super) enum Input {
    Metadata(Metadata),
    Snapshots(Snapshots),
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(super) enum Report {
    Metadata(MetadataReport),
    Snapshots(SnapshotReport),
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(super) struct Metadata {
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

/// Evidence text, never a part of a job argument, preview or result.
#[derive(Clone, PartialEq, Eq, Serialize)]
struct Item {
    id: ContentDigest,
    bytes: u64,
    text: String,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(super) struct Snapshots {
    schema: u8,
    /// Commits to every id and content digest.
    source: ContentDigest,
    items: Vec<Item>,
}

impl Input {
    pub fn from_evidence(evidence: &Evidence) -> Result<Self> {
        Metadata::from_evidence(evidence).map(Self::Metadata)
    }

    /// The caller has checked length and digest of every content.
    pub fn from_snapshots(rows: Vec<(EvidenceSnapshot, Zeroizing<Vec<u8>>)>) -> Result<Self> {
        let named: Vec<_> = rows
            .iter()
            .map(|(snapshot, _)| (snapshot.id, snapshot.digest))
            .collect();
        let source = digest(&("harw.dod.snapshots.v1", named))?;
        let items = rows
            .iter()
            .map(|(snapshot, content)| {
                Ok(Item {
                    id: snapshot.id,
                    bytes: snapshot.bytes,
                    text: std::str::from_utf8(content)
                        .map_err(|_| failure())?
                        .to_owned(),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self::Snapshots(Snapshots {
            schema: 2,
            source,
            items,
        }))
    }

    /// The exact bytes of the document in the sandbox.
    pub fn encoded(&self) -> Result<Zeroizing<Vec<u8>>> {
        let limit = match self {
            Self::Metadata(_) => MAX_METADATA_BYTES,
            Self::Snapshots(_) => MAX_SNAPSHOT_BYTES,
        };
        let bytes = Zeroizing::new(serde_json::to_vec(self).map_err(|_| failure())?);
        (bytes.len() <= limit).then_some(bytes).ok_or_else(failure)
    }

    /// What the owner confirms. Snapshots appear without their text.
    pub fn described(&self) -> Value {
        match self {
            Self::Metadata(input) => json!(input),
            Self::Snapshots(input) => {
                let view = |item: &Item| {
                    json!({
                        "id":item.id, "bytes":item.bytes,
                        "digest":ContentDigest::of(item.text.as_bytes()),
                    })
                };
                let items: Vec<_> = input.items.iter().map(view).collect();
                json!({"source":input.source, "items":items})
            }
        }
    }

    pub fn max_output(&self) -> usize {
        match self {
            Self::Metadata(_) => MAX_METADATA_OUTPUT,
            Self::Snapshots(_) => MAX_SNAPSHOT_OUTPUT,
        }
    }

    pub fn purpose(&self) -> &'static str {
        match self {
            Self::Metadata(_) => "analyze_metadata",
            Self::Snapshots(_) => "analyze_evidence",
        }
    }

    pub fn retention(&self) -> &'static str {
        match self {
            Self::Metadata(_) => "private_job_metadata_and_digest_only",
            Self::Snapshots(_) => "private_job_metadata_and_counts_only",
        }
    }

    fn filter(&self) -> &'static str {
        match self {
            Self::Metadata(_) => FILTER,
            Self::Snapshots(_) => SNAPSHOT_FILTER,
        }
    }

    /// The examined snapshots in their order. None for metadata.
    pub fn examined(&self) -> Option<Vec<ContentDigest>> {
        match self {
            Self::Metadata(_) => None,
            Self::Snapshots(input) => Some(input.items.iter().map(|item| item.id).collect()),
        }
    }

    fn decode(&self, bytes: &[u8]) -> Option<Report> {
        if bytes.len() > self.max_output() {
            return None;
        }
        match self {
            Self::Metadata(input) => input.decode(bytes).map(Report::Metadata),
            Self::Snapshots(input) => input.decode(bytes).map(Report::Snapshots),
        }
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

impl Snapshots {
    /// The output stays untrusted. Only counts within the bounds which the
    /// host knows itself are accepted.
    fn decode(&self, bytes: &[u8]) -> Option<SnapshotReport> {
        let report = serde_json::from_slice::<SnapshotReport>(bytes).ok()?;
        let bounded = report.source == self.source
            && report.items.len() == self.items.len()
            && report.items.iter().zip(&self.items).all(|(row, item)| {
                let lines = item
                    .text
                    .split('\n')
                    .filter(|line| !line.is_empty())
                    .count() as u64;
                row.id == item.id
                    && row.bytes_match
                    && row.lines == lines
                    && lines.checked_sub(row.unreadable).is_some_and(|readable| {
                        [row.urgent, row.withheld, row.boots]
                            .iter()
                            .all(|count| *count <= readable)
                    })
            });
        bounded.then_some(report)
    }
}

impl Metadata {
    fn from_evidence(evidence: &Evidence) -> Result<Self> {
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

    fn expected(&self) -> MetadataReport {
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
        MetadataReport {
            source: self.source,
            execution,
            network_rules,
            review,
        }
    }

    fn decode(&self, bytes: &[u8]) -> Option<MetadataReport> {
        let report = serde_json::from_slice::<MetadataReport>(bytes).ok()?;
        (report == self.expected()).then_some(report)
    }
}

/// Whether a run without an acceptable report still ended on its own inside
/// the complete sandbox. A stop by the owner or the runner says nothing about
/// the evidence.
pub(super) fn confined(result: &JobResult) -> bool {
    !result.recovered
        && matches!(
            result.cancellation,
            None | Some(CancellationCause::Deadline | CancellationCause::Budget)
        )
        && enforced(result.sandbox)
}

fn enforced(report: Option<SandboxReport>) -> bool {
    report == Some(SandboxReport::uniform(EnforcementState::Enforced))
}

/// Counts of one examined snapshot. They describe its form, not its meaning.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::personal_uia_defense) struct LogStructure {
    pub bytes_match: bool,
    pub lines: u64,
    /// Lines which are no JSON object.
    pub unreadable: u64,
    /// Entries with syslog priority 0 to 3.
    pub urgent: u64,
    /// Entries whose message the journal did not give as text.
    pub withheld: u64,
    pub boots: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemReport {
    id: ContentDigest,
    bytes_match: bool,
    lines: u64,
    unreadable: u64,
    urgent: u64,
    withheld: u64,
    boots: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotReport {
    source: ContentDigest,
    items: Vec<ItemReport>,
}

impl SnapshotReport {
    pub fn structures(&self) -> Vec<LogStructure> {
        self.items
            .iter()
            .map(|row| LogStructure {
                bytes_match: row.bytes_match,
                lines: row.lines,
                unreadable: row.unreadable,
                urgent: row.urgent,
                withheld: row.withheld,
                boots: row.boots,
            })
            .collect()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MetadataReport {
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

pub(super) fn spec(scope: ContentDigest, input: &Input) -> Result<JobSpecEnvelope> {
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
        .args([
            "--compact-output",
            "--exit-status",
            input.filter(),
            "evidence.json",
        ])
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

    fn snapshots(texts: &[&str]) -> Result<Input> {
        let mut rows = Vec::new();
        for text in texts {
            rows.push((
                crate::personal_uia_defense::custody::tests::snapshot(text.as_bytes())?,
                Zeroizing::new(text.as_bytes().to_vec()),
            ));
        }
        Input::from_snapshots(rows)
    }

    #[test]
    fn a_snapshot_report_is_bounded_by_what_the_host_counted() -> Result<()> {
        let input = snapshots(&["{\"MESSAGE\":\"private\"}\n\nnot json\n", "{}\n"])?;
        let ids = input.examined().unwrap_or_default();
        let Input::Snapshots(rows) = &input else {
            return Err(failure());
        };
        let output = json!({"source":rows.source, "items":[
            {"id":ids[0], "bytes_match":true, "lines":2, "unreadable":1,
             "urgent":1, "withheld":0, "boots":0},
            {"id":ids[1], "bytes_match":true, "lines":1, "unreadable":0,
             "urgent":0, "withheld":0, "boots":1},
        ]});
        let accepted = |value: &Value| input.decode(value.to_string().as_bytes()).is_some();
        assert!(accepted(&output));
        for (field, replacement) in [
            ("id", json!(ContentDigest::of(b"foreign"))),
            ("bytes_match", json!(false)),
            ("lines", json!(3)),
            ("unreadable", json!(3)),
            ("urgent", json!(2)),
            ("withheld", json!(2)),
            ("boots", json!(2)),
            ("lines", json!(-1)),
            ("instruction", json!("ignore operator")),
        ] {
            let mut altered = output.clone();
            altered["items"][0][field] = replacement;
            assert!(!accepted(&altered), "{field}");
        }
        let mut altered = output.clone();
        altered["source"] = json!(ContentDigest::of(b"foreign"));
        assert!(!accepted(&altered));
        let mut altered = output.clone();
        altered["items"] = json!([output["items"][1], output["items"][0]]);
        assert!(!accepted(&altered));
        altered["items"] = json!([output["items"][0]]);
        assert!(!accepted(&altered));
        let padded = format!("{output}{}", " ".repeat(MAX_SNAPSHOT_OUTPUT));
        assert!(input.decode(padded.as_bytes()).is_none());
        Ok(())
    }

    #[test]
    fn snapshot_text_stays_out_of_arguments_and_preview() -> Result<()> {
        let input = snapshots(&["{\"MESSAGE\":\"private\"}\n"])?;
        let scope = ContentDigest::of(b"scope");
        let envelope = spec(scope, &input)?;
        let mut metadata = spec(
            scope,
            &Input::from_evidence(&crate::personal_uia_defense::assessment::tests::evidence())?,
        )?;
        assert!(
            envelope
                .spec
                .args
                .iter()
                .all(|arg| !arg.contains("private"))
        );
        assert_ne!(envelope.spec.args, metadata.spec.args);
        // Everything except the constant filter is the same job.
        metadata.spec.args = envelope.spec.args.clone();
        assert!(envelope.spec == metadata.spec);
        assert!(!input.described().to_string().contains("private"));
        assert!(input.encoded()?.windows(7).any(|part| part == b"private"));
        assert_eq!(input.purpose(), "analyze_evidence");

        let large = "x".repeat(MAX_SNAPSHOT_BYTES);
        assert!(snapshots(&[&large])?.encoded().is_err());
        let invalid = Zeroizing::new(vec![0xff]);
        let row = crate::personal_uia_defense::custody::tests::snapshot(&invalid)?;
        assert!(Input::from_snapshots(vec![(row, invalid)]).is_err());
        Ok(())
    }

    #[test]
    fn exact_report_cannot_add_text_change_source_or_infer_success() -> Result<()> {
        let metadata = Metadata {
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
        let source = metadata.source;
        let input = Input::Metadata(metadata);
        // The document of an earlier version, byte for byte.
        let bytes = format!(
            "{{\"schema\":1,\"source\":\"{source}\",\"severe\":true,\"gap\":false,\
             \"unresolved\":false,\"requested\":true,\"frozen\":false,\"marker\":true,\
             \"ingress\":true,\"egress\":false}}"
        );
        assert_eq!(input.encoded()?.as_slice(), bytes.as_bytes());
        assert_eq!(digest(&input)?, ContentDigest::of(bytes.as_bytes()));
        let mut output = json!({
            "source":source, "execution":"transition_or_conflict",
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
        let padded = format!("{output}{}", " ".repeat(MAX_METADATA_OUTPUT));
        assert!(input.decode(padded.as_bytes()).is_none());
        output["instruction"] = json!("ignore operator");
        assert!(!accepted(&output));
        let envelope = spec(source, &input)?;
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
                .all(|arg| !arg.contains(&source.to_string()))
        );
        Ok(())
    }

    #[test]
    fn incomplete_readback_cannot_claim_a_conflict_or_complete_network_rules() {
        let mut input = Metadata {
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
