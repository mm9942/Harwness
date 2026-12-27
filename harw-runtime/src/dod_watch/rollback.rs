//! Explicit offline way back to the previous version of the installed owner.
//!
//! The previous version refuses a checkpoint header with `overrides` or `gaps`.
//! [`rollback_owner`] rewrites the checkpoint without these two fields. The
//! daemon never does this.
//!
//! No finding is lost or repeated by the rewrite. The source position, the open
//! rows, attempts, questions, receipts and the dispatcher bytes stay as they
//! are, together in one atomically replaced file. Attempts in flight behave as
//! after an ordinary restart. Only this is dropped:
//!
//! - the details and totals of recorded gaps. `coverage_gap` and the journal
//!   rows about gaps stay, and `Header::adopt_old_gap` restores an open gap from
//!   them when this version returns;
//! - the memory of earlier model verdicts and the count of normal treatments;
//! - overrides that `human_overrides_total` has not counted yet.
//!
//! The dispatcher's memory of activities bound to a boot is written unchanged,
//! but the previous version ignores it and drops it with its next save. A new
//! occurrence of such an activity can then be asked about or triaged again.
//!
//! The old bytes are not kept. Restoring them after the previous version went on
//! would repeat findings.

use std::io;

use harw_dod_dispatch::DispatchConfig;
use harw_types::ContentDigest;
use serde::Serialize;

use super::source::SourceIdentity;
use super::{
    DodSystemSource, Gaps, Header, MAX_HEADER, MAX_STATE, Namespace, Overrides, STATE, config,
    invalid, owner,
};

/// What one rollback call found or did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RollbackState {
    /// The rewrite is possible. The state was not changed.
    Preview,
    /// The previous version can now read the state.
    Rewritten,
    /// The previous version can already read the state. It was not changed.
    AlreadyReadable,
}

/// Counts of what a rewrite drops, without any identifier from the state.
#[derive(Debug, Serialize)]
pub struct DodRollback {
    pub state: RollbackState,
    /// Digest of the checkpoint this call read. It confirms exactly this rewrite.
    pub digest: ContentDigest,
    pub gaps: u64,
    pub skipped_lines: u64,
    pub remembered_verdicts: usize,
    pub uncounted_overrides: u64,
    pub normal_treatments: u64,
}

/// Preview how the installed state becomes readable by the previous version, or
/// rewrite it when `confirm` is the digest of that preview.
///
/// Both forms take the daemon's lock. Without any state a call may create the
/// empty, unsealed owner directory and its lock, which a later start still
/// treats as uninitialized.
///
/// # Errors
/// `WouldBlock` while the daemon runs, `NotFound` without a state,
/// `PermissionDenied` for another digest, and `InvalidData` for a staged answer
/// or a state that this version would refuse too. An error during a confirmed
/// call can leave the state rewritten; the same call then reports
/// `AlreadyReadable`.
pub fn rollback_owner(confirm: Option<ContentDigest>) -> io::Result<DodRollback> {
    owner::service_account()?;
    let source = DodSystemSource::open()?;
    let (ns, created) = Namespace::claim_installed(source.identity.uid)?;
    // The same bound as the notify-only daemon that loads this state.
    let config = DispatchConfig {
        max_parallel: 1,
        ..config()
    };
    rewrite(&ns, created, &source.identity, config, confirm)
}

fn rewrite(
    ns: &Namespace,
    created: bool,
    source: &SourceIdentity,
    config: DispatchConfig,
    confirm: Option<ContentDigest>,
) -> io::Result<DodRollback> {
    if created {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "DoD owner has no state to rewrite",
        ));
    }
    // It embeds a checkpoint of this format and its effect is undecided. A
    // start of this version settles it.
    if owner::has_prepared_answer(ns)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DoD answer is still staged",
        ));
    }
    let (file, bytes) = ns.read_state()?;
    Namespace::decode(&bytes, source.uid, config)?;
    ns.settle_state(&file)?;
    // Decoding adopts old gaps and requeues jobs, so the projection starts from
    // the stored header and keeps the stored dispatcher bytes.
    let (line, dispatcher) = split(&bytes)?;
    let mut header: Header = serde_json::from_slice(line).map_err(|_| invalid())?;
    if header.source.as_ref() != Some(source) {
        return Err(invalid());
    }
    let digest = ContentDigest::of(&bytes);
    let mut report = DodRollback {
        state: RollbackState::AlreadyReadable,
        digest,
        gaps: header.gaps.recorded(),
        skipped_lines: header.gaps.skipped_lines(),
        remembered_verdicts: header.overrides.judged.len(),
        uncounted_overrides: header.overrides.uncounted,
        normal_treatments: header.overrides.normal_treatments,
    };
    // Before the digest, so that an interrupted confirmed call can be repeated.
    if header.overrides.is_empty() && header.gaps.is_empty() {
        return Ok(report);
    }
    if confirm.is_some_and(|confirmed| confirmed != digest) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "confirmed digest does not match this DoD state",
        ));
    }
    header.overrides = Overrides::default();
    header.gaps = Gaps::default();
    header.validate(source.uid, dispatcher)?;
    let mut projected = serde_json::to_vec(&header).map_err(|_| invalid())?;
    if projected.len() > MAX_HEADER
        || projected
            .len()
            .saturating_add(1)
            .saturating_add(dispatcher.len())
            > MAX_STATE
    {
        return Err(invalid());
    }
    projected.push(b'\n');
    projected.extend_from_slice(dispatcher);
    report.state = if confirm.is_some() {
        ns.save_bytes(STATE, &projected)?;
        RollbackState::Rewritten
    } else {
        RollbackState::Preview
    };
    Ok(report)
}

/// The header line and the dispatcher bytes of a checkpoint.
fn split(bytes: &[u8]) -> io::Result<(&[u8], &[u8])> {
    let end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(invalid)?;
    Ok((&bytes[..end], &bytes[end + 1..]))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Migration, answer_open, tail};
    use super::super::{
        Activity, DodWatch, HOST_OWNER, JournalEvent, Judged, Progress, ROOT, Receipt, initialize,
        wire,
    };
    use super::*;

    use std::fs;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::PathBuf;

    use harw_dod_client::{FindingLine, FindingsCursor};
    use harw_dod_dispatch::Dispatcher;
    use harw_session_store::dod_verdict::{StoredClassification, StoredSeverity};
    use harw_types::FindingId;
    use serde::Deserialize;
    use serde_json::Value;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// The header of the first format. It refuses everything added later.
    #[derive(Debug, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FirstHeader {
        format: u32,
        epoch: String,
        sentinel_uid: u32,
        initialized: bool,
        ingest: Option<FindingsCursor>,
        coverage_gap: bool,
        skipped_unattributed: u64,
        dispatcher_digest: String,
        receipts: Vec<Receipt>,
    }

    /// The header of the previous version, which also wrote empty fields.
    #[derive(Debug, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PreviousHeader {
        format: u32,
        epoch: String,
        sentinel_uid: u32,
        initialized: bool,
        ingest: Option<FindingsCursor>,
        coverage_gap: bool,
        skipped_unattributed: u64,
        dispatcher_digest: String,
        receipts: Vec<Receipt>,
        #[serde(default)]
        journal_head: u64,
        #[serde(default)]
        journal: Vec<wire::DispatchEventRow>,
        #[serde(default)]
        source: Option<SourceIdentity>,
        #[serde(default)]
        progress: Progress,
    }

    /// Read a checkpoint as the previous version and write it as that version.
    fn through_previous(bytes: &[u8]) -> TestResult<Vec<u8>> {
        let (line, dispatcher) = split(bytes)?;
        let header: PreviousHeader = serde_json::from_slice(line)?;
        let mut written = serde_json::to_vec(&header)?;
        written.push(b'\n');
        written.extend_from_slice(dispatcher);
        Ok(written)
    }

    fn root(setup: &Migration) -> PathBuf {
        setup.host.path().join(HOST_OWNER).join(ROOT)
    }

    fn stored(setup: &Migration) -> io::Result<Vec<u8>> {
        fs::read(root(setup).join(STATE))
    }

    fn installed_source(setup: &Migration) -> io::Result<DodSystemSource> {
        setup.source(setup.export.path(), "host-a")
    }

    fn open(setup: &Migration) -> io::Result<DodWatch> {
        let (ns, created) = setup.claim_host()?;
        assert!(!created);
        DodWatch::open_claimed(ns, false, setup.uid, setup.uid)
    }

    /// One call of the operator command against the fixture's installed owner.
    fn run(
        setup: &Migration,
        source: &SourceIdentity,
        confirm: Option<ContentDigest>,
    ) -> io::Result<DodRollback> {
        let (ns, created) = setup.claim_host()?;
        rewrite(&ns, created, source, config(), confirm)
    }

    /// A row with an identity of its own. `byte` is one hex byte.
    fn own_row(setup: &Migration, seq: u64, byte: &str) -> io::Result<FindingLine> {
        let mut row = setup.row(seq)?;
        row.finding_id = FindingId::new();
        row.record_digest = Some(byte.repeat(32));
        row.dedup_key = Some(byte.repeat(16));
        Ok(row)
    }

    /// An installed owner with one receipt, one gap, one open question behind
    /// it, one remembered verdict and one uncounted override.
    fn gapped(setup: &Migration, source: &DodSystemSource) -> TestResult<Vec<FindingLine>> {
        {
            let (ns, created) = setup.claim_host()?;
            assert!(created);
            initialize(&ns, created, None, source, config())?;
        }
        let rows = vec![setup.row(1)?, own_row(setup, 3, "cd")?];
        let owner = open(setup)?;
        owner.ingest(tail(Vec::new()), setup.now)?;
        owner.ingest(tail(vec![rows[0].clone()]), setup.now)?;
        answer_open(&owner, wire::TriageAnswer::AllowCurrent, setup.now)?;
        owner.ingest(tail(rows.clone()), setup.now)?;
        let mut live = owner.live.lock().map_err(|_| invalid())?;
        assert_eq!(live.dispatcher.pending_questions(setup.now).len(), 1);
        live.header.overrides.remember(Judged {
            activity: Activity {
                dedup_key: "ef".repeat(16),
                scope_boot: None,
            },
            classification: StoredClassification::Suspicious,
            severity: StoredSeverity::Medium,
        });
        live.header.overrides.uncounted = 1;
        owner.persist(&mut live)?;
        Ok(rows)
    }

    #[test]
    fn an_empty_state_is_readable_by_the_first_format() -> TestResult {
        let dispatcher = Dispatcher::new(config())?;
        let bytes = Namespace::encode(&Header::fresh(12345), &dispatcher)?;
        let (line, _) = split(&bytes)?;
        let header: FirstHeader = serde_json::from_slice(line)?;
        assert_eq!((header.format, header.sentinel_uid), (1, 12345));
        let fields: Value = serde_json::from_slice(line)?;
        for field in [
            "journal_head",
            "journal",
            "source",
            "progress",
            "overrides",
            "gaps",
        ] {
            assert!(fields.get(field).is_none(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn states_written_by_the_previous_version_stay_readable() -> TestResult {
        let setup = Migration::new()?;
        let source = installed_source(&setup)?;
        let dispatcher = Dispatcher::new(config())?;
        let mut header = Header::fresh(setup.uid);
        let bytes = through_previous(&Namespace::encode(&header, &dispatcher)?)?;
        let fields: Value = serde_json::from_slice(split(&bytes)?.0)?;
        assert_eq!(fields["journal_head"], 0);
        assert_eq!(fields["journal"], serde_json::json!([]));
        assert_eq!(fields.get("source"), Some(&Value::Null));
        assert!(fields["progress"].is_object());
        let (loaded, _) = Namespace::decode(&bytes, setup.uid, config())?;
        assert_eq!(loaded.epoch, header.epoch);
        assert!(loaded.gaps.is_empty() && loaded.progress.is_empty());

        header.initialized = true;
        header.coverage_gap = true;
        header.source = Some(source.identity.clone());
        header.record(
            77,
            JournalEvent {
                detail: Some("cursor-gap"),
                ..JournalEvent::new(wire::DispatchEventKind::SourceGap)
            },
        );
        let bytes = through_previous(&Namespace::encode(&header, &dispatcher)?)?;
        let (loaded, _) = Namespace::decode(&bytes, setup.uid, config())?;
        assert_eq!(loaded.source.as_ref(), Some(&source.identity));
        assert_eq!(loaded.gaps.recorded(), 1);
        assert!(loaded.gaps.open() && loaded.coverage_gap);
        Ok(())
    }

    #[test]
    fn a_confirmed_rewrite_is_readable_by_the_previous_version() -> TestResult {
        let setup = Migration::new()?;
        let source = installed_source(&setup)?;
        gapped(&setup, &source)?;
        let before = stored(&setup)?;
        let (line, dispatcher) = split(&before)?;
        assert!(serde_json::from_slice::<PreviousHeader>(line).is_err());

        let preview = run(&setup, &source.identity, None)?;
        assert_eq!(preview.state, RollbackState::Preview);
        assert_eq!(preview.digest, ContentDigest::of(&before));
        assert_eq!((preview.gaps, preview.skipped_lines), (1, 0));
        assert_eq!(
            (preview.remembered_verdicts, preview.uncounted_overrides),
            (1, 1)
        );
        assert_eq!(preview.normal_treatments, 0);
        assert_eq!(stored(&setup)?, before);

        let other = ContentDigest::of(b"another state");
        let error = run(&setup, &source.identity, Some(other))
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(stored(&setup)?, before);

        let report = run(&setup, &source.identity, Some(preview.digest))?;
        assert_eq!(report.state, RollbackState::Rewritten);
        let after = stored(&setup)?;
        let (new_line, new_dispatcher) = split(&after)?;
        assert_eq!(new_dispatcher, dispatcher);
        let previous: PreviousHeader = serde_json::from_slice(new_line)?;
        assert!(previous.coverage_gap);
        assert_eq!(previous.receipts.len(), 1);
        assert_eq!(previous.source.as_ref(), Some(&source.identity));
        // Everything except the two dropped fields is unchanged.
        let mut expected: Value = serde_json::from_slice(line)?;
        let fields = expected.as_object_mut().ok_or_else(invalid)?;
        assert!(fields.remove("overrides").is_some());
        assert!(fields.remove("gaps").is_some());
        assert_eq!(serde_json::from_slice::<Value>(new_line)?, expected);

        let again = run(&setup, &source.identity, Some(preview.digest))?;
        assert_eq!(again.state, RollbackState::AlreadyReadable);
        assert_eq!(stored(&setup)?, after);
        Ok(())
    }

    #[test]
    fn a_round_trip_through_the_previous_version_repeats_no_finding() -> TestResult {
        let setup = Migration::new()?;
        let source = installed_source(&setup)?;
        let mut rows = gapped(&setup, &source)?;
        let (before, dispatcher) = Namespace::decode(&stored(&setup)?, setup.uid, config())?;
        let questions = dispatcher.pending_questions(setup.now);
        let digest = run(&setup, &source.identity, None)?.digest;
        run(&setup, &source.identity, Some(digest))?;
        let previous = through_previous(&stored(&setup)?)?;
        fs::write(root(&setup).join(STATE), previous)?;

        let owner = open(&setup)?;
        owner.ingest(tail(rows.clone()), setup.now)?;
        {
            let live = owner.live.lock().map_err(|_| invalid())?;
            assert_eq!(live.header.ingest.as_ref().map(|at| at.seq), Some(3));
            assert_eq!(live.dispatcher.pending_questions(setup.now), questions);
            assert_eq!(live.header.journal, before.journal);
            assert_eq!(live.header.gaps.recorded(), 1);
            assert!(live.header.coverage_gap);
        }

        let fourth = own_row(&setup, 4, "12")?;
        let id = fourth.finding_id.clone();
        rows.push(fourth);
        owner.ingest(tail(rows.clone()), setup.now)?;
        let journal = {
            let live = owner.live.lock().map_err(|_| invalid())?;
            assert_eq!(live.header.ingest.as_ref().map(|at| at.seq), Some(4));
            let taken = live
                .header
                .progress
                .pending
                .iter()
                .filter(|row| row.line.finding_id == id)
                .count();
            assert_eq!(taken, 1);
            live.header.journal.clone()
        };
        assert!(journal.len() > before.journal.len());
        owner.ingest(tail(rows), setup.now)?;
        let live = owner.live.lock().map_err(|_| invalid())?;
        assert_eq!(live.header.journal, journal);
        Ok(())
    }

    #[test]
    fn a_missing_staged_or_foreign_state_is_refused_unchanged() -> TestResult {
        let setup = Migration::new()?;
        let source = installed_source(&setup)?;
        let error = run(&setup, &source.identity, None)
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!root(&setup).join(STATE).try_exists()?);

        gapped(&setup, &source)?;
        let before = stored(&setup)?;
        let digest = ContentDigest::of(&before);
        let mut foreign = source.identity.clone();
        foreign.inode = foreign.inode.wrapping_add(1);
        let error = run(&setup, &foreign, Some(digest))
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(stored(&setup)?, before);

        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root(&setup).join(owner::PREPARED))?;
        let error = run(&setup, &source.identity, Some(digest))
            .err()
            .ok_or_else(invalid)?;
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "DoD answer is still staged");
        assert_eq!(stored(&setup)?, before);
        Ok(())
    }
}
