use super::super::tests::{Export, fixture, glued, line, notice, sealed};
use super::super::{DispatcherState, DodWatch, JournalEvent};
use super::*;

use std::fs;
use std::ops::RangeInclusive;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use harw_protocol::dod::{
    DispatchEventKind as Kind, DispatchEventRow, IncidentKind, IncidentOutcome,
};
use harw_types::cancel::{CancelReason, CancelToken};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const JOURNAL: &str = "5e1f0c2a-7b3d-4c9e-8f10-0123456789ab";
const BOOT: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
const NEXT_BOOT: &str = "b7e6d5c4-b3a2-4910-a8f7-e6d5c4b3a291";

/// A report of an activity of its own.
fn distinct(seq: u64) -> io::Result<FindingLine> {
    let mut row = notice(seq)?;
    row.dedup_key = Some(format!("{seq:032x}"));
    Ok(row)
}

fn several(seqs: RangeInclusive<u64>) -> io::Result<Vec<FindingLine>> {
    seqs.map(distinct).collect()
}

fn ids(rows: &[FindingLine]) -> Vec<String> {
    rows.iter().map(|row| row.finding_id.to_string()).collect()
}

fn event(sequence: u64, kind: Kind, finding: &str) -> DispatchEventRow {
    DispatchEventRow {
        sequence,
        at_unix: 77,
        kind,
        finding_id: Some(finding.to_owned()),
        job_id: None,
        related_job_id: None,
        incident_id: None,
        detail: None,
        severity: None,
    }
}

fn grouped(sequence: u64, row: &FindingLine, incident: u64) -> DispatchEventRow {
    DispatchEventRow {
        incident_id: Some(incident),
        ..event(sequence, Kind::Grouped, row.finding_id.as_str())
    }
}

fn record_at(owner: &DodWatch, export: &Export, now: OffsetDateTime) {
    follow(
        &owner.history,
        &owner.ns,
        &export.source,
        owner.committed_journal(),
        now,
    );
}

fn record(owner: &DodWatch, export: &Export) {
    record_at(owner, export, export.now);
}

fn record_with(owner: &DodWatch, export: &Export, rows: &[DispatchEventRow]) {
    let journal = Journal {
        epoch: JOURNAL.to_owned(),
        rows: rows.to_vec(),
    };
    follow(
        &owner.history,
        &owner.ns,
        &export.source,
        Some(journal),
        export.now,
    );
}

/// One page, which must also be acceptable inside a whole snapshot.
fn read_from(
    shared: &Mutex<History>,
    before: Option<wire::HistoryCursor>,
) -> TestResult<wire::HistoryPage> {
    let (page, positions) =
        page(shared, &wire::HistoryRequest { before }, true).ok_or("no page")?;
    assert_eq!(page.rows.len(), positions.len());
    wire::Snapshot {
        history: Some(page.clone()),
        ..wire::Snapshot::no_assignments()
    }
    .validate()?;
    Ok(page)
}

fn read(owner: &DodWatch) -> TestResult<wire::HistoryPage> {
    read_from(&owner.history, None)
}

/// Every entry, page by page down to the oldest.
fn all(owner: &DodWatch) -> TestResult<Vec<wire::IncidentEntry>> {
    let mut page = read(owner)?;
    let total = page.total;
    let mut rows = std::mem::take(&mut page.rows);
    while let Some(next) = page.next_before.take() {
        page = read_from(&owner.history, Some(next))?;
        assert!(!page.cursor_lost);
        rows.append(&mut page.rows);
    }
    assert_eq!(rows.len() as u64, total);
    let unique: BTreeSet<_> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(unique.len(), rows.len());
    Ok(rows)
}

/// What entries say, without the identity of the book they are in.
fn facts(rows: &[wire::IncidentEntry]) -> Vec<wire::IncidentEntry> {
    rows.iter()
        .map(|row| wire::IncidentEntry {
            id: String::new(),
            ..row.clone()
        })
        .collect()
}

fn stored(owner: &DodWatch) -> PathBuf {
    owner.ns.root_path().join(FILE)
}

fn put(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

/// A report that does not come from an export line.
fn report(id: &str, activity: Option<u64>) -> Report {
    Report {
        id: id.to_owned(),
        position: None,
        activity: activity.map(|key| Activity {
            dedup_key: format!("{key:032x}"),
            scope_boot: None,
        }),
        details: Some(Details {
            rule: "listener-new".to_owned(),
            severity: ImpactSeverity::Medium,
            summary: "fixture".to_owned(),
            origin: wire::FindingOrigin {
                facts: Vec::new(),
                first_seen_unix: None,
                occurrences: None,
            },
        }),
        unix: 5,
    }
}

/// A history with one entry per number.
fn filled(entries: u64) -> History {
    let mut history = History::new();
    for key in 1..=entries {
        history
            .book
            .add(report(&format!("finding-{key}"), Some(key)), None);
    }
    history
}

#[test]
fn notify_mode_shows_every_report_down_to_the_oldest() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let mut rows = several(1..=48)?;
    export.write(&sealed(&rows)?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    let first = read(&owner)?;
    assert_eq!((first.rows.len(), first.total), (32, 48));
    assert!(first.next_before.is_some() && first.complete && !first.cursor_lost);
    assert_eq!(first.unreadable_lines, 0);
    assert_eq!(
        first.oldest_unix,
        Some(rows[0].observed_at.unix_timestamp())
    );
    let shown = all(&owner)?;
    assert!(shown.iter().all(|row| {
        row.kind == IncidentKind::Single && row.reports == 1 && row.outcome.is_none()
    }));
    let mut found: Vec<String> = shown.into_iter().flat_map(|row| row.findings).collect();
    found.reverse();
    assert_eq!(found, ids(&rows));

    // Behind the baseline the dispatcher gives a notice for a new report.
    rows.push(distinct(49)?);
    export.write(&sealed(&rows)?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    let shown = all(&owner)?;
    assert_eq!(shown.len(), 49);
    assert_eq!(shown[0].findings, ids(&rows[48..]));
    assert_eq!(shown[0].outcome, Some(IncidentOutcome::Notice));
    assert_eq!(shown[1].outcome, None);
    Ok(())
}

#[test]
fn the_same_activity_is_one_entry_within_one_boot() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let booted = |seq, boot: &str| -> io::Result<FindingLine> {
        let mut row = line(seq, 4)?;
        row.finding_id = FindingId::new();
        row.scope = Some("/job".to_owned());
        row.cgroup_kid = Some(7);
        row.scope_boot = Some(boot.to_owned());
        Ok(row)
    };
    let mut rows = vec![
        notice(1)?,
        notice(2)?,
        booted(3, BOOT)?,
        booted(4, NEXT_BOOT)?,
        booted(5, BOOT)?,
    ];
    rows[0].severity = ImpactSeverity::High;
    rows[0].summary = "the graver report".to_owned();
    export.write(&sealed(&rows)?)?;
    record(&owner, &export);
    let shown = all(&owner)?;
    let kinds: Vec<_> = shown.iter().map(|row| (row.kind, row.reports)).collect();
    assert_eq!(
        kinds,
        [
            (IncidentKind::Repeated, 2),
            (IncidentKind::Single, 1),
            (IncidentKind::Repeated, 2),
        ]
    );
    assert_eq!(
        shown[0].findings,
        [ids(&rows[2..3]), ids(&rows[4..])].concat()
    );
    assert_eq!(shown[2].findings, ids(&rows[..2]));
    assert_eq!(shown[2].severity.as_deref(), Some("high"));
    assert_eq!(shown[2].summary.as_deref(), Some("the graver report"));
    assert!(shown.iter().all(|row| row.origin.is_some()));
    Ok(())
}

#[test]
fn groups_take_known_reports_and_are_never_merged() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let mut rows = several(1..=2)?;
    let mut journal = vec![grouped(1, &rows[0], 4), grouped(2, &rows[1], 4)];
    export.write(&sealed(&rows)?)?;
    record_with(&owner, &export, &journal);
    let shown = all(&owner)?;
    assert_eq!(shown.len(), 1);
    assert_eq!(
        (shown[0].kind, shown[0].incident_id, shown[0].reports),
        (IncidentKind::Group, Some(4), 2)
    );

    rows.extend(several(3..=4)?);
    export.write(&sealed(&rows)?)?;
    record_with(&owner, &export, &journal);
    let shown = all(&owner)?;
    assert_eq!(shown.len(), 3);
    let opened = shown[1].id.clone();
    // Two known entries join later. The one that has the group keeps its id.
    journal.extend([grouped(3, &rows[2], 5), grouped(4, &rows[3], 5)]);
    record_with(&owner, &export, &journal);
    let shown = all(&owner)?;
    assert_eq!(shown.len(), 2);
    assert_eq!((shown[0].incident_id, shown[0].reports), (Some(5), 2));
    assert_eq!(shown[0].findings, ids(&rows[2..]));
    assert_eq!(shown[0].id, opened);

    // A later report of a grouped activity opens an entry of its own.
    let mut repeat = distinct(5)?;
    repeat.dedup_key = rows[2].dedup_key.clone();
    rows.push(repeat);
    export.write(&sealed(&rows)?)?;
    // A finding of one group that another group names stays where it is.
    journal.push(grouped(5, &rows[2], 4));
    record_with(&owner, &export, &journal);
    let kinds: Vec<_> = all(&owner)?
        .iter()
        .map(|row| (row.kind, row.incident_id, row.reports))
        .collect();
    assert_eq!(
        kinds,
        [
            (IncidentKind::Single, None, 1),
            (IncidentKind::Group, Some(5), 2),
            (IncidentKind::Group, Some(4), 2),
        ]
    );
    Ok(())
}

#[test]
fn a_joined_entry_keeps_the_oldest_time_and_the_newest_result() -> TestResult {
    let mut book = Book::new();
    let group = Group {
        epoch: JOURNAL.to_owned(),
        incident: 4,
    };
    let at = |id: &str, key, unix| Report {
        unix,
        ..report(id, Some(key))
    };
    let mut grave = at("a", 1, 50);
    if let Some(details) = &mut grave.details {
        details.severity = ImpactSeverity::Critical;
    }
    book.add(grave, None);
    book.add(at("b", 2, 40), None);
    book.add(at("c", 3, 30), Some(group.clone()));
    book.entries[0].outcome = Some(IncidentOutcome::Dropped);
    book.enter("a", group.clone());
    book.enter("unknown", group.clone());
    assert_eq!(book.entries.len(), 2);
    let joined = book.entries.last().ok_or("entry")?;
    assert_eq!((joined.opened, joined.rank, joined.reports), (3, 3, 2));
    assert_eq!((joined.first_unix, joined.last_unix), (50, 30));
    assert_eq!(joined.findings, ["a", "c"]);
    assert_eq!(joined.outcome, Some(IncidentOutcome::Dropped));
    let severity = joined.details.as_ref().map(|details| details.severity);
    assert_eq!(severity, Some(ImpactSeverity::Critical));
    assert!(joined.activity.is_none() && book.valid());
    Ok(())
}

#[test]
fn only_a_routing_result_sets_the_outcome() {
    use IncidentOutcome as Outcome;
    for (kind, job, detail, expected) in [
        (Kind::Notice, None, "listener-new", Some(Outcome::Notice)),
        (
            Kind::Notice,
            None,
            "normal-treatment-after-benign-verdict.1",
            None,
        ),
        (Kind::Notice, Some(3), "triage-running", None),
        (
            Kind::Notice,
            Some(3),
            "triage-verdict",
            Some(Outcome::Verdict),
        ),
        (
            Kind::Notice,
            Some(3),
            "triage-verdict-recovered",
            Some(Outcome::Verdict),
        ),
        (
            Kind::Notice,
            Some(3),
            "triage-failed",
            Some(Outcome::Failed),
        ),
        (Kind::Dropped, None, "eviction", Some(Outcome::Dropped)),
        (Kind::Starved, None, "breaker", Some(Outcome::Starved)),
        (Kind::QuestionWithdrawn, None, "x", Some(Outcome::Withdrawn)),
        (Kind::AnswerSaved, None, "x", Some(Outcome::Answered)),
        (Kind::Queued, Some(3), "x", None),
        (Kind::QuestionOpened, None, "x", None),
        (Kind::Merged, Some(3), "x", None),
        (Kind::Grouped, None, "x", None),
        (Kind::Unattributed, None, "x", None),
        (Kind::SourceGap, None, "x", None),
    ] {
        let row = DispatchEventRow {
            job_id: job,
            detail: Some(detail.to_owned()),
            ..event(1, kind, BOOT)
        };
        assert_eq!(outcome(&row), expected, "{kind:?} {detail}");
    }
}

#[test]
fn the_first_fill_reads_rotated_files_and_keeps_reports_whose_line_is_gone() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let rows = several(1..=3)?;
    let mut rotated = sealed(&rows[..2])?;
    rotated.extend(glued(90, 91)?);
    put(&export.dir.path().join("findings.jsonl.1"), &rotated)?;
    let mut current = sealed(&rows[2..])?;
    export.write(&current)?;
    let gone = FindingId::new().to_string();
    let journal = [
        event(1, Kind::Queued, &gone),
        event(2, Kind::Dropped, &gone),
        event(3, Kind::Dropped, rows[0].finding_id.as_str()),
    ];
    for _ in 0..3 {
        record_with(&owner, &export, &journal);
        assert_eq!(read(&owner)?.unreadable_lines, 1);
    }
    let shown = all(&owner)?;
    assert_eq!(shown.len(), 4);
    let oldest = &shown[3];
    assert_eq!(oldest.findings, [gone]);
    assert_eq!((oldest.kind, oldest.reports), (IncidentKind::Single, 1));
    assert_eq!((oldest.first_unix, oldest.last_unix), (77, 77));
    assert!(oldest.rule.is_none() && oldest.severity.is_none());
    assert!(oldest.summary.is_none() && oldest.origin.is_none());
    assert_eq!(oldest.outcome, Some(IncidentOutcome::Dropped));
    assert_eq!(shown[2].outcome, Some(IncidentOutcome::Dropped));
    assert_eq!(shown[1].outcome, None);
    assert!(shown[..3].iter().all(|row| row.rule.is_some()));
    drop(owner);

    let owner = fixture(home.path())?;
    record_with(&owner, &export, &journal);
    assert_eq!(read(&owner)?.unreadable_lines, 1);
    current.extend(glued(92, 93)?);
    export.write(&current)?;
    for _ in 0..2 {
        record_with(&owner, &export, &journal);
        assert_eq!(read(&owner)?.unreadable_lines, 2);
    }
    // The next good row does not count the line before it again.
    current.extend(sealed(&several(4..=4)?)?);
    export.write(&current)?;
    for _ in 0..2 {
        record_with(&owner, &export, &journal);
        let page = read(&owner)?;
        assert_eq!((page.total, page.unreadable_lines), (5, 2));
    }
    Ok(())
}

#[test]
fn lines_without_a_position_are_read_once() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let old = |id: &str| -> io::Result<FindingLine> {
        let mut row = line(1, 2)?;
        row.finding_id = FindingId::from_str(id);
        (row.instance, row.seq, row.dedup_key) = (None, None, None);
        Ok(row)
    };
    let mut rows = vec![old("legacy-1")?, old("legacy-1")?, old("legacy-2")?];
    export.write(&sealed(&rows)?)?;
    for _ in 0..2 {
        record(&owner, &export);
        let page = read(&owner)?;
        assert_eq!((page.total, page.unreadable_lines), (2, 0));
        assert_eq!(page.rows[1].reports, 2);
        assert_eq!(page.rows[1].findings, ["legacy-1"]);
    }
    rows.push(old("legacy-3")?);
    rows.push(distinct(1)?);
    export.write(&sealed(&rows)?)?;
    for _ in 0..2 {
        record(&owner, &export);
        let page = read(&owner)?;
        assert_eq!((page.total, page.unreadable_lines), (3, 1));
    }
    Ok(())
}

#[test]
fn a_restart_changes_nothing_and_an_unchanged_poll_writes_nothing() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    export.write(&sealed(&several(1..=40)?)?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    let page = read(&owner)?;
    let entries = all(&owner)?;
    let inode = fs::metadata(stored(&owner))?.ino();
    record(&owner, &export);
    assert_eq!(fs::metadata(stored(&owner))?.ino(), inode);
    drop(owner);

    let owner = fixture(home.path())?;
    assert!(!read(&owner)?.complete);
    record(&owner, &export);
    assert_eq!(fs::metadata(stored(&owner))?.ino(), inode);
    assert_eq!(read(&owner)?, page);
    assert_eq!(all(&owner)?, entries);
    let older = read_from(&owner.history, page.next_before)?;
    assert_eq!(older.rows, entries[32..]);
    Ok(())
}

/// A crash can leave an older history, or none, beside a newer dispatcher state.
fn assert_replayed(
    home: &Path,
    export: &Export,
    copy: &[u8],
    expected: &[wire::IncidentEntry],
) -> TestResult {
    for kept in [Some(copy), None] {
        let owner = fixture(home)?;
        match kept {
            Some(bytes) => put(&stored(&owner), bytes)?,
            None => fs::remove_file(stored(&owner))?,
        }
        for _ in 0..2 {
            record(&owner, export);
            let page = read(&owner)?;
            assert!(page.complete);
            assert_eq!(page.unreadable_lines, 0);
            assert_eq!(facts(&all(&owner)?), expected);
        }
    }
    Ok(())
}

#[test]
fn a_crash_between_both_saves_loses_and_repeats_nothing() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let rows = [
        distinct(1)?,
        notice(2)?,
        distinct(3)?,
        notice(4)?,
        distinct(5)?,
    ];
    export.write(&sealed(&rows[..1])?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    let copy = fs::read(stored(&owner))?;
    export.write(&sealed(&rows)?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    let expected = facts(&all(&owner)?);
    assert_eq!(expected.len(), 4);
    assert_eq!(expected[1].reports, 2);
    assert_eq!(expected[1].outcome, Some(IncidentOutcome::Notice));
    drop(owner);
    assert_replayed(home.path(), &export, &copy, &expected)
}

#[test]
fn a_position_that_left_the_tail_continues_in_the_retained_export() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    export.write(&sealed(&several(1..=4)?)?)?;
    record(&owner, &export);
    let copy = fs::read(stored(&owner))?;

    let current = export.dir.path().join("findings.jsonl");
    fs::rename(&current, export.dir.path().join("findings.jsonl.1"))?;
    let mut rows = several(5..=324)?;
    for row in &mut rows {
        row.summary = "x".repeat(500);
    }
    export.write(&sealed(&rows)?)?;
    let tail = capture(&export.source, export.now).ok_or("capture")?.tail;
    assert!(tail.lines.first().and_then(|row| row.seq) > Some(5));
    record(&owner, &export);
    let expected = facts(&all(&owner)?);
    assert_eq!(expected.len(), 324);
    assert!(expected.iter().all(|row| row.reports == 1));
    drop(owner);
    assert_replayed(home.path(), &export, &copy, &expected)
}

#[test]
fn a_burst_after_an_empty_first_fill_is_read_from_the_retained_export() -> TestResult {
    let mut rows = several(1..=320)?;
    for row in &mut rows {
        row.summary = "x".repeat(500);
    }
    for reopened in [false, true] {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let mut owner = fixture(home.path())?;
        export.write(b"")?;
        // The same journal throughout, so that it never asks for the export.
        record_with(&owner, &export, &[]);
        let page = read(&owner)?;
        assert_eq!((page.total, page.complete), (0, true));
        if reopened {
            drop(owner);
            owner = fixture(home.path())?;
        }

        export.write(&sealed(&rows)?)?;
        let tail = capture(&export.source, export.now).ok_or("capture")?;
        assert!(tail.tail.lines.first().and_then(|row| row.seq) > Some(1));
        record_with(&owner, &export, &[]);
        let shown = all(&owner)?;
        assert_eq!(shown.len(), rows.len());
        assert!(shown.iter().all(|row| row.reports == 1));
        let mut found: Vec<String> = shown.into_iter().flat_map(|row| row.findings).collect();
        found.reverse();
        assert_eq!(found, ids(&rows));
        assert!(read(&owner)?.complete);

        let inode = fs::metadata(stored(&owner))?.ino();
        let due = lock(&owner.history).map(|history| history.needs_export(&tail, None));
        assert_eq!(due, Some(false));
        record_with(&owner, &export, &[]);
        assert_eq!(fs::metadata(stored(&owner))?.ino(), inode);
    }
    Ok(())
}

#[test]
fn a_burst_behind_the_retained_read_waits_for_the_next_round() -> TestResult {
    let mut rows = several(1..=320)?;
    for row in &mut rows {
        row.summary = "x".repeat(500);
    }
    for known in [0, 1] {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let owner = fixture(home.path())?;
        export.write(&sealed(&rows[..known])?)?;
        record_with(&owner, &export, &[]);
        assert_eq!(read(&owner)?.total, known as u64);

        // The capture that follows the retained read no longer reaches back to
        // the last recorded row. It is refused and the export is read again.
        export.write(&sealed(&rows)?)?;
        let current = capture(&export.source, export.now).ok_or("capture")?;
        assert!(current.tail.lines.first().and_then(|row| row.seq) > Some(2));
        {
            let mut history = lock(&owner.history).ok_or("lock")?;
            assert!(!history.continues(&current));
            assert!(history.searched.is_none());
            assert!(history.needs_export(&current, None));
        }
        record_with(&owner, &export, &[]);
        let mut found: Vec<String> = all(&owner)?
            .into_iter()
            .flat_map(|row| row.findings)
            .collect();
        found.reverse();
        assert_eq!(found, ids(&rows));

        let mut history = lock(&owner.history).ok_or("lock")?;
        assert!(history.continues(&current));
        assert!(!history.needs_export(&current, None));
    }
    Ok(())
}

#[test]
fn an_export_without_any_position_is_searched_once() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    record_with(&owner, &export, &[]);
    let mut bytes = glued(90, 91)?;
    export.write(&bytes)?;
    let current = capture(&export.source, export.now).ok_or("capture")?;
    let due = || lock(&owner.history).map(|history| history.needs_export(&current, None));
    assert_eq!(due(), Some(true));
    for _ in 0..2 {
        record_with(&owner, &export, &[]);
        assert_eq!(due(), Some(false));
        assert_eq!(read(&owner)?.unreadable_lines, 1);
    }
    bytes.extend(glued(92, 93)?);
    export.write(&bytes)?;
    for _ in 0..2 {
        record_with(&owner, &export, &[]);
        assert_eq!(read(&owner)?.unreadable_lines, 2);
    }
    Ok(())
}

#[test]
fn a_stopped_dispatcher_still_leaves_a_history() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let rows = several(1..=2)?;
    export.write(&sealed(&rows[..1])?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    // This row never reached the disk.
    owner.live.lock().map_err(|_| "lock")?.header.record(
        100,
        JournalEvent {
            finding: Some(rows[0].finding_id.as_str()),
            detail: Some("uncommitted"),
            ..JournalEvent::new(Kind::Dropped)
        },
    );
    owner.invalidate();
    assert!(owner.committed_journal().is_none());

    export.write(&sealed(&rows)?)?;
    assert!(export.poll(&owner).is_err());
    record(&owner, &export);
    let page = read(&owner)?;
    assert!(page.complete);
    assert_eq!(page.total, 2);
    assert!(page.rows.iter().all(|row| row.outcome.is_none()));
    assert!(matches!(
        owner.follow().state,
        DispatcherState::Stopped { .. }
    ));

    owner.reload()?;
    export.poll(&owner)?;
    record(&owner, &export);
    let page = read(&owner)?;
    assert_eq!(page.total, 2);
    assert_eq!(page.rows[0].outcome, Some(IncidentOutcome::Notice));
    assert_eq!(page.rows[1].outcome, None);
    Ok(())
}

#[test]
fn the_oldest_entries_leave_first() -> TestResult {
    let mut history = filled(MAX_ENTRIES as u64 + 3);
    let book = &mut history.book;
    assert_eq!(book.entries.len(), MAX_ENTRIES);
    assert_eq!(book.entries.first().map(|entry| entry.opened), Some(4));
    assert!(book.valid());

    let whole = book.encode(usize::MAX)?.len();
    let bytes = book.encode(whole / 2)?;
    assert!(bytes.len() <= whole / 2 && book.valid());
    assert!((1..MAX_ENTRIES).contains(&book.entries.len()));
    assert_eq!(book.entries.last().map(|entry| entry.rank), Some(book.head));
    assert!(book.encode(10).is_err());

    // The largest ids an old export line can carry.
    let mut history = filled(MAX_ENTRIES as u64);
    for entry in &mut history.book.entries {
        entry.findings = (0..MAX_KNOWN_FINDINGS)
            .map(|id| format!("{id:0>256}"))
            .collect();
        entry.reports = MAX_KNOWN_FINDINGS as u64;
    }
    assert!(history.book.encode(usize::MAX)?.len() > MAX_BYTES);
    assert!(history.book.encode(MAX_BYTES)?.len() <= MAX_BYTES);
    assert!(history.book.entries.len() > 200 && history.book.valid());
    Ok(())
}

#[test]
fn an_entry_keeps_its_newest_ids_and_a_page_shows_fewer() -> TestResult {
    let mut history = History::new();
    for number in 0..100 {
        let id = format!("finding-{number}");
        history.book.add(report(&id, Some(1)), None);
    }
    assert!(history.book.valid());
    let entry = history.book.entries.first().ok_or("entry")?;
    assert_eq!(entry.findings.len(), MAX_KNOWN_FINDINGS);
    let page = read_from(&Mutex::new(history), None)?;
    let row = page.rows.first().ok_or("row")?;
    assert_eq!((row.kind, row.reports), (IncidentKind::Repeated, 100));
    assert_eq!(row.findings.len(), wire::MAX_ENTRY_FINDINGS);
    assert_eq!(row.findings.last().map(String::as_str), Some("finding-99"));
    Ok(())
}

#[test]
fn a_cursor_that_leads_nowhere_shows_the_newest_page() -> TestResult {
    let shared = Mutex::new(filled(40));
    let newest = read_from(&shared, None)?;
    let next = newest.next_before.clone().ok_or("next")?;
    let epoch = lock(&shared).ok_or("lock")?.book.epoch.clone();
    for lost in [
        "garbage".to_owned(),
        epoch.clone(),
        format!("{epoch}."),
        format!("{epoch}.+20"),
        format!("{epoch}.41"),
        format!("{epoch}.1"),
        format!("{JOURNAL}.20"),
    ] {
        let page = read_from(&shared, Some(wire::HistoryCursor::try_from(lost)?))?;
        assert!(page.cursor_lost);
        assert_eq!(page.rows, newest.rows);
        assert_eq!(page.next_before, newest.next_before);
    }

    // The entry of the cursor is reported again while a client is paging.
    let moved = newest.rows.last().ok_or("row")?.clone();
    lock(&shared)
        .ok_or("lock")?
        .book
        .add(report("finding-9", Some(9)), None);
    let older = read_from(&shared, Some(next.clone()))?;
    assert!(!older.cursor_lost && older.next_before.is_none());
    assert_eq!(older.rows.len(), 8);
    assert!(older.rows.iter().all(|row| row.id != moved.id));
    assert_eq!(read_from(&shared, None)?.rows[0].id, moved.id);

    // Everything older has left since.
    lock(&shared).ok_or("lock")?.book.entries.drain(..20);
    assert!(read_from(&shared, Some(next))?.cursor_lost);
    Ok(())
}

#[test]
fn a_page_drops_origins_before_rows() -> TestResult {
    let mut history = filled(40);
    for entry in &mut history.book.entries {
        let details = entry.details.as_mut().ok_or("details")?;
        details.origin.facts = vec![
            wire::OriginFact {
                kind: wire::OriginKind::Unknown,
                value: Some("x".repeat(250)),
                certainty: wire::OriginCertainty::Observed,
                reason: None,
            };
            wire::MAX_ORIGIN_FACTS
        ];
    }
    let shared = Mutex::new(history);
    let whole = read_from(&shared, None)?;
    assert!(encoded(&whole) <= MAX_PAGE);
    assert_eq!(whole.rows.len(), wire::MAX_HISTORY_ROWS);
    assert!(whole.rows[0].origin.is_some() && whole.rows[31].origin.is_none());

    let (mut page, positions) =
        page(&shared, &wire::HistoryRequest::default(), false).ok_or("no page")?;
    assert!(page.rows.iter().all(|row| row.origin.is_none()));
    let room = encoded(&page) / 2;
    shorten(&mut page, &positions, room);
    assert!(encoded(&page) <= room);
    let shown = page.rows.len();
    assert!((1..wire::MAX_HISTORY_ROWS).contains(&shown));
    assert_eq!(page.next_before, positions.get(shown - 1).cloned());
    let next = read_from(&shared, page.next_before.clone())?;
    assert_eq!(next.rows[0].id, whole.rows[shown].id);
    shorten(&mut page, &positions, 0);
    assert_eq!(page.rows.len(), 1);
    Ok(())
}

#[test]
fn a_history_that_cannot_be_written_never_stops_the_dispatcher() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let path = stored(&owner);
    let mut rows = several(1..=1)?;
    fs::create_dir(&path)?;
    for seq in 2..=3 {
        export.write(&sealed(&rows)?)?;
        export.poll(&owner)?;
        record(&owner, &export);
        assert_eq!(owner.follow().state, DispatcherState::Following);
        let page = read(&owner)?;
        assert_eq!((page.total, page.complete), (rows.len() as u64, false));
        assert!(path.is_dir());
        rows.push(distinct(seq)?);
    }
    fs::remove_dir(&path)?;
    export.write(&sealed(&rows)?)?;
    record(&owner, &export);
    let page = read(&owner)?;
    assert_eq!((page.total, page.complete), (3, true));

    // The same after the file was opened.
    fs::remove_file(&path)?;
    fs::create_dir(&path)?;
    rows.push(distinct(4)?);
    export.write(&sealed(&rows)?)?;
    export.poll(&owner)?;
    record(&owner, &export);
    assert_eq!(owner.follow().state, DispatcherState::Following);
    assert!(!read(&owner)?.complete);
    fs::remove_dir(&path)?;
    record(&owner, &export);
    assert!(path.is_file());
    let page = read(&owner)?;
    assert_eq!((page.total, page.complete), (4, true));
    Ok(())
}

#[test]
fn a_damaged_file_is_set_aside_once_and_filled_again() -> TestResult {
    let export = Export::new()?;
    export.write(&sealed(&several(1..=2)?)?)?;
    for case in 0..3 {
        let home = tempfile::tempdir()?;
        let owner = fixture(home.path())?;
        record(&owner, &export);
        let before = all(&owner)?;
        let path = stored(&owner);
        let aside = owner.ns.root_path().join(DAMAGED);
        let good = fs::read(&path)?;
        let broken = match case {
            0 => good[..good.len() / 2].to_vec(),
            1 => {
                // Well formed, but no snapshot could carry this entry.
                let mut book: serde_json::Value = serde_json::from_slice(&good)?;
                book["entries"][0]["first_unix"] = 0.into();
                serde_json::to_vec(&book)?
            }
            _ => vec![b' '; MAX_BYTES + 1],
        };
        put(&path, &broken)?;
        drop(owner);

        let owner = fixture(home.path())?;
        record(&owner, &export);
        assert!(fs::read(&aside)? == broken, "case {case}");
        let again = all(&owner)?;
        assert!(read(&owner)?.complete);
        assert_eq!(facts(&again), facts(&before));
        assert!(again.iter().zip(&before).all(|(new, old)| new.id != old.id));
        drop(owner);

        // The aside name is taken now, so both files stay as they are.
        put(&path, b"{")?;
        let owner = fixture(home.path())?;
        for _ in 0..2 {
            record(&owner, &export);
            assert_eq!(fs::read(&path)?, b"{");
            assert!(fs::read(&aside)? == broken, "case {case}");
            let page = read(&owner)?;
            assert_eq!((page.total, page.complete), (2, false));
        }
    }
    Ok(())
}

#[test]
fn a_clock_set_back_keeps_the_order_of_recording() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let mut rows = several(1..=2)?;
    export.write(&sealed(&rows)?)?;
    record(&owner, &export);

    // Both rows now lie in the future and are not accepted any more.
    let day = time::Duration::days(1);
    let back = rows[0].observed_at.checked_sub(day).ok_or("time")?;
    record_at(&owner, &export, back);
    let inode = fs::metadata(stored(&owner))?.ino();
    let current = capture(&export.source, back).ok_or("capture")?;
    let journal = owner.committed_journal();
    {
        let history = lock(&owner.history).ok_or("lock")?;
        assert!(history.searched.is_some());
        assert!(!history.needs_export(&current, journal.as_ref()));
    }
    record_at(&owner, &export, back);
    assert_eq!(fs::metadata(stored(&owner))?.ino(), inode);
    assert_eq!(read(&owner)?.total, 2);

    let mut early = distinct(3)?;
    early.observed_at = OffsetDateTime::UNIX_EPOCH.checked_sub(day).ok_or("time")?;
    rows.push(early);
    export.write(&sealed(&rows)?)?;
    record_at(&owner, &export, back);
    for _ in 0..2 {
        let shown = all(&owner)?;
        let mut order: Vec<String> = shown.iter().flat_map(|row| row.findings.clone()).collect();
        order.reverse();
        assert_eq!(order, ids(&rows));
        assert_eq!((shown[0].first_unix, shown[0].last_unix), (1, 1));
        assert!(shown.iter().all(|row| row.reports == 1));
        // The clock is right again. Nothing is recorded a second time.
        record(&owner, &export);
    }
    Ok(())
}

#[test]
fn a_refused_or_unstable_export_does_not_advance_the_history() -> TestResult {
    let home = tempfile::tempdir()?;
    let export = Export::new()?;
    let owner = fixture(home.path())?;
    let rows = several(1..=2)?;
    export.write(&sealed(&rows[..1])?)?;
    record(&owner, &export);
    let page = read(&owner)?;

    let mut foreign = rows.clone();
    foreign[1].host = harw_types::HostId::try_from_str("host-b")?;
    export.write(&sealed(&foreign)?)?;
    assert!(export.source.tail(export.now).is_err());
    record(&owner, &export);
    assert_eq!(read(&owner)?, page);
    drop(owner);
    let owner = fixture(home.path())?;
    record(&owner, &export);
    assert_eq!(read(&owner)?, page);

    // A missing generation below an existing one is a rotation in progress.
    let moving = export.dir.path().join("findings.jsonl.2");
    export.write(&sealed(&rows)?)?;
    put(&moving, b"")?;
    let unstable = export.source.tail(export.now)?.ok_or("capture")?;
    assert!(unstable.unstable);
    record(&owner, &export);
    assert_eq!(read(&owner)?, page);
    fs::rename(&moving, export.dir.path().join("findings.jsonl.1"))?;
    record(&owner, &export);
    assert_eq!(read(&owner)?.total, 2);
    Ok(())
}

#[tokio::test]
async fn the_worker_records_also_while_the_dispatcher_cannot_start() -> TestResult {
    for stopped in [false, true] {
        let home = tempfile::tempdir()?;
        let export = Export::new()?;
        let mut row = distinct(1)?;
        row.observed_at = OffsetDateTime::now_utc();
        export.write(&sealed(&[row])?)?;
        let mut owner = fixture(home.path())?;
        owner.record_history();
        assert!(!read(&owner)?.complete && !stored(&owner).try_exists()?);
        owner.source = Some(DodSystemSource::open_verified(
            export.dir.path(),
            export.dir.path().metadata()?.uid(),
            export.source.export_host().clone(),
        )?);
        // The fixture state names no source, so a stopped owner cannot reload.
        if stopped {
            owner.invalidate();
        }
        let owner = Arc::new(owner);
        let cancel = CancelToken::new();
        let worker = tokio::spawn(Arc::clone(&owner).run(cancel.clone()));
        let recorded = || {
            owner
                .history_page(&wire::HistoryRequest::default(), false)
                .is_some_and(|(page, _)| page.complete && page.total == 1)
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !recorded() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        cancel.cancel(CancelReason::Shutdown);
        worker.await?;
        assert_eq!(owner.needs_recovery(), stopped);
    }
    Ok(())
}
