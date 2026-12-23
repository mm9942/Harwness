use std::{fs::File, os::unix::fs::PermissionsExt as _};

use tempfile::TempDir;

use super::*;
use crate::{
    personal_uia_defense::{
        assessment::tests::evidence,
        state::fixture,
        tests::{self as defense, occurrence},
        withdrawal,
    },
    personal_uia_provision::open_private,
};

pub(super) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn remote() -> TestResult<(TempDir, File)> {
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = open_private(root.path())?;
    Ok((root, directory))
}

/// A snapshot of the finding of [`evidence`] with this end.
pub(super) fn until(content: &[u8], retain_until: i64) -> Result<EvidenceSnapshot> {
    let evidence = evidence();
    let principal = defense::principal().map_err(|_| HostError::Revoked)?;
    EvidenceSnapshot {
        id: evidence.record,
        node: principal.assistant.coordinator.node,
        boot: None,
        incident: ContentDigest::of(b"incident"),
        position: evidence.position.clone(),
        record: evidence.record,
        method: Method::FindingRecord,
        observed_at: retain_until - DAY_SECS,
        tool_version: "harw test".into(),
        digest: ContentDigest::of(content),
        bytes: content.len() as u64,
        gaps: vec![Gap::BootUnknown],
        custody: Vec::new(),
        retain_until,
    }
    .begin(principal.membership)
}

pub(in crate::personal_uia_defense) fn snapshot(content: &[u8]) -> Result<EvidenceSnapshot> {
    until(content, now() + DAY_SECS)
}

fn examine(ids: Vec<String>) -> Action {
    Action::Evidence {
        action: DodEvidenceAction::Examine {
            occurrence: occurrence(),
            ids,
            review: DodReview { confirm: None },
        },
    }
}

#[test]
fn only_a_deletion_works_without_the_custody_duty() -> TestResult {
    let review = DodReview { confirm: None };
    let evidence = |action| Action::Evidence { action };
    let delete = evidence(DodEvidenceAction::Delete {
        id: "X".into(),
        review: review.clone(),
    });
    let export = evidence(DodEvidenceAction::Export {
        id: "X".into(),
        to: "/x/y".into(),
        review,
    });
    assert!(withdrawal(&delete));
    let principal = defense::principal()?;
    let terms = fixture::terms(&["exec"], &[])?;
    let end = now() + 3600;
    let state = fixture::assigned(&principal, Some(terms), end)?;
    for duties in [&[Duty::Orient][..], &[Duty::Analyze], &[]] {
        let state = state.granted(&principal, duties, end, now())?;
        let assignment = state.current(&principal)?;
        for action in [
            &export,
            &examine(Vec::new()),
            &evidence(DodEvidenceAction::List),
        ] {
            assert!(!withdrawal(action));
            assert!(entitled(assignment, &principal, action, now()).is_err());
        }
    }
    // Keeping evidence does not include analysing it.
    let state = state.granted(&principal, &[Duty::Custody], end, now())?;
    let assignment = state.current(&principal)?;
    assert!(entitled(assignment, &principal, &examine(Vec::new()), now()).is_err());
    Ok(())
}

#[test]
fn an_analysis_opens_only_distinct_snapshots_of_its_own_finding() -> TestResult {
    let (_root, directory) = remote()?;
    let principal = defense::principal()?;
    let mut evidence = evidence();
    let open = |evidence: &Evidence, ids: &[String]| opened(&directory, &principal, evidence, ids);
    let large = vec![b'x'; MAX_CONTENT];
    let contents: [&[u8]; 5] = [b"{}\n", b"[]\n", &large[..], &large[1..], b"5\n"];
    let mut ids = Vec::new();
    let mut store = Store::open(&directory, &principal)?;
    for content in contents {
        let row = snapshot(content)?;
        ids.push(row.id.to_string());
        store.add(row, content)?;
    }
    drop(store);
    let rows = open(&evidence, &ids[..2])?;
    assert!(
        rows.iter()
            .map(|row| row.0.id.to_string())
            .eq(ids[..2].iter().cloned())
    );
    assert_eq!(rows[1].1.as_slice(), b"[]\n");
    assert!(open(&evidence, &[]).is_err());
    assert!(open(&evidence, &ids).is_err());
    assert!(open(&evidence, &[ids[0].clone(), ids[0].clone()]).is_err());
    assert!(open(&evidence, &[ids[0].to_uppercase()]).is_err());
    assert!(open(&evidence, &[ContentDigest::of(b"unknown").to_string()]).is_err());
    // Each fits, together they are too large for one job.
    assert!(open(&evidence, &ids[2..4]).is_ok());
    assert!(open(&evidence, &ids[1..4]).is_err());
    evidence.position.sequence += 1;
    assert!(open(&evidence, &ids[..1]).is_err());
    Ok(())
}

#[test]
fn history_and_references_name_each_result_without_its_content() -> TestResult {
    let (root, directory) = remote()?;
    let principal = defense::principal()?;
    let evidence = evidence();
    let locked = Locked::at(
        &directory,
        principal.clone(),
        State::empty(),
        "unused".into(),
        "exec".into(),
    );
    assert!(references(&locked, &evidence)?.is_empty());
    let counts = summary(&locked);
    assert_eq!(
        (&counts["snapshots"], &counts["disk_bytes"]),
        (&json!(0), &json!(0))
    );

    let row = snapshot(b"{}\n")?;
    let mut store = Store::open(&directory, &principal)?;
    store.add(row.clone(), b"{}\n")?;
    drop(store);
    let result = LogStructure {
        bytes_match: true,
        lines: 1,
        unreadable: 0,
        urgent: 0,
        withheld: 0,
        boots: 0,
    };
    let plan = ContentDigest::of(b"plan");
    assert!(examined(&locked, &[row.id], plan, Some(&[])).is_err());
    examined(&locked, &[row.id], plan, None)?;
    let rows = examined(&locked, &[row.id], plan, Some(&[result]))?;
    assert_eq!(rows[0].custody.len(), 3);
    assert!(rows[0].valid(&row.node));

    let found = references(&locked, &evidence)?;
    // The failed parser run is part of the history and no result.
    assert_eq!(found.len(), 2);
    assert!(
        found
            .iter()
            .any(|item| item.digest == row.id && !item.analysis)
    );
    assert!(
        found
            .iter()
            .any(|item| item.digest != row.id && item.analysis)
    );
    assert!(found.iter().all(|item| item.incomplete));
    let mut other = super::super::assessment::tests::evidence();
    other.position.sequence += 1;
    assert!(references(&locked, &other)?.is_empty());

    let mut store = Store::open(&directory, &principal)?;
    for number in 0..MAX_REFERENCES {
        let content = number.to_string();
        store.add(snapshot(content.as_bytes())?, content.as_bytes())?;
    }
    drop(store);
    assert_eq!(references(&locked, &evidence)?.len(), MAX_REFERENCES);
    let counts = summary(&locked);
    assert_eq!(counts["snapshots"], json!(MAX_REFERENCES + 1));
    assert_eq!(counts["disk_limit_bytes"], json!(MAX_DISK));

    let view = list(&directory, &principal)?;
    assert_eq!(view["snapshots"][0]["incomplete"], json!(true));
    assert_eq!(view["removal_confirmed"], json!(true));
    for entry in std::fs::read_dir(root.path())? {
        let index = entry?.path().join("index.sealed");
        if index.exists() {
            std::fs::write(index, b"{}")?;
        }
    }
    // An unreadable store is unknown and not empty.
    assert_eq!(summary(&locked), json!({"state":"unknown"}));
    assert!(list(&directory, &principal).is_err());
    assert!(references(&locked, &evidence).is_err());
    Ok(())
}
