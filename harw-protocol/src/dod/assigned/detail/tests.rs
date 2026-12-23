use serde_json::json;

use super::super::super::{
    ExportSource, FindingRow, InboxPage, ReadState, SnapshotRequest, incident::EvidenceSource,
};
use super::super::AssignmentAdvice;
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const FINDING: &str = "00000000-0000-4000-8000-000000000002";
const SENTINEL: &str = "00000000-0000-4000-8000-000000000003";
const OWNER: &str = "00000000-0000-4000-8000-000000000001";

fn reference(source: EvidenceSource, observed_unix: Option<i64>) -> EvidenceRef {
    EvidenceRef {
        source,
        digest: harw_types::ContentDigest::of(b"observation"),
        observed_unix,
        incomplete: false,
    }
}

fn detail(sequence: u64) -> AssignedIncidentDetail {
    AssignedIncidentDetail {
        incident: FeedCursor {
            instance: SENTINEL.into(),
            sequence,
        },
        observed_unix: 30,
        candidate: AssignedCandidateState::Stored(Box::new(AssignedCandidate {
            operation: AssignedOperation::EnforcementProposal {
                action: DefenseAction::Freeze,
            },
            consequence: Consequence::PausesProcesses,
            reversibility: Reversibility::Reversible,
            approval: RequiredApproval::SignedOperatorAction,
            uncertainty: vec![Uncertainty::SourceGap],
            created_unix: 20,
            deadline_unix: 40,
            progress: CandidateProgress::Open,
            stale: false,
        })),
        evidence: AssignedEvidence {
            supporting: vec![AssignedReference {
                reference: reference(EvidenceSource::TriageVerdict, None),
                stale: true,
            }],
            contradicting: Vec::new(),
            answers_withheld: true,
        },
        prior: AssignedPrior::Compared {
            decisions: vec![PriorDecision {
                answer: TriageAnswer::TreatAsLow,
                decided_unix: 10,
                pinned: true,
            }],
            omitted: 2,
            preferences: vec![ReviewedPreference::EvidenceFirst],
        },
        coverage: Vec::new(),
        containment: None,
        reviews: Vec::new(),
        work: None,
    }
}

/// Two assigned occurrences, each with its detail.
fn snapshot() -> TestResult<Snapshot> {
    let mut snapshot = Snapshot::no_assignments();
    snapshot.as_of_unix = 30;
    snapshot.source = ExportSource::System;
    snapshot.installed = true;
    snapshot.health = ReadState::Readable;
    snapshot.health_schema_version = Some(1);
    snapshot.health_written_unix = Some(28);
    snapshot.health_stale = Some(false);
    snapshot.findings_state = ReadState::Readable;
    snapshot.inbox = Some(serde_json::from_value::<InboxPage>(json!({
        "owner_epoch": OWNER, "source_current": true, "coverage_gap": false,
        "skipped_unattributed": 0, "queued": 0, "in_flight": 0, "pending_total": 0,
        "as_of_unix": 30, "questions": [], "recent_answers": [],
    }))?);
    for sequence in [5, 6] {
        snapshot
            .findings
            .push(serde_json::from_value::<FindingRow>(json!({
                "id": FINDING, "rule": "unexpected.exec", "severity": "high",
                "observed_unix": 25, "summary": "", "instance": SENTINEL, "sequence": sequence,
                "record_digest": "ab".repeat(32), "scope_obfuscated": true,
            }))?);
        snapshot.assignments.push(AssignedIncident {
            finding_id: FINDING.into(),
            record_digest: "ab".repeat(32),
            rule: "unexpected.exec".into(),
            assistant_instance: "primary".into(),
            assistant_name: "Mira".into(),
            source: "cd".repeat(32),
            coordinator_epoch: 7,
            sentinel: SENTINEL.into(),
            sequence,
            assignment_revision: 23,
            grant_revision: 24,
            expires_unix: 54,
            advice: AssignmentAdvice::MonitorOnly,
            ticket: None,
        });
        snapshot.assigned_details.push(detail(sequence));
    }
    Ok(snapshot)
}

#[test]
fn a_detail_round_trips_without_a_private_reference() -> TestResult {
    let snapshot = snapshot()?;
    snapshot.validate()?;
    let text = serde_json::to_string(&snapshot)?;
    assert_eq!(serde_json::from_str::<Snapshot>(&text)?, snapshot);

    let text = serde_json::to_string(&snapshot.assigned_details)?;
    for key in ["ticket", "finding_id", "owner_epoch", "target", "boot"] {
        assert!(!text.contains(&format!("\"{key}\"")), "{key}");
    }
    let operation = AssignedOperation::from(&CandidateOperation::HumanQuestion {
        ticket: crate::dod::QuestionTicket {
            owner_epoch: OWNER.into(),
            finding_id: FINDING.into(),
            record_digest: "ab".repeat(32),
            revision: 3,
        },
    });
    assert_eq!(
        serde_json::to_value(operation)?,
        json!({"kind": "human_question"})
    );
    Ok(())
}

#[test]
fn a_later_field_stays_readable_and_a_later_value_costs_only_its_detail() -> TestResult {
    let original = snapshot()?;
    let mut later = serde_json::to_value(&original)?;
    later["assigned_details"][0]["evidence"]["later"] = json!(true);
    assert_eq!(serde_json::from_value::<Snapshot>(later)?, original);

    for path in ["/candidate/state", "/candidate/progress", "/prior/state"] {
        let mut later = serde_json::to_value(&original)?;
        *later["assigned_details"][0]
            .pointer_mut(path)
            .ok_or("path")? = json!("later_value");
        let read = serde_json::from_value::<Snapshot>(later)?;
        read.validate()?;
        assert_eq!(read.assignments, original.assignments);
        assert_eq!(read.assigned_details, original.assigned_details[1..]);
    }
    Ok(())
}

#[test]
fn a_detail_belongs_to_exactly_one_row_and_keeps_its_bounds() -> TestResult {
    let original = snapshot()?;
    for case in 0..12 {
        let mut snapshot = original.clone();
        let detail = &mut snapshot.assigned_details[0];
        let row = detail.evidence.supporting[0].clone();
        let AssignedCandidateState::Stored(candidate) = &mut detail.candidate else {
            return Err("candidate".into());
        };
        match case {
            0 => detail.incident.sequence = 9,
            1 => detail.incident.instance = OWNER.into(),
            2 => detail.incident.sequence = 6,
            3 => detail.observed_unix += 1,
            4 => detail.evidence.supporting = vec![row; MAX_DETAIL_EVIDENCE + 1],
            5 => detail.evidence.contradicting = vec![row; MAX_DETAIL_EVIDENCE + 1],
            6 => candidate.deadline_unix = candidate.created_unix,
            7 => candidate.deadline_unix = candidate.created_unix + MAX_CANDIDATE_SECS + 1,
            8 => {
                candidate.created_unix = 0;
                candidate.deadline_unix = 1;
            }
            9 => detail.coverage = vec![Uncertainty::SourceGap; 2],
            10 => {
                detail.prior = AssignedPrior::Compared {
                    decisions: vec![
                        PriorDecision {
                            answer: TriageAnswer::AllowCurrent,
                            decided_unix: 10,
                            pinned: false,
                        };
                        MAX_PRIOR_DECISIONS + 1
                    ],
                    omitted: 0,
                    preferences: Vec::new(),
                }
            }
            _ => {
                detail.prior = AssignedPrior::Compared {
                    decisions: Vec::new(),
                    omitted: 0,
                    preferences: vec![ReviewedPreference::SummaryFirst; 2],
                }
            }
        }
        assert!(snapshot.validate().is_err(), "accepted invalid case {case}");
        snapshot.assigned_details.clear();
        snapshot.validate()?;
    }
    Ok(())
}

#[test]
fn only_the_detail_view_keeps_details_and_repeats_itself() -> TestResult {
    let original = snapshot()?;
    let plain = original.clone().into_assignment_view()?;
    assert!(plain.assigned_details.is_empty());
    assert!(!serde_json::to_string(&plain)?.contains("assigned_details"));

    let view = original.clone().into_assignment_detail_view()?;
    assert_eq!(view.assigned_details, original.assigned_details);
    assert_eq!(view.assignments, plain.assignments);
    assert_eq!(view.clone().into_assignment_detail_view()?, view);

    let mut empty = original;
    empty.assignments.clear();
    empty.assigned_details.clear();
    assert_eq!(
        empty.into_assignment_detail_view()?,
        Snapshot::no_assignments()
    );
    Ok(())
}

#[test]
fn an_older_host_never_sees_the_new_query_field() -> TestResult {
    let plain = SnapshotRequest::assigned();
    plain.validate()?;
    assert_eq!(
        serde_json::to_value(&plain)?,
        json!({"assignments_only": true, "include_inbox": true})
    );
    let detailed = SnapshotRequest::assigned_details();
    detailed.validate()?;
    assert_eq!(
        serde_json::to_value(&detailed)?["include_assigned_details"],
        true
    );
    let alone = SnapshotRequest {
        include_assigned_details: true,
        ..SnapshotRequest::default()
    };
    assert!(alone.validate().is_err());
    let receipt = SnapshotRequest {
        include_inbox: true,
        include_assigned_details: true,
        receipt_request_id: Some(FINDING.into()),
        ..SnapshotRequest::default()
    };
    assert!(receipt.validate().is_err());
    Ok(())
}
