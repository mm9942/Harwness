use super::*;
use harw_dod_warden_proto::{CgroupKernelId, CgroupTarget, EscalationStage, WardenAction};
use harw_types::{ApprovalActor, CgroupId, FindingId};
use jiff::Timestamp;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

struct TestDir(PathBuf);

impl TestDir {
    fn create() -> super::io::Result<Self> {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "harw-approval-test-{}-{unique}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn open(&self) -> io::Result<Journal> {
        Ok(Journal::new(File::open(&self.0)?))
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entry(digest: ContentDigest, nonce: u8) -> Result<Entry, Box<dyn std::error::Error>> {
    let cgroup = CgroupId::try_from_str("harw.slice/disposable")?;
    let scope = "deterministic-proposal";
    let peer = 1002;
    Ok(Entry {
        spool_id: format!("{:020}-{digest}", 1),
        proposal: Proposal {
            digest: ContentDigest::of(scope.as_bytes()).to_string(),
            finding: "finding-1".to_owned(),
            record_digest: digest.to_string(),
            rule: "blocked-egress".to_owned(),
            severity: "high".to_owned(),
            cgroup: cgroup.to_string(),
            kernel_id: 4242,
            hold_secs: 30,
            expires_at: 170,
        },
        policy_digest: ContentDigest::of(b"policy"),
        requester_uid: peer,
        requester_pid: 123,
        requester_start_ticks: 12_345,
        authentication: Authentication::PolkitAuthAdmin,
        administrator_uid: None,
        authorization: AuthorizationBody {
            finding_id: FindingId::try_from_str("finding-1")?,
            approver: ApprovalActor::Operator {
                id: format!("polkit-requester:uid:{peer}"),
            },
            action: WardenAction::FreezeCgroup {
                cgroup: cgroup.clone(),
            },
            stage: EscalationStage::RuleTriggered,
            target: CgroupTarget::new(
                cgroup,
                CgroupKernelId::new(4242)?,
                Timestamp::from_second(100)?,
            ),
            hold_secs: Some(30),
            irreversible_ack: false,
            nonce: [nonce; 16],
            issued_at: Timestamp::from_second(120)?,
            expires_at: Timestamp::from_second(135)?,
        },
        submission_started: false,
        before: None,
        outcome: Outcome::Unresolved,
    })
}

#[test]
fn test_exact_intent_survives_restart_and_torn_result_without_resubmission()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::create()?;
    let digest = ContentDigest::of(b"original");
    let expected = entry(digest, 42)?;
    let initial = dir.open()?;
    initial.begin(digest, &expected)?;
    initial.mark_submission(digest)?;
    // Power loss before rename: the previous complete durable input remains.
    fs::write(dir.0.join(format!("{}.tmp", entry_name(digest))), b"{")?;
    drop(initial);
    let restarted = dir.open()?;
    let recovered = restarted.get(digest)?.ok_or_else(invalid)?;
    assert_eq!(recovered.authorization, expected.authorization);
    assert_eq!(recovered.outcome, Outcome::Unresolved);
    assert!(recovered.submission_started);
    assert_eq!(recovered.administrator_uid, None);
    let attempt = restarted.begin(digest, &entry(digest, 9)?);
    assert_eq!(
        attempt.err().map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists)
    );
    restarted.finish(digest, Outcome::RecordedExecution)?;
    drop(restarted);
    assert_eq!(
        dir.open()?.get(digest)?.ok_or_else(invalid)?.outcome,
        Outcome::RecordedExecution
    );
    Ok(())
}

#[test]
fn test_retention_reclaims_terminal_quota_and_preserves_pending_replay_fence()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::create()?;
    let journal = dir.open()?;
    let unresolved = ContentDigest::of(b"unresolved");
    let terminal = ContentDigest::of(b"terminal");
    journal.begin(unresolved, &entry(unresolved, 1)?)?;
    journal.mark_submission(unresolved)?;
    journal.begin(terminal, &entry(terminal, 2)?)?;
    assert!(
        journal
            .finish(terminal, Outcome::RecordedExecution)
            .is_err()
    );
    journal.finish(terminal, Outcome::Denied)?;
    assert!(journal.prepare(2000, 1999)?);
    assert!(journal.get(terminal)?.is_none());
    assert_eq!(
        journal.get(unresolved)?.ok_or_else(invalid)?.outcome,
        Outcome::Unresolved
    );
    drop(journal);
    // A wall-clock correction must not make a retired source record eligible.
    assert!(!dir.open()?.prepare(120, 100)?);
    Ok(())
}

#[test]
fn test_expired_unknowns_reclaim_full_capacity_behind_durable_recipient_tombstones()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::create()?;
    let journal = dir.open()?;
    let mut newest = String::new();
    for index in 0..MAX_APPROVALS {
        let digest = ContentDigest::of(&index.to_le_bytes());
        let mut row = entry(digest, u8::try_from(index)?)?;
        row.spool_id = format!("{:020}-{digest}", index + 1);
        newest.clone_from(&row.spool_id);
        journal.begin(digest, &row)?;
        journal.mark_submission(digest)?;
    }
    assert!(!journal.prepare(2000, 1999)?);
    assert!(journal.prepare(200_000, 199_999)?);
    assert!(journal.entries()?.is_empty());
    drop(journal);
    let restarted = dir.open()?;
    assert!(restarted.retired_unresolved(&newest, 1002)?);
    assert!(!restarted.retired_unresolved(&newest, 1003)?);
    assert!(!restarted.prepare(200, 100)?);
    Ok(())
}
