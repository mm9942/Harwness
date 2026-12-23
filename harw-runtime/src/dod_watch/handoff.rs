//! Explicit offline adoption of a legacy home owner's checkpoint by the
//! installed unprivileged owner.
//!
//! The root operator tool `scripts/provision-owner-profile.py` holds the legacy
//! lock and pipes the exact checkpoint bytes to this process, which already
//! runs as the daemon account. This process never opens the legacy home and
//! never writes to it. The daemon never starts a handoff.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_dod_dispatch::DispatchConfig;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, mkdir_at,
    open_beneath, open_dir_at, write_atomic_at_with_outcome,
};
use harw_types::ContentDigest;
use rustix::fs::{AtFlags, RenameFlags, renameat_with, unlinkat};
use serde::Serialize;
use time::OffsetDateTime;

use super::source::SourceIdentity;
use super::{
    DodSystemSource, Header, MAX_STATE, Namespace, STATE, adopt, config, invalid, owner, private,
};

/// Marks a legacy namespace whose state the installed owner has taken over.
/// Written by scripts/provision-owner-profile.py after a confirmed handoff.
pub(super) const HANDED_OVER: &str = "handed-over.v1";
const STAGING: &str = "handoff-v1";
const FORMAT: &str = "harw.dod.handoff/v1";

/// What one handoff call found or did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HandoffState {
    /// The handoff is possible. No state was written.
    Preview,
    /// The installed owner now has the adopted state.
    Published,
    /// An earlier handoff of the same owner already published its state.
    AlreadyPublished,
}

/// Counts of the legacy checkpoint, without any identifier from it.
#[derive(Debug, Serialize)]
pub struct DodHandoff {
    pub state: HandoffState,
    /// The value that confirms exactly this handoff.
    pub digest: ContentDigest,
    pub receipts: usize,
    pub journal_rows: usize,
    pub open_questions: usize,
    /// Attempts in flight. They are closed as failed and never run again.
    pub unresolved_attempts: usize,
    /// A gap the source already recorded. The handoff always records one.
    pub source_coverage_gap: bool,
}

/// Everything a confirmation binds. Nothing in it may depend on the time.
#[derive(Serialize)]
struct Subject<'a> {
    format: &'static str,
    state: ContentDigest,
    source: &'a SourceIdentity,
    owner_uid: u32,
}

/// Preview the handoff of the legacy checkpoint in `input`, or publish it when
/// `confirm` is the digest of that preview.
///
/// Both forms take the daemon's lock. A preview may create the empty, unsealed
/// owner directory and its lock, which a later start still treats as
/// uninitialized.
///
/// # Errors
/// `WouldBlock` while the daemon runs, `PermissionDenied` for another digest,
/// and `AlreadyExists` when the installed owner has its own state or no longer
/// proves that it covers this checkpoint. An error during a confirmed call can
/// leave the state published; the same call then reports `AlreadyPublished`.
pub fn handoff_owner(input: impl Read, confirm: Option<ContentDigest>) -> io::Result<DodHandoff> {
    owner::service_account()?;
    let source = DodSystemSource::open()?;
    let mut bytes = Vec::new();
    input.take(MAX_STATE as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE {
        return Err(invalid());
    }
    let (ns, created) = Namespace::claim_installed(source.identity.uid)?;
    // The same bound as the notify-only daemon that loads this state.
    let config = DispatchConfig {
        max_parallel: 1,
        ..config()
    };
    transfer(&ns, created, &bytes, &source, config, confirm)
}

fn transfer(
    ns: &Namespace,
    created: bool,
    bytes: &[u8],
    source: &DodSystemSource,
    config: DispatchConfig,
    confirm: Option<ContentDigest>,
) -> io::Result<DodHandoff> {
    let uid = source.identity.uid;
    let (header, dispatcher) = Namespace::decode(bytes, uid, config)?;
    let digest = ContentDigest::of(&serde_json::to_vec(&Subject {
        format: FORMAT,
        state: ContentDigest::of(bytes),
        source: &source.identity,
        owner_uid: ns.dod.metadata()?.uid(),
    })?);
    if confirm.is_some_and(|confirmed| confirmed != digest) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "confirmed digest does not match this DoD handoff",
        ));
    }
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut report = DodHandoff {
        state: HandoffState::Preview,
        digest,
        receipts: header.receipts.len(),
        journal_rows: header.journal.len(),
        open_questions: dispatcher.pending_questions(now).len(),
        unresolved_attempts: header.progress.attempts.len(),
        source_coverage_gap: header.coverage_gap,
    };
    if !created {
        let (installed, _) = ns.load(uid, config)?;
        // The epoch is random, so an equal one proves an earlier publication of
        // this owner whose mark in the source was not written. The unmarked
        // source may have gone on since, so its history must be covered too.
        if installed.epoch != header.epoch
            || installed.source.as_ref() != Some(&source.identity)
            || !covers(&installed, &header)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "installed DoD owner already has its own state",
            ));
        }
        if confirm.is_some() {
            ns.seal_initial_checkpoint()?;
        }
        report.state = HandoffState::AlreadyPublished;
        return Ok(report);
    }
    if owner::has_prepared_answer(ns)? {
        return Err(invalid());
    }
    // A preview runs these too, so it reports every refusal.
    let (header, dispatcher) = adopt(header, dispatcher, source, config)?;
    let checkpoint = Namespace::encode(&header, &dispatcher)?;
    if confirm.is_some() {
        publish(ns, &checkpoint, uid, config)?;
        report.state = HandoffState::Published;
    }
    Ok(report)
}

/// Whether the installed journal still proves that it took over all of the
/// legacy one.
///
/// Both owners number their rows onward from the handoff. A legacy row written
/// after it therefore differs from the installed row of the same number, and
/// every answer writes a row. Once the installed owner no longer retains the
/// last legacy row, nothing is proven.
fn covers(installed: &Header, legacy: &Header) -> bool {
    let Some(head) = legacy.journal.last() else {
        return true;
    };
    let Some(oldest) = installed.journal.first() else {
        return false;
    };
    oldest.sequence <= head.sequence
        && legacy
            .journal
            .iter()
            .filter(|row| row.sequence >= oldest.sequence)
            .all(|row| installed.journal.contains(row))
}

/// Stage and verify the checkpoint, then move it into place without replacing.
///
/// An error after the rename leaves the outcome to a second run, which finds
/// the state already published.
fn publish(ns: &Namespace, checkpoint: &[u8], uid: u32, config: DispatchConfig) -> io::Result<()> {
    ns.confirm()?;
    // A directory left by an interrupted run is reused.
    if mkdir_at(ns.dod.as_fd(), Path::new(STAGING), 0o700)? {
        ns.dod.sync_all()?;
    }
    let staging = open_dir_at(ns.dod.as_fd(), Path::new(STAGING))?;
    private(&staging)?;
    match write_atomic_at_with_outcome(
        staging.as_fd(),
        OsStr::new(STATE),
        checkpoint,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => {}
        AtomicWriteOutcome::DurabilityUncertain(error) => return Err(error),
    }
    let file = open_beneath(staging.as_fd(), Path::new(STATE), OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(invalid());
    }
    let staged = owner::bounded_read(&file, MAX_STATE)?;
    if staged != checkpoint {
        return Err(invalid());
    }
    Namespace::decode(&staged, uid, config)?;

    ns.confirm()?;
    renameat_with(&staging, STATE, &ns.root, STATE, RenameFlags::NOREPLACE)?;
    ns.root.sync_all()?;
    staging.sync_all()?;
    ns.confirm()?;
    ns.seal_initial_checkpoint()?;
    // The state is published; an empty staging directory left behind is harmless.
    let _ = unlinkat(&ns.dod, STAGING, AtFlags::REMOVEDIR);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ACTOR, Migration, answer_open, tail};
    use super::super::{HOST_OWNER, JournalEvent, LOCK, ROOT, initialize, wire};
    use super::*;

    use std::fs;
    use std::path::PathBuf;

    use harw_types::FindingId;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn service(setup: &Migration) -> PathBuf {
        setup.host.path().join(HOST_OWNER)
    }

    fn installed(setup: &Migration) -> PathBuf {
        service(setup).join(ROOT).join(STATE)
    }

    fn export(setup: &Migration) -> io::Result<DodSystemSource> {
        setup.source(setup.export.path(), "host-a")
    }

    /// One call of the operator command against the fixture's installed owner.
    fn run(
        setup: &Migration,
        source: &DodSystemSource,
        bytes: &[u8],
        confirm: Option<ContentDigest>,
    ) -> io::Result<DodHandoff> {
        let (ns, created) = setup.claim_host()?;
        transfer(&ns, created, bytes, source, config(), confirm)
    }

    /// A legacy owner with one receipt and one open question. Returns its bytes.
    fn legacy_history(setup: &Migration) -> TestResult<Vec<u8>> {
        let first = setup.row(1)?;
        let mut second = setup.row(2)?;
        second.finding_id = FindingId::new();
        second.record_digest = Some("cd".repeat(32));
        second.dedup_key = Some("cd".repeat(16));
        let owner = setup.legacy()?;
        owner.ingest(tail(Vec::new()), setup.now)?;
        owner.ingest(tail(vec![first.clone()]), setup.now)?;
        answer_open(&owner, wire::TriageAnswer::AllowCurrent, setup.now)?;
        let rows = vec![first, second];
        owner.ingest(tail(rows.clone()), setup.now)?;
        drop(owner);
        Migration::write_export(setup.export.path(), &rows)?;
        Ok(fs::read(setup.legacy_state())?)
    }

    fn assert_refused(setup: &Migration, source: &DodSystemSource, reason: &str) -> io::Result<()> {
        let bytes = fs::read(setup.legacy_state())?;
        let error = run(setup, source, &bytes, None).err().ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), reason);
        assert!(!installed(setup).try_exists()?);
        Ok(())
    }

    #[test]
    fn a_preview_writes_no_state_and_names_a_stable_digest() -> TestResult {
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        let first = run(&setup, &source, &bytes, None)?;
        assert_eq!(first.state, HandoffState::Preview);
        assert_eq!((first.receipts, first.open_questions), (1, 1));
        assert!(first.journal_rows > 0);
        assert_eq!(first.unresolved_attempts, 0);
        assert!(!first.source_coverage_gap);
        assert!(!installed(&setup).try_exists()?);
        assert!(!service(&setup).join(STAGING).try_exists()?);
        assert_eq!(run(&setup, &source, &bytes, None)?.digest, first.digest);
        Ok(())
    }

    #[test]
    fn a_confirmed_handoff_publishes_history_and_leaves_the_source_unchanged() -> TestResult {
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        let digest = run(&setup, &source, &bytes, None)?.digest;
        let report = run(&setup, &source, &bytes, Some(digest))?;
        assert_eq!(report.state, HandoffState::Published);
        assert_eq!(report.digest, digest);
        assert!(!service(&setup).join(STAGING).try_exists()?);
        assert_eq!(fs::read(setup.legacy_state())?, bytes);

        let (before, questions) = Namespace::decode(&bytes, setup.uid, config())?;
        let (ns, created) = setup.claim_host()?;
        assert!(!created);
        assert!(ns.sealed()?);
        let (header, dispatcher) = ns.load(setup.uid, config())?;
        assert_eq!(header.epoch, before.epoch);
        assert_eq!(header.source.as_ref(), Some(&source.identity));
        assert_eq!(header.receipts.len(), 1);
        assert_eq!(header.receipts[0].actor, ACTOR);
        assert_eq!(header.receipts[0].result, before.receipts[0].result);
        assert!(header.journal.starts_with(&before.journal));
        assert_eq!(header.journal.len(), before.journal.len() + 1);
        assert!(header.coverage_gap);
        assert_eq!(
            dispatcher.pending_questions(setup.now),
            questions.pending_questions(setup.now)
        );
        Ok(())
    }

    #[test]
    fn another_digest_publishes_nothing() -> TestResult {
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        // The digest of the bytes alone does not bind the installed source.
        let other = ContentDigest::of(&bytes);
        let error = run(&setup, &source, &bytes, Some(other))
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!installed(&setup).try_exists()?);
        assert!(!service(&setup).join(STAGING).try_exists()?);
        Ok(())
    }

    #[test]
    fn an_installed_owner_with_its_own_epoch_is_never_replaced() -> TestResult {
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        let digest = run(&setup, &source, &bytes, None)?.digest;
        {
            let (ns, created) = setup.claim_host()?;
            initialize(&ns, created, None, &source, config())?;
            ns.seal_initial_checkpoint()?;
        }
        let own = fs::read(installed(&setup))?;
        for confirm in [None, Some(digest)] {
            let error = run(&setup, &source, &bytes, confirm)
                .err()
                .ok_or_else(invalid)?;
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(installed(&setup))?, own);
        }
        Ok(())
    }

    #[test]
    fn a_second_confirmation_reports_the_published_state() -> TestResult {
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        let digest = run(&setup, &source, &bytes, None)?.digest;
        run(&setup, &source, &bytes, Some(digest))?;
        let published = fs::read(installed(&setup))?;
        // The first run stopped between its rename and the seal.
        fs::OpenOptions::new()
            .write(true)
            .open(service(&setup).join(ROOT).join(LOCK))?
            .set_len(0)?;
        for (confirm, sealed) in [(None, false), (Some(digest), true), (Some(digest), true)] {
            let report = run(&setup, &source, &bytes, confirm)?;
            assert_eq!(report.state, HandoffState::AlreadyPublished);
            assert_eq!(report.digest, digest);
            assert_eq!(fs::read(installed(&setup))?, published);
            assert_eq!(setup.claim_host()?.0.sealed()?, sealed);
        }
        Ok(())
    }

    /// Let the installed owner write `rows` journal rows of its own.
    fn advance(setup: &Migration, rows: usize) -> io::Result<()> {
        let (ns, _) = setup.claim_host()?;
        let (mut header, dispatcher) = ns.load(setup.uid, config())?;
        for _ in 0..rows {
            header.record(
                setup.now,
                JournalEvent::new(wire::DispatchEventKind::Unattributed),
            );
        }
        ns.save(&header, &dispatcher)
    }

    #[test]
    fn a_source_that_went_on_after_the_publication_is_not_covered() -> TestResult {
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        let digest = run(&setup, &source, &bytes, None)?.digest;
        run(&setup, &source, &bytes, Some(digest))?;
        // The installed owner may go on, also past the later legacy rows.
        advance(&setup, 8)?;
        let report = run(&setup, &source, &bytes, Some(digest))?;
        assert_eq!(report.state, HandoffState::AlreadyPublished);

        let owner = setup.legacy()?;
        let capture = source.tail(OffsetDateTime::now_utc())?.unwrap_or_default();
        owner.ingest(capture.tail, setup.now)?;
        answer_open(&owner, wire::TriageAnswer::AllowCurrent, setup.now)?;
        drop(owner);
        let later = fs::read(setup.legacy_state())?;
        let own = fs::read(installed(&setup))?;
        let error = run(&setup, &source, &later, None)
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(installed(&setup))?, own);

        // Without a common row even the published checkpoint is not proven.
        advance(&setup, wire::MAX_DISPATCH_HISTORY)?;
        let error = run(&setup, &source, &bytes, Some(digest))
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        Ok(())
    }

    #[test]
    fn a_preview_refuses_a_source_that_cannot_be_bound() -> TestResult {
        let setup = Migration::new()?;
        setup.legacy_question()?;
        let source = export(&setup)?;
        Migration::write_export(setup.export.path(), &[setup.row(2)?])?;
        assert_refused(
            &setup,
            &source,
            "legacy DoD cursor cannot be bound to this installation",
        )?;
        let mut changed = setup.row(1)?;
        changed.record_digest = Some("cd".repeat(32));
        Migration::write_export(setup.export.path(), &[changed])?;
        assert_refused(
            &setup,
            &source,
            "legacy DoD questions cannot be bound to this installation",
        )?;

        Migration::write_export(setup.export.path(), &[setup.row(1)?])?;
        {
            let owner = setup.legacy()?;
            let mut live = owner.live.lock().map_err(|_| invalid())?;
            live.header.source = Some(source.identity.clone());
            owner.persist(&mut live)?;
        }
        assert_refused(
            &setup,
            &setup.source(setup.export.path(), "host-b")?,
            "legacy DoD source belongs to another installation",
        )?;
        Ok(())
    }

    #[test]
    fn a_staging_directory_from_an_interrupted_run_is_reused() -> TestResult {
        use std::os::unix::fs::DirBuilderExt as _;
        let setup = Migration::new()?;
        let bytes = legacy_history(&setup)?;
        let source = export(&setup)?;
        let digest = run(&setup, &source, &bytes, None)?.digest;
        let staging = service(&setup).join(STAGING);
        fs::DirBuilder::new().mode(0o700).create(&staging)?;
        fs::write(staging.join(STATE), b"interrupted")?;
        let report = run(&setup, &source, &bytes, Some(digest))?;
        assert_eq!(report.state, HandoffState::Published);
        assert!(!staging.try_exists()?);
        let (ns, _) = setup.claim_host()?;
        ns.load(setup.uid, config())?;
        Ok(())
    }
}
