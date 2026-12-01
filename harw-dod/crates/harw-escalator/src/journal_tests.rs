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
            action: Action::Freeze,
            original: None,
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
        outcome: Outcome::Unresolved,
        hold_settled: false,
    })
}

#[test]
fn test_exact_intent_survives_restart_and_torn_result_without_resubmission()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::create()?;
    let digest = ContentDigest::of(b"original");
    let expected = entry(digest, 42)?;
    let initial = dir.open()?;
    initial.begin(freeze_key(digest), &expected)?;
    initial.mark_submission(freeze_key(digest))?;
    // Power loss before rename: the previous complete durable input remains.
    fs::write(
        dir.0
            .join(format!("{}.tmp", entry_name(freeze_key(digest)))),
        b"{",
    )?;
    drop(initial);
    let restarted = dir.open()?;
    let recovered = restarted.get(freeze_key(digest))?.ok_or_else(invalid)?;
    assert_eq!(recovered.authorization, expected.authorization);
    assert_eq!(recovered.outcome, Outcome::Unresolved);
    assert!(recovered.submission_started);
    assert_eq!(recovered.administrator_uid, None);
    let attempt = restarted.begin(freeze_key(digest), &entry(digest, 9)?);
    assert_eq!(
        attempt.err().map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists)
    );
    restarted.finish(freeze_key(digest), Outcome::RecordedExecution)?;
    drop(restarted);
    assert_eq!(
        dir.open()?
            .get(freeze_key(digest))?
            .ok_or_else(invalid)?
            .outcome,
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
    journal.begin(freeze_key(unresolved), &entry(unresolved, 1)?)?;
    journal.mark_submission(freeze_key(unresolved))?;
    journal.begin(freeze_key(terminal), &entry(terminal, 2)?)?;
    assert!(
        journal
            .finish(freeze_key(terminal), Outcome::RecordedExecution)
            .is_err()
    );
    journal.finish(freeze_key(terminal), Outcome::Denied)?;
    assert!(journal.prepare(2000, 1999, Action::Freeze)?);
    assert!(journal.get(freeze_key(terminal))?.is_none());
    assert_eq!(
        journal
            .get(freeze_key(unresolved))?
            .ok_or_else(invalid)?
            .outcome,
        Outcome::Unresolved
    );
    drop(journal);
    // A wall-clock correction must not make a retired source record eligible.
    assert!(!dir.open()?.prepare(120, 100, Action::Freeze)?);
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
        journal.begin(freeze_key(digest), &row)?;
        journal.mark_submission(freeze_key(digest))?;
    }
    assert!(!journal.prepare(2000, 1999, Action::Freeze)?);
    assert!(journal.prepare(200_000, 199_999, Action::Freeze)?);
    assert!(journal.entries()?.is_empty());
    drop(journal);
    let restarted = dir.open()?;
    assert!(restarted.retired_unresolved(&newest, 1002, Action::Freeze)?);
    assert!(!restarted.retired_unresolved(&newest, 1003, Action::Freeze)?);
    assert!(!restarted.prepare(200, 100, Action::Freeze)?);
    Ok(())
}

#[test]
fn test_exact_hold_settlement_recovers_a_saturated_freeze_slot_after_restart()
-> Result<(), Box<dyn std::error::Error>> {
    use harw_dod_warden_proto::TimedFreezeStatus;

    let dir = TestDir::create()?;
    let journal = dir.open()?;
    for index in 0..MAX_APPROVALS {
        let digest = ContentDigest::of(&index.to_le_bytes());
        let row = entry(digest, u8::try_from(index)?)?;
        let key = freeze_key(digest);
        journal.begin(key, &row)?;
        journal.mark_submission(key)?;
        journal.finish(key, Outcome::RecordedExecution)?;
    }
    drop(journal);

    let journal = dir.open()?;
    let digest = ContentDigest::of(&0_usize.to_le_bytes());
    let original = journal.get(freeze_key(digest))?.ok_or_else(invalid)?;
    let nonce = "00".repeat(16);
    journal.apply_hold_status(
        digest,
        &original.proposal.digest,
        &nonce,
        TimedFreezeStatus::Unknown,
    )?;
    assert!(!journal.prepare(200_000, 199_999, Action::Freeze)?);
    journal.apply_hold_status(
        digest,
        &original.proposal.digest,
        &nonce,
        TimedFreezeStatus::Settled,
    )?;
    assert!(journal.prepare(200_000, 199_999, Action::Freeze)?);
    assert_eq!(journal.entries()?.len(), MAX_APPROVALS - 1);
    assert!(journal.get(freeze_key(digest))?.is_none());
    Ok(())
}

fn freeze_key(digest: ContentDigest) -> JournalKey {
    JournalKey {
        digest,
        action: Action::Freeze,
    }
}

#[test]
fn test_thaw_has_an_independent_one_shot_identity_and_retains_its_freeze_until_release()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::create()?;
    let digest = ContentDigest::of(b"one-finding");
    let journal = dir.open()?;
    let freeze = entry(digest, 42)?;
    journal.begin(freeze_key(digest), &freeze)?;
    journal.mark_submission(freeze_key(digest))?;
    journal.finish(freeze_key(digest), Outcome::ObservedFrozen)?;
    // The originating finding may age out while Warden still owns its containment.
    assert!(journal.prepare(200_000, 199_999, Action::Thaw)?);
    assert!(
        journal
            .get(freeze_key(digest))?
            .ok_or_else(invalid)?
            .holds_original()
    );

    let key = JournalKey {
        digest,
        action: Action::Thaw,
    };
    let mut thaw = entry(digest, 43)?;
    thaw.proposal.action = Action::Thaw;
    thaw.proposal.hold_secs = 0;
    thaw.proposal.original = Some(crate::wire::OriginalFreeze {
        approval_digest: freeze.proposal.digest.clone(),
        nonce: "2a".repeat(16),
        thaw_at: Timestamp::from_second(150)?,
    });
    thaw.authorization.action = WardenAction::ThawCgroup {
        cgroup: thaw.authorization.target.path.clone(),
    };
    thaw.authorization.hold_secs = None;
    journal.begin(key, &thaw)?;
    journal.mark_submission(key)?;
    drop(journal);

    let restarted = dir.open()?;
    let duplicate = restarted.begin(key, &thaw);
    assert_eq!(
        duplicate.err().map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists)
    );
    assert_eq!(
        restarted
            .get(freeze_key(digest))?
            .ok_or_else(invalid)?
            .outcome,
        Outcome::ObservedFrozen
    );
    use harw_dod_warden_proto::TimedFreezeStatus;

    restarted.finish(key, Outcome::ObservedThawed)?;
    assert!(
        restarted
            .apply_hold_status(
                digest,
                &freeze.proposal.digest,
                &"01".repeat(16),
                TimedFreezeStatus::Settled
            )
            .is_err()
    );
    restarted.apply_hold_status(
        digest,
        &freeze.proposal.digest,
        &"2a".repeat(16),
        TimedFreezeStatus::Unknown,
    )?;
    assert!(restarted.prepare(200_000, 199_999, Action::Freeze)?);
    assert!(
        restarted
            .get(freeze_key(digest))?
            .ok_or_else(invalid)?
            .holds_original()
    );
    restarted.apply_hold_status(
        digest,
        &freeze.proposal.digest,
        &"2a".repeat(16),
        TimedFreezeStatus::Settled,
    )?;
    assert!(restarted.prepare(200_000, 199_999, Action::Freeze)?);
    assert!(restarted.entries()?.is_empty());
    assert!(!restarted.prepare(120, 100, Action::Freeze)?);
    Ok(())
}
