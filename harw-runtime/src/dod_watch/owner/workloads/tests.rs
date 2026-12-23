use super::super::super::{
    DodSystemSource, invalid,
    tests::{fixture, line, tail},
};
use super::super::{DecisionLog, DodOwnerHandle, RemoteDodOwner};
use super::*;
use harw_types::{FindingId, HostId, dod_audit::observed_cgroup};
use std::{
    fs::{self, File},
    os::unix::fs::MetadataExt as _,
    sync::Arc,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const BOOT: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
const OTHER: &str = "b7e6d5c4-b3a2-4910-a8f7-e6d5c4b3a291";
const SCOPE: &str = "/sys/fs/cgroup/job";

// Use the actual pinned export reader and owner namespace. The only mount
// used here is an isolated directory and the clock is the synthetic event.
struct Case {
    owner: DodWatch,
    view: wire::Snapshot,
    row: FindingLine,
    root: tempfile::TempDir,
}

impl Case {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let export = root.path().join("export");
        fs::create_dir(&export)?;
        let target = root.path().join("job");
        fs::create_dir(&target)?;
        let mut row = line(1, 4)?;
        let now = row.observed_at;
        row.first_seen = Some(now);
        row.scope_boot = Some(BOOT.into());
        row.scope = Some(SCOPE.into());
        row.cgroup_kid = Some(target.metadata()?.ino());
        fs::write(
            export.join("findings.jsonl"),
            format!("{}\n", serde_json::to_string(&row)?),
        )?;
        fs::write(
            export.join("health.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "written_at": serde_json::to_value(&row)?["observed_at"],
                "sensors": [],
                "ipc": {"dropped_total":0,"decode_errors_total":0}
            }))?,
        )?;
        let uid = export.metadata()?.uid();
        let source = DodSystemSource::open_verified(&export, uid, HostId::try_from_str("host-a")?)?;
        let mut owner = fixture(root.path())?;
        owner.uid = uid;
        {
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            live.header.sentinel_uid = uid;
            live.header.source = Some(source.identity.clone());
        }
        owner.source = Some(source);
        owner.ingest(tail(vec![]), now.unix_timestamp())?;
        owner.ingest(tail(vec![row.clone()]), now.unix_timestamp())?;
        let collector = Collector::fixture(File::open(root.path())?, BOOT.into());
        let sample = collector
            .sample(&row, now)
            .ok_or("missing fixture target")?;
        let visible = snapshot::project_finding(&row, true, Some(sample));
        let view: wire::Snapshot = serde_json::from_value(serde_json::json!({
            "as_of_unix": now.unix_timestamp(), "installed":true, "source":"system",
            "warden":"unknown", "health":"readable", "health_schema_version":1,
            "health_written_unix":now.unix_timestamp(), "health_stale":false,
            "sensors":[], "findings_state":"readable", "findings_complete":true,
            "findings_retained_total":1, "findings":[visible],
            "feed_head":{"instance":row.instance,"sequence":1}
        }))?;
        view.validate()?;
        Ok(Self {
            owner,
            view,
            row,
            root,
        })
    }

    fn sample(&self, view: &wire::Snapshot, boot: &str, now: OffsetDateTime) -> Option<Vec<Link>> {
        collect(
            &self.owner,
            view,
            || now,
            || {
                Some(Collector::fixture(
                    File::open(self.root.path()).ok()?,
                    boot.into(),
                ))
            },
        )
    }
}

#[test]
fn matches_only_the_current_verified_occurrence_and_live_kernel_identity() -> TestResult {
    let case = Case::new()?;
    let now = case.row.observed_at;
    let digest = case.row.record_digest.as_deref().ok_or("digest")?.parse()?;
    let target = observed_cgroup(BOOT, SCOPE, case.row.cgroup_kid.ok_or("kid")?).ok_or("target")?;
    assert_eq!(
        case.sample(&case.view, BOOT, now),
        Some(vec![(digest, target)])
    );
    assert!(case.sample(&case.view, OTHER, now).is_none());
    assert!(
        case.sample(&case.view, BOOT, now + time::Duration::seconds(31))
            .is_none()
    );
    for edit in 0..7 {
        let mut changed = case.view.clone();
        let row = changed.findings.first_mut().ok_or("row")?;
        match edit {
            0 => changed.source = wire::ExportSource::Unverified,
            1 => row.summary.push_str(" changed"),
            2 => row.record_digest = Some("cd".repeat(32)),
            3 => row.sequence = Some(2),
            4 => row.containment.as_mut().ok_or("sample")?.target_digest = "ef".repeat(32),
            5 => {
                changed.feed = Some(wire::FeedPage {
                    gap: true,
                    more: false,
                    next: None,
                    rows: vec![],
                })
            }
            _ => changed.health_stale = Some(true),
        }
        assert!(case.sample(&changed, BOOT, now).is_none());
    }
    let root = case.root.path();
    fs::rename(root.join("job"), root.join("old"))?;
    fs::create_dir(root.join("job"))?;
    assert!(case.sample(&case.view, BOOT, now).is_none());
    Ok(())
}

#[test]
fn a_displayed_origin_is_no_part_of_the_join() -> TestResult {
    let case = Case::new()?;
    let now = case.row.observed_at;
    let plain = case.sample(&case.view, BOOT, now);
    assert!(plain.as_ref().is_some_and(|links| links.len() == 1));
    let mut shown = case.view.clone();
    shown.findings.first_mut().ok_or("row")?.origin = Some(wire::FindingOrigin {
        facts: vec![wire::OriginFact {
            kind: wire::OriginKind::Host,
            value: Some("host-a".into()),
            certainty: wire::OriginCertainty::Observed,
            reason: None,
        }],
        first_seen_unix: None,
        occurrences: Some(1),
    });
    assert_eq!(case.sample(&shown, BOOT, now), plain);
    Ok(())
}

#[test]
fn refuses_duplicate_records_outside_the_visible_page_and_sequence_gaps() -> TestResult {
    let mut case = Case::new()?;
    let mut rows = Vec::new();
    for seq in 1..=wire::MAX_FINDINGS as u64 + 1 {
        let mut row = case.row.clone();
        row.finding_id = FindingId::new();
        row.seq = Some(seq);
        row.record_digest = Some(ContentDigest::of(&seq.to_le_bytes()).to_string());
        rows.push(row);
    }
    let count = rows.len() as u64;
    let mut export = tail(rows);
    case.view.findings_retained_total = Some(count);
    case.view.feed_head.as_mut().ok_or("head")?.sequence = count;
    assert!(continuous(&export, &case.view).is_some());
    let first = export.lines.first().ok_or("first")?.clone();
    export.lines.last_mut().ok_or("last")?.record_digest = first.record_digest;
    assert!(continuous(&export, &case.view).is_none());
    export.lines.last_mut().ok_or("last")?.record_digest = Some("cd".repeat(32));
    export.lines.first_mut().ok_or("first")?.seq = Some(2);
    assert!(continuous(&export, &case.view).is_none());
    export.lines.first_mut().ok_or("first")?.seq = Some(1);
    export.truncated = true;
    assert!(continuous(&export, &case.view).is_none());
    Ok(())
}

#[test]
fn changing_export_or_retired_owner_invalidates_the_join() -> TestResult {
    let case = Case::new()?;
    let now = case.row.observed_at;
    let path = case.root.path().join("export/findings.jsonl");
    let changed = std::cell::Cell::new(false);
    let result = collect(
        &case.owner,
        &case.view,
        || now,
        || {
            let mut foreign = case.row.clone();
            foreign.host = HostId::try_from_str("host-b").ok()?;
            fs::write(
                &path,
                format!("{}\n", serde_json::to_string(&foreign).ok()?),
            )
            .ok()?;
            changed.set(true);
            Some(Collector::fixture(
                File::open(case.root.path()).ok()?,
                BOOT.into(),
            ))
        },
    );
    assert!(changed.get() && result.is_none());
    let original = serde_json::to_string(&case.row)?;
    fs::write(&path, format!("{original}\n{{"))?;
    assert!(case.sample(&case.view, BOOT, now).is_none());
    fs::write(&path, format!("{original}\n"))?;
    assert!(case.sample(&case.view, BOOT, now).is_some());
    case.owner.invalidate();
    assert!(case.sample(&case.view, BOOT, now).is_none());
    Ok(())
}

#[test]
fn remote_owner_never_converts_wire_targets_to_local_observations() -> TestResult {
    let case = Case::new()?;
    let root = case.root.path();
    let remote = DodOwnerHandle::Remote(RemoteDodOwner {
        socket: root.join("absent.sock"),
        owner_uid: root.metadata()?.uid(),
        decisions: Arc::new(DecisionLog {
            directory: File::open(root)?,
            path: root.to_owned(),
        }),
        legacy: Arc::default(),
    });
    assert!(remote.observed_workloads(&case.view).is_empty());
    Ok(())
}
