use std::fs;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use harw_protocol::{
    dod::{
        self as wire, FeedCursor, FindingBasis, LiveContainment,
        incident::{
            AssessedHypothesis, AssessmentLeaning, AssessmentUsage, CandidateDraft,
            CandidateOperation, DiagnosticCheck, EvidenceSource, HypothesisKind,
            SecurityAssessment,
        },
    },
    uia::AssistantDefenseProcessor,
};
use harw_types::{
    ImpactSeverity,
    dod_audit::{DefenseAuditRow, DefenseOutcome},
};

use super::facts::grouping;
use super::*;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const EPOCH: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
const OTHER_EPOCH: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6c";
const SENTINEL: &str = "0b4dac99-8300-42da-bb65-c44740a638d4";
const BOOT: &str = "00000000-0000-4000-8000-000000000001";

struct Fixture {
    temp: tempfile::TempDir,
    owner: IncidentOwner,
    /// Close to the wall clock, because proposals are checked against it.
    now: i64,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let owner = IncidentOwner::open(
            &directory,
            ContentDigest::of(b"owner"),
            NodeId::try_from_str("node")?,
        )?;
        Ok(Self {
            temp,
            owner,
            now: clock(),
        })
    }

    fn file(&self) -> PathBuf {
        self.temp.path().join(&self.owner.name)
    }

    fn facts(&self, number: u64) -> IncidentFacts {
        let digest = record_digest(number);
        IncidentFacts {
            epoch: EPOCH.into(),
            grouping: ObservedGrouping::Unknown,
            occurrence: FindingOccurrence {
                finding_id: finding(number),
                position: FeedCursor {
                    instance: SENTINEL.into(),
                    sequence: number,
                },
                record_digest: digest,
                rule: "exec".into(),
                severity: ImpactSeverity::High,
                basis: Some(FindingBasis::Observed),
                observed_unix: self.now - 60,
                boot: Some(BOOT.into()),
                target: Some(target()),
                process: None,
            },
            containment: Some(sample(self.now)),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::FindingRecord,
                digest,
                observed_unix: Some(self.now - 60),
                incomplete: false,
            }],
            counterevidence: Vec::new(),
            hypotheses: vec![IncidentHypothesis {
                kind: HypothesisKind::HarmfulActivity,
                supporting: vec![digest],
                contradicting: Vec::new(),
            }],
            receipts: Vec::new(),
            observed_unix: self.now,
        }
    }

    fn grouped(&self, own: u64, number: u64, members: &[u64]) -> IncidentFacts {
        IncidentFacts {
            grouping: ObservedGrouping::Group {
                number,
                members: members.iter().map(|other| finding(*other)).collect(),
            },
            ..self.facts(own)
        }
    }

    fn propose(
        &self,
        record: &IncidentRecord,
        number: u64,
        operation: CandidateOperation,
    ) -> TestResult<SecurityActionCandidate> {
        Ok(SecurityActionCandidate::propose(
            record,
            CandidateDraft {
                assistant: "assistant-a".into(),
                record_digest: record_digest(number),
                position: FeedCursor {
                    instance: SENTINEL.into(),
                    sequence: number,
                },
                operation,
                evidence: record.evidence.clone(),
                counterevidence: Vec::new(),
                uncertainty: Vec::new(),
                created_unix: self.now,
                deadline_unix: self.now + 900,
            },
        )
        .ok_or("refused proposal")?)
    }

    fn append(&self, record: &mut OwnedIncident<'_>, number: u64) -> TestResult<ContentDigest> {
        let candidate = self.propose(record.record(), number, freeze())?;
        let revision = record.record().revision;
        Ok(append_candidate(record, revision, candidate)?)
    }

    fn assessment(
        &self,
        record: &IncidentRecord,
        number: u64,
        created_unix: i64,
    ) -> IncidentAssessment {
        IncidentAssessment {
            assistant: "assistant-a".into(),
            position: FeedCursor {
                instance: SENTINEL.into(),
                sequence: number,
            },
            record_digest: record_digest(number),
            bound: record.facts,
            processor: AssistantDefenseProcessor {
                route: "near".into(),
                model: "small".into(),
                destination: "http://127.0.0.1:39101".into(),
                revision: NonZeroU64::MIN,
            },
            input_digest: ContentDigest::of(b"input"),
            output_digest: ContentDigest::of(b"output"),
            usage: AssessmentUsage {
                input_tokens: None,
                output_tokens: None,
                reserved_tokens: 4096,
            },
            result: SecurityAssessment {
                assessment: AssessmentLeaning::Inconclusive,
                hypotheses: vec![AssessedHypothesis {
                    kind: HypothesisKind::HarmfulActivity,
                    supporting: vec![EvidenceSource::FindingRecord],
                    contradicting: Vec::new(),
                }],
                counterevidence: Vec::new(),
                uncertainty: Vec::new(),
                next_questions: Vec::new(),
            },
            created_unix,
        }
    }
}

fn finding(number: u64) -> String {
    format!("919e0f2a-e61c-4330-b937-{number:012x}")
}

fn record_digest(number: u64) -> ContentDigest {
    ContentDigest::of(&number.to_le_bytes())
}

fn target() -> ContentDigest {
    ContentDigest::of(b"target")
}

fn freeze() -> CandidateOperation {
    CandidateOperation::EnforcementProposal {
        action: DefenseAction::Freeze,
    }
}

fn sample(at: i64) -> LiveContainment {
    LiveContainment {
        target_digest: target().to_string(),
        observed_unix: at,
        freeze_requested: Some(false),
        kernel_frozen: Some(false),
        warden_marker_present: Some(false),
        warden_hold_checked_unix: None,
        warden_thaw_at_unix: None,
        network_observed_unix: None,
        network_generation: None,
        network_ingress: None,
        network_egress: None,
    }
}

fn defense(number: u64, issued_unix: i64, outcome: DefenseOutcome) -> IncidentReceipt {
    IncidentReceipt::Defense {
        row: DefenseAuditRow {
            record_digest: record_digest(number),
            issued_unix,
            action: DefenseAction::Freeze,
            outcome,
        },
        readback: None,
    }
}

#[test]
fn the_same_occurrence_stays_one_record() -> TestResult {
    let setup = Fixture::new()?;
    let first = record_incident(&setup.owner, setup.facts(1))?;
    let id = first.record().id;
    assert_eq!(first.record().revision, 1);
    let mut again = setup.facts(1);
    again.occurrence.boot = None;
    again.occurrence.target = None;
    again.containment = None;
    let second = record_incident(&setup.owner, again)?;
    assert_eq!(second.record().id, id);
    assert_eq!(second.record().revision, 2);
    // A lost sample is unknown, and a known binding stays known.
    assert_eq!(second.record().containment, None);
    let [row] = second.record().occurrences.as_slice() else {
        return Err("one occurrence".into());
    };
    assert_eq!(row.boot.as_deref(), Some(BOOT));
    assert_eq!(row.target, Some(target()));
    let read = read_incident(&setup.owner, id)?.ok_or("record")?;
    assert_eq!(read.record(), second.record());
    assert!(read_incident(&setup.owner, record_digest(9))?.is_none());
    Ok(())
}

#[test]
fn one_group_number_in_two_epochs_is_two_incidents() -> TestResult {
    let setup = Fixture::new()?;
    let first = record_incident(&setup.owner, setup.grouped(1, 7, &[1]))?
        .record()
        .id;
    let mut other = setup.grouped(2, 7, &[2]);
    other.epoch = OTHER_EPOCH.into();
    let second = record_incident(&setup.owner, other)?.record().id;
    assert_ne!(first, second);
    assert_eq!(setup.owner.load()?.incidents.len(), 2);
    Ok(())
}

#[test]
fn a_later_group_joins_single_records_under_the_oldest_id() -> TestResult {
    let setup = Fixture::new()?;
    let mut early = setup.facts(1);
    early.observed_unix -= 10;
    let survivor = record_incident(&setup.owner, early)?.record().id;
    let mut second = record_incident(&setup.owner, setup.facts(2))?;
    let absorbed = second.record().id;
    let candidate = setup.append(&mut second, 2)?;

    let joined = record_incident(&setup.owner, setup.grouped(2, 7, &[1, 2]))?;
    let record = joined.record();
    assert_eq!(record.id, survivor);
    assert_eq!(record.absorbed, [absorbed]);
    assert_eq!(record.occurrences.len(), 2);
    assert_eq!(setup.owner.load()?.incidents.len(), 1);
    let [entry] = record.candidates.as_slice() else {
        return Err("one candidate".into());
    };
    assert_eq!(entry.candidate.id, candidate);
    assert!(record.stale(entry, setup.now));

    let mut resolved = read_incident(&setup.owner, absorbed)?.ok_or("resolved")?;
    assert_eq!(resolved.record(), record);
    let revision = resolved.record().revision;
    assert_eq!(
        hand_over(&mut resolved, revision, candidate, setup.now).err(),
        Some(IncidentError::Stale)
    );
    // The handle from before the join no longer names a stored record.
    let revision = second.record().revision;
    let late = setup.propose(second.record(), 2, freeze())?;
    assert_eq!(
        append_candidate(&mut second, revision, late).err(),
        Some(IncidentError::Conflict)
    );
    Ok(())
}

#[test]
fn a_wrong_revision_writes_nothing() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let candidate = setup.propose(record.record(), 1, freeze())?;
    let bytes = fs::read(setup.file())?;
    let revision = record.record().revision;
    assert_eq!(
        append_candidate(&mut record, revision + 1, candidate.clone()).err(),
        Some(IncidentError::Conflict)
    );
    assert_eq!(fs::read(setup.file())?, bytes);

    let mut slower = read_incident(&setup.owner, record.record().id)?.ok_or("record")?;
    append_candidate(&mut record, revision, candidate.clone())?;
    assert_eq!(
        append_candidate(&mut slower, revision, candidate).err(),
        Some(IncidentError::Conflict)
    );
    Ok(())
}

#[test]
fn a_proposal_moves_no_fact_and_is_kept_once() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let facts = record.record().facts;
    let id = setup.append(&mut record, 1)?;
    let revision = record.record().revision;
    let handed = hand_over(&mut record, revision, id, setup.now)?;
    assert_eq!(handed.id, id);
    assert_eq!(record.record().facts, facts);
    let revision = record.record().revision;
    let entry = record.record().candidates.first().ok_or("entry")?;
    assert_eq!(
        record.record().phase(entry, clock()),
        IncidentPhase::AwaitingHuman
    );
    assert!(!record.record().stale(entry, clock()));

    let mut repeated = setup.propose(record.record(), 1, freeze())?;
    assert_eq!(repeated.id, id);
    let shorter = CandidateDraft {
        assistant: repeated.assistant.clone(),
        record_digest: repeated.record_digest,
        position: repeated.position.clone(),
        operation: freeze(),
        evidence: Vec::new(),
        counterevidence: Vec::new(),
        uncertainty: Vec::new(),
        created_unix: setup.now,
        deadline_unix: setup.now + 600,
    };
    repeated = SecurityActionCandidate::propose(record.record(), shorter).ok_or("proposal")?;
    assert_ne!(repeated.id, id);
    assert_eq!(append_candidate(&mut record, revision, repeated)?, id);
    hand_over(&mut record, revision, id, setup.now)?;
    assert_eq!(record.record().revision, revision);
    assert_eq!(record.record().candidates.len(), 1);
    Ok(())
}

#[test]
fn a_proposal_cannot_bring_its_own_evidence() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let mut claimed = record.record().clone();
    claimed.evidence = vec![EvidenceRef {
        source: EvidenceSource::DefenseReceipt,
        digest: ContentDigest::of(b"invented"),
        observed_unix: None,
        incomplete: false,
    }];
    let candidate = setup.propose(&claimed, 1, freeze())?;
    let revision = record.record().revision;
    assert_eq!(
        append_candidate(&mut record, revision, candidate).err(),
        Some(IncidentError::Refused)
    );
    assert!(record.record().candidates.is_empty());
    Ok(())
}

#[test]
fn a_proposal_cannot_improve_the_evidence_it_names() -> TestResult {
    let setup = Fixture::new()?;
    let mut facts = setup.facts(1);
    facts.evidence[0].incomplete = true;
    facts.evidence.push(EvidenceRef {
        source: EvidenceSource::TriageVerdict,
        digest: ContentDigest::of(b"verdict"),
        observed_unix: None,
        incomplete: false,
    });
    let mut record = record_incident(&setup.owner, facts)?;
    let revision = record.record().revision;
    let changes: [fn(&mut IncidentRecord); 3] = [
        |claimed| claimed.evidence[0].incomplete = false,
        |claimed| claimed.evidence[0].observed_unix = Some(claimed.updated_unix),
        |claimed| claimed.evidence[1].observed_unix = Some(1),
    ];
    for change in changes {
        let mut claimed = record.record().clone();
        change(&mut claimed);
        let candidate = setup.propose(&claimed, 1, freeze())?;
        assert_eq!(
            append_candidate(&mut record, revision, candidate).err(),
            Some(IncidentError::Refused)
        );
    }
    // An older time and an extra doubt understate the evidence.
    let mut careful = record.record().clone();
    careful.evidence[0].observed_unix = Some(1);
    careful.evidence[1].incomplete = true;
    let candidate = setup.propose(&careful, 1, freeze())?;
    append_candidate(&mut record, revision, candidate)?;
    Ok(())
}

#[test]
fn a_changed_target_stops_the_hand_over() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let id = setup.append(&mut record, 1)?;
    let mut changed = setup.facts(1);
    let other = ContentDigest::of(b"other target");
    changed.occurrence.target = Some(other);
    changed.containment = Some(LiveContainment {
        target_digest: other.to_string(),
        ..sample(setup.now)
    });
    let mut record = record_incident(&setup.owner, changed)?;
    let revision = record.record().revision;
    assert_eq!(
        hand_over(&mut record, revision, id, setup.now).err(),
        Some(IncidentError::Stale)
    );
    assert_eq!(
        hand_over(&mut record, revision, record_digest(9), setup.now).err(),
        Some(IncidentError::Refused)
    );

    // A sample of another target is no fact of this occurrence.
    let mut foreign = setup.facts(1);
    foreign.occurrence.target = Some(other);
    assert_eq!(
        record_incident(&setup.owner, foreign).err(),
        Some(IncidentError::Refused)
    );
    Ok(())
}

#[test]
fn an_assessment_is_read_back_and_moves_no_fact() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    assert!(!fs::read_to_string(setup.file())?.contains("\"assessments\""));
    let before = record.record().clone();
    let entry = setup.assessment(&before, 1, setup.now);
    append_assessment(&mut record, before.revision, entry.clone())?;
    assert_eq!(record.record().facts, before.facts);
    assert_eq!(record.record().revision, before.revision + 1);
    assert_eq!(record.record().assessments, [entry.clone()]);
    let read = read_incident(&setup.owner, before.id)?.ok_or("record")?;
    assert_eq!(read.record(), record.record());
    assert_eq!(read_incidents(&setup.owner)?, [record.record().clone()]);
    assert_eq!(
        append_assessment(&mut record, before.revision, entry).err(),
        Some(IncidentError::Conflict)
    );
    assert_eq!(record.record().assessments.len(), 1);
    Ok(())
}

#[test]
fn an_assessment_of_other_facts_or_an_invalid_one_writes_nothing() -> TestResult {
    let setup = Fixture::new()?;
    let old = record_incident(&setup.owner, setup.facts(1))?;
    let late = setup.assessment(old.record(), 1, setup.now);
    let mut changed = setup.facts(1);
    let other = ContentDigest::of(b"other target");
    changed.occurrence.target = Some(other);
    changed.containment = Some(LiveContainment {
        target_digest: other.to_string(),
        ..sample(setup.now)
    });
    let mut record = record_incident(&setup.owner, changed)?;
    let revision = record.record().revision;
    let bytes = fs::read(setup.file())?;

    let current = setup.assessment(record.record(), 1, setup.now);
    let mut unknown = current.clone();
    unknown.record_digest = record_digest(9);
    let mut free = current.clone();
    free.usage.reserved_tokens = 0;
    let mut future = current;
    future.created_unix = setup.now + 3600;
    for (entry, error) in [
        (late, IncidentError::Stale),
        (unknown, IncidentError::Stale),
        (free, IncidentError::Refused),
        (future, IncidentError::Refused),
    ] {
        assert_eq!(
            append_assessment(&mut record, revision, entry).err(),
            Some(error)
        );
        assert_eq!(fs::read(setup.file())?, bytes);
    }
    Ok(())
}

#[test]
fn only_the_newest_assessments_are_kept_also_after_a_join() -> TestResult {
    let times = |record: &IncidentRecord| -> Vec<i64> {
        record
            .assessments
            .iter()
            .map(|entry| entry.created_unix)
            .collect()
    };
    let setup = Fixture::new()?;
    // Ten in all, of which the two oldest go.
    let start = setup.now - 20;
    let kept: Vec<i64> = (start + 2..start + 10).collect();
    assert_eq!(kept.len(), MAX_INCIDENT_ASSESSMENTS);
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    for at in start..start + 10 {
        let revision = record.record().revision;
        let entry = setup.assessment(record.record(), 1, at);
        append_assessment(&mut record, revision, entry)?;
    }
    assert_eq!(times(record.record()), kept);

    let setup = Fixture::new()?;
    for (number, offset) in [(1, 0), (2, 1)] {
        let mut record = record_incident(&setup.owner, setup.facts(number))?;
        for index in 0..5 {
            let revision = record.record().revision;
            let entry = setup.assessment(record.record(), number, start + 2 * index + offset);
            append_assessment(&mut record, revision, entry)?;
        }
    }
    let joined = record_incident(&setup.owner, setup.grouped(2, 7, &[1, 2]))?;
    assert_eq!(setup.owner.load()?.incidents.len(), 1);
    assert_eq!(times(joined.record()), kept);
    assert!(joined.record().valid());
    Ok(())
}

#[test]
fn an_assessment_keeps_an_open_proposal_current() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let id = setup.append(&mut record, 1)?;
    let revision = record.record().revision;
    let entry = setup.assessment(record.record(), 1, setup.now);
    append_assessment(&mut record, revision, entry)?;
    let entry = record.record().candidates.first().ok_or("entry")?;
    assert!(!record.record().stale(entry, clock()));
    let revision = record.record().revision;
    let handed = hand_over(&mut record, revision, id, setup.now)?;
    assert_eq!(handed.id, id);
    Ok(())
}

#[test]
fn a_refresh_of_times_keeps_the_proposal_current() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let facts = record.record().facts;
    let id = setup.append(&mut record, 1)?;
    let mut later = setup.facts(1);
    later.observed_unix += 5;
    later.containment = Some(sample(setup.now + 5));
    later.evidence[0].observed_unix = Some(setup.now);
    let mut record = record_incident(&setup.owner, later)?;
    assert_eq!(record.record().facts, facts);
    assert_eq!(record.record().updated_unix, setup.now + 5);
    assert_eq!(record.record().evidence[0].observed_unix, Some(setup.now));
    let revision = record.record().revision;
    assert_eq!(hand_over(&mut record, revision, id, setup.now)?.id, id);
    Ok(())
}

#[test]
fn only_a_later_sample_of_the_same_target_verifies_a_receipt() -> TestResult {
    let setup = Fixture::new()?;
    let mut record = record_incident(&setup.owner, setup.facts(1))?;
    let id = setup.append(&mut record, 1)?;
    let phase = |record: &IncidentRecord| {
        record
            .candidates
            .iter()
            .find(|entry| entry.candidate.id == id)
            .map(|entry| record.phase(entry, setup.now + 20))
    };
    let mut facts = setup.facts(1);
    facts.receipts = vec![defense(1, setup.now, DefenseOutcome::ObservedFrozen)];
    let record = record_incident(&setup.owner, facts.clone())?;
    assert_eq!(phase(record.record()), Some(IncidentPhase::Completed));

    facts.containment = Some(LiveContainment {
        kernel_frozen: Some(true),
        ..sample(setup.now + 5)
    });
    // A page that still shows the old outcome does not take it back.
    facts.receipts = vec![
        defense(1, setup.now, DefenseOutcome::Unresolved),
        defense(2, setup.now, DefenseOutcome::ObservedFrozen),
    ];
    let record = record_incident(&setup.owner, facts.clone())?;
    assert_eq!(record.record().receipts.len(), 1);
    assert_eq!(phase(record.record()), Some(IncidentPhase::Verified));

    facts.containment = None;
    let record = record_incident(&setup.owner, facts)?;
    assert_eq!(phase(record.record()), Some(IncidentPhase::Verified));
    Ok(())
}

#[test]
fn retention_keeps_referenced_and_unresolved_receipts() -> TestResult {
    let setup = Fixture::new()?;
    let mut facts = setup.facts(1);
    let unresolved = defense(1, 1, DefenseOutcome::Unresolved);
    let settled = defense(1, 2, DefenseOutcome::RecordedExecution);
    facts.receipts = vec![unresolved.clone(), settled.clone()];
    let mut record = record_incident(&setup.owner, facts.clone())?;
    let candidate = setup.propose(
        record.record(),
        1,
        CandidateOperation::Diagnostic {
            check: DiagnosticCheck::ReconcileReceipt {
                action: DefenseAction::Freeze,
                issued_unix: 2,
            },
        },
    )?;
    let revision = record.record().revision;
    append_candidate(&mut record, revision, candidate)?;

    facts.receipts = (10..70)
        .map(|issued| defense(1, issued, DefenseOutcome::Denied))
        .collect();
    let record = record_incident(&setup.owner, facts.clone())?;
    let receipts = &record.record().receipts;
    assert_eq!(receipts.len(), MAX_INCIDENT_RECEIPTS);
    assert!(receipts.contains(&unresolved));
    assert!(receipts.contains(&settled));
    assert!(receipts.contains(&defense(1, 69, DefenseOutcome::Denied)));
    assert!(!receipts.contains(&defense(1, 10, DefenseOutcome::Denied)));
    assert_eq!(record.record().omitted_receipts, 14);
    // The same page again offers the dropped rows, but nothing new is lost.
    let record = record_incident(&setup.owner, facts.clone())?;
    assert_eq!(record.record().receipts.len(), MAX_INCIDENT_RECEIPTS);
    assert_eq!(record.record().omitted_receipts, 14);

    facts.receipts = (100..160)
        .map(|issued| defense(1, issued, DefenseOutcome::Unresolved))
        .collect();
    let bytes = fs::read(setup.file())?;
    assert_eq!(
        record_incident(&setup.owner, facts).err(),
        Some(IncidentError::Full)
    );
    assert_eq!(fs::read(setup.file())?, bytes);
    Ok(())
}

#[test]
fn an_unreadable_store_is_never_replaced() -> TestResult {
    let setup = Fixture::new()?;
    let id = record_incident(&setup.owner, setup.facts(1))?.record().id;
    let path = setup.file();
    let sound = fs::read(&path)?;
    let refused = || -> TestResult {
        let before = fs::read(&path)?;
        assert_eq!(
            read_incident(&setup.owner, id).err(),
            Some(IncidentError::Storage)
        );
        assert_eq!(
            record_incident(&setup.owner, setup.facts(2)).err(),
            Some(IncidentError::Storage)
        );
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    };
    fs::write(&path, b"{")?;
    refused()?;
    fs::write(&path, vec![b' '; MAX_BYTES + 1])?;
    refused()?;
    fs::write(&path, &sound)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
    refused()?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    assert!(read_incident(&setup.owner, id)?.is_some());

    // The store of another owner is not this one, whatever its file name.
    let directory = File::open(setup.temp.path())?;
    let node = NodeId::try_from_str("node")?;
    let other = IncidentOwner::open(&directory, ContentDigest::of(b"other"), node)?;
    fs::copy(&path, setup.temp.path().join(&other.name))?;
    assert_eq!(
        read_incident(&other, id).err(),
        Some(IncidentError::Storage)
    );
    Ok(())
}

#[test]
fn a_reader_creates_nothing_and_a_busy_store_is_not_awaited() -> TestResult {
    let setup = Fixture::new()?;
    assert!(read_incident(&setup.owner, record_digest(1))?.is_none());
    assert_eq!(fs::read_dir(setup.temp.path())?.count(), 0);
    let held = setup.owner.lock()?;
    assert_eq!(
        record_incident(&setup.owner, setup.facts(1)).err(),
        Some(IncidentError::Busy)
    );
    drop(held);
    record_incident(&setup.owner, setup.facts(1))?;
    fs::set_permissions(setup.temp.path(), fs::Permissions::from_mode(0o750))?;
    let directory = File::open(setup.temp.path())?;
    let node = NodeId::try_from_str("node")?;
    assert_eq!(
        IncidentOwner::open(&directory, ContentDigest::of(b"owner"), node).err(),
        Some(IncidentError::Storage)
    );
    Ok(())
}

fn inbox(rows: Vec<wire::DispatchEventRow>, head: u64) -> wire::InboxPage {
    wire::InboxPage {
        owner_epoch: EPOCH.into(),
        source_current: true,
        coverage_gap: false,
        skipped_unattributed: 0,
        open_incidents: None,
        queued: 0,
        in_flight: 0,
        pending_total: 0,
        as_of_unix: 100,
        questions: Vec::new(),
        recent_answers: Vec::new(),
        journal: Some(wire::DispatchJournalPage {
            retained_total: u32::try_from(rows.len()).unwrap_or(u32::MAX),
            head_sequence: head,
            next_sequence: head,
            gap: false,
            more: false,
            rows,
        }),
        question_next: None,
        question_gap: false,
        receipt: None,
        answer_scope: None,
        terminal_committed: None,
        terminal: Vec::new(),
    }
}

#[test]
fn a_partial_journal_leaves_the_group_unknown() {
    let row = |sequence, id, number| wire::DispatchEventRow {
        sequence,
        at_unix: 1,
        kind: wire::DispatchEventKind::Grouped,
        finding_id: Some(finding(id)),
        job_id: None,
        related_job_id: None,
        incident_id: Some(number),
        detail: None,
        severity: None,
    };
    let rows = vec![row(1, 1, 7), row(2, 2, 7), row(3, 3, 8)];
    let mut page = inbox(rows.clone(), 3);
    assert_eq!(
        grouping(&page, &finding(1)),
        ObservedGrouping::Group {
            number: 7,
            members: vec![finding(1), finding(2)],
        }
    );
    assert_eq!(grouping(&page, &finding(4)), ObservedGrouping::Ungrouped);
    page.source_current = false;
    assert_eq!(grouping(&page, &finding(4)), ObservedGrouping::Unknown);
    // Older rows left the page, so a missing group row proves nothing.
    assert_eq!(
        grouping(&inbox(rows, 90), &finding(4)),
        ObservedGrouping::Unknown
    );
    let moved = vec![row(1, 1, 7), row(2, 1, 8)];
    assert_eq!(
        grouping(&inbox(moved, 2), &finding(1)),
        ObservedGrouping::Unknown
    );
    page.source_current = true;
    page.journal = None;
    assert_eq!(grouping(&page, &finding(4)), ObservedGrouping::Unknown);
}
