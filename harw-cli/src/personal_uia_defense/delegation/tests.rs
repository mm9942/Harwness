use std::os::unix::fs::PermissionsExt as _;

use harw_protocol::dod::{ApplicationBinding, ApplicationObservation};
use tempfile::TempDir;

use super::*;
use crate::personal_uia_defense::{
    State,
    containment::tests::record,
    state::{fixture, unlimited},
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const FINDING: &str = "919e0f2a-e61c-4330-b937-2ff06d707dce";
const SENTINEL: &str = "0b4dac99-8300-42da-bb65-c44740a638d4";
const HOST: u64 = 3;

fn key(name: &str) -> ContentDigest {
    ContentDigest::of(name.as_bytes())
}

fn remote() -> TestResult<(TempDir, File)> {
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = open_private(root.path())?;
    Ok((root, directory))
}

/// The assignment as another process would read it now.
fn locked(directory: &File) -> TestResult<Locked<'_>> {
    let principal = fixture::principal("assistant-a", "exec")?;
    let name = principal.slot()?;
    let current = state::read(directory, &name)?;
    let rule = principal.rule.clone();
    Ok(Locked::at(directory, principal, current, name, rule))
}

fn store(directory: &File, change: impl FnOnce(&State) -> Result<State>) -> TestResult {
    let locked = locked(directory)?;
    let next = change(&locked.current)?;
    Ok(locked.store(&next)?)
}

fn grant(directory: &File, duties: &[Duty]) -> TestResult {
    let principal = fixture::principal("assistant-a", "exec")?;
    store(directory, |state| {
        state.granted(&principal, duties, unlimited(), now())
    })
}

/// A stored assignment with limits and exactly these duties.
fn assigned(duties: &[Duty]) -> TestResult<(TempDir, File)> {
    assigned_from(&[], duties)
}

/// The same, only for findings of these sensors.
fn assigned_from(sensors: &[&str], duties: &[Duty]) -> TestResult<(TempDir, File)> {
    let (root, directory) = remote()?;
    let principal = fixture::principal("assistant-a", "exec")?;
    let mut terms = fixture::terms(&["exec"], &[])?;
    terms.scope.sources = sensors.iter().map(|row| (*row).to_owned()).collect();
    fixture::put(&directory, &principal, Some(terms), unlimited())?;
    grant(&directory, duties)?;
    Ok((root, directory))
}

fn delegation(a: &Assignment) -> TestResult<DiagnosticDelegation> {
    Ok(DiagnosticDelegation {
        target: CheckTarget {
            permission: fixture::revision(5)?,
            sources: vec![1, 3],
        },
        operations: vec![CheckOperation::Session, CheckOperation::Status],
        max_queries: 12,
        max_secs: 45,
        budget: 4,
        capture: false,
        escalate: true,
        since_unix: 1,
        expires_unix: unlimited(),
        assignment: a.revision,
        under: a.grant.as_ref().ok_or("grant")?.revision,
    })
}

fn change(directory: &File, change: impl FnOnce(&mut Ledger)) -> TestResult {
    let locked = locked(directory)?;
    let before = Ledger::read(&locked)?;
    let mut next = before.clone();
    change(&mut next);
    Ok(Held::take(&locked, &before)?.save(&locked, next, || true)?)
}

/// Stores the permission as if the owner had confirmed it long ago.
fn permit(directory: &File, adjust: impl FnOnce(&mut DiagnosticDelegation)) -> TestResult {
    let locked = locked(directory)?;
    let mut wanted = delegation(locked.current.current(&locked.principal)?)?;
    adjust(&mut wanted);
    change(directory, |ledger| ledger.delegation = Some(wanted))
}

fn read(directory: &File) -> TestResult<Ledger> {
    Ok(Ledger::read(&locked(directory)?)?)
}

/// The finding which `record()` holds.
fn finding() -> FindingRow {
    FindingRow {
        id: FINDING.into(),
        rule: "exec".into(),
        severity: "high".into(),
        observed_unix: 50,
        summary: String::new(),
        instance: Some(SENTINEL.into()),
        sequence: Some(7),
        scope_obfuscated: false,
        basis: None,
        sensor: None,
        record_digest: Some(key("record").to_string()),
        containment: None,
        attribution: None,
        origin: None,
    }
}

fn page(findings: Vec<FindingRow>) -> Snapshot {
    let mut page = Snapshot::no_assignments();
    page.findings = findings;
    page
}

/// The page which shows every finding that `record` holds.
fn page_of(record: &IncidentRecord) -> Snapshot {
    page(
        record
            .occurrences
            .iter()
            .map(|occurrence| FindingRow {
                severity: occurrence.severity.to_string(),
                observed_unix: occurrence.observed_unix,
                sequence: Some(occurrence.position.sequence),
                record_digest: Some(occurrence.record_digest.to_string()),
                ..finding()
            })
            .collect(),
    )
}

/// One pass over `page`, without the limit on the pace. Also how often a
/// finding was verified, and whether a run was charged.
fn pass(
    root: &TempDir,
    directory: &File,
    page: &Snapshot,
    record: &IncidentRecord,
) -> TestResult<(Option<Order>, u32, bool)> {
    let mut locked = locked(directory)?;
    let usage = format!("dod-usage-{}.json", locked.principal.id()?);
    let usage = root.path().join(usage);
    if usage.exists() {
        std::fs::remove_file(&usage)?;
    }
    let mut asked = 0;
    let order = reserve(&mut locked, page, &mut |_, _| {
        asked += 1;
        Ok(Some(record.clone()))
    })?;
    Ok((order, asked, usage.exists()))
}

/// A pass over all findings of `record`.
fn next(root: &TempDir, directory: &File, record: &IncidentRecord) -> TestResult<Option<Order>> {
    Ok(pass(root, directory, &page_of(record), record)?.0)
}

/// The incident after this many findings, one second apart.
fn revised(findings: u64) -> TestResult<IncidentRecord> {
    let mut record = record()?;
    for later in 1..findings {
        let mut occurrence = record.occurrences[0].clone();
        occurrence.record_digest = key(&format!("record-{later}"));
        occurrence.position.sequence += later;
        occurrence.observed_unix += i64::try_from(later)?;
        record.occurrences.push(occurrence);
    }
    record.facts.finding = findings;
    Ok(record)
}

fn checked(result: Value) -> std::result::Result<Checked, Refused> {
    Ok(Checked {
        partial: false,
        observed_unix: now(),
        result,
    })
}

fn row(
    sequence: u64,
    event: Event,
    activity: Activity,
    record: Option<ContentDigest>,
) -> ApplicationObservation {
    ApplicationObservation {
        sequence,
        observed_unix: 60,
        event,
        binding: Some(ApplicationBinding {
            peer: key("peer"),
            activity,
            record,
        }),
    }
}

fn terminal(name: &str, generation: u64) -> Activity {
    Activity::Terminal {
        terminal: key(name),
        generation,
    }
}

fn window(rows: Vec<ApplicationObservation>) -> ApplicationWindow {
    ApplicationWindow {
        host_epoch: HOST,
        dropped: 0,
        rows,
    }
}

/// One pass over the links, with how often a finding was verified.
fn follow(
    directory: &File,
    window: &ApplicationWindow,
    record: &IncidentRecord,
) -> TestResult<u32> {
    let mut asked = 0;
    correlate(
        &mut locked(directory)?,
        &page(vec![finding()]),
        window,
        &mut |_, _| {
            asked += 1;
            Ok(Some(record.clone()))
        },
    )?;
    Ok(asked)
}

fn allowing(capture: bool, confirm: Option<String>) -> DodCheckAction {
    DodCheckAction::Allow {
        permission: NonZeroU64::MIN,
        sources: vec![1],
        inspect_session: false,
        status: true,
        progress: false,
        max_queries: 12,
        max_secs: 45,
        budget: 4,
        capture,
        no_escalate: false,
        expires_at: None,
        review: DodReview { confirm },
    }
}

fn confirmation(view: &Value) -> TestResult<Option<String>> {
    Ok(Some(view["confirm"].as_str().ok_or("confirm")?.to_owned()))
}

#[test]
fn a_permission_names_distinct_sources_and_bounded_limits() -> TestResult {
    let (_root, directory) = assigned(&[Duty::Diagnose])?;
    let locked = locked(&directory)?;
    let good = delegation(locked.current.current(&locked.principal)?)?;
    assert!(good.valid());
    let changes: [fn(&mut DiagnosticDelegation); 16] = [
        |row| row.operations.clear(),
        |row| row.operations = vec![CheckOperation::Status; 2],
        |row| row.target.sources.clear(),
        |row| row.target.sources = vec![1, 1],
        |row| row.target.sources = vec![0],
        |row| row.target.sources = vec![5],
        |row| row.max_queries = 0,
        |row| row.max_queries = 13,
        |row| row.max_secs = 19,
        |row| row.max_secs = 91,
        |row| row.budget = 0,
        |row| row.budget = 25,
        |row| row.since_unix = 0,
        |row| row.expires_unix = row.since_unix,
        |row| row.under = row.assignment,
        |row| row.under = NonZeroU64::MIN,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut bad = good.clone();
        change(&mut bad);
        assert!(!bad.valid(), "{index}");
    }
    let limits = good.limits();
    assert_eq!(limits.sources, [0, 2]);
    assert!(limits.session && limits.status && !limits.progress && !limits.capture);
    let with = DiagnosticDelegation {
        capture: true,
        ..good
    };
    assert!(with.limits().capture);
    Ok(())
}

#[test]
fn the_owner_confirms_exactly_the_shown_permission() -> TestResult {
    let (_root, directory) = assigned(&[Duty::Correlate])?;
    let give = |action: &DodCheckAction| -> TestResult<Value> {
        let DodCheckAction::Allow { review, .. } = action else {
            return Err("action".into());
        };
        Ok(allow(&locked(&directory)?, action, review)?)
    };
    // The duty comes first.
    assert!(give(&allowing(false, None)).is_err());
    grant(&directory, &[Duty::Diagnose])?;

    let preview = give(&allowing(false, None))?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["details"]["capture"], false);
    assert_eq!(preview["details"]["until_revoked"], true);
    assert!(read(&directory)?.delegation.is_none());
    let confirm = confirmation(&preview)?;
    // Another content needs another confirmation.
    assert!(give(&allowing(true, confirm.clone())).is_err());
    let since = now();
    assert_eq!(
        give(&allowing(false, confirm.clone()))?["state"],
        "committed"
    );
    let stored = read(&directory)?.delegation.ok_or("stored")?;
    assert!(stored.since_unix >= since && !stored.capture && stored.escalate);
    assert_eq!(stored.expires_unix, unlimited());
    // It is used up.
    assert!(give(&allowing(false, confirm)).is_err());

    let take = |confirm| -> TestResult<Value> {
        Ok(withdraw(&locked(&directory)?, &DodReview { confirm })?)
    };
    let preview = take(None)?;
    assert!(read(&directory)?.delegation.is_some());
    assert_eq!(take(confirmation(&preview)?)?["state"], "committed");
    assert!(read(&directory)?.delegation.is_none());
    assert_eq!(take(None)?["state"], "not_allowed");
    Ok(())
}

#[test]
fn every_change_of_the_assignment_ends_the_permission() -> TestResult {
    let principal = fixture::principal("assistant-a", "exec")?;
    type Change = fn(&Principal, &State) -> Result<State>;
    let changes: [Change; 4] = [
        |principal, state| state.granted(principal, &[Duty::Diagnose], unlimited(), now()),
        |principal, state| state.revoked(principal),
        |principal, state| state.unassigned(principal),
        |principal, state| {
            let old = state.current(principal)?;
            state.assigned(
                principal,
                old.source.clone(),
                old.terms.clone(),
                old.expires_unix,
            )
        },
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let (root, directory) = assigned(&[Duty::Diagnose])?;
        permit(&directory, |_| {})?;
        assert_eq!(status(&locked(&directory)?)["state"], "allowed");
        store(&directory, |state| change(&principal, state))?;
        assert_eq!(status(&locked(&directory)?)["state"], "ended", "{index}");
        let started = next(&root, &directory, &record()?);
        assert!(!matches!(started, Ok(Some(_))), "{index}");
        // Taking it back still works, without any live grant.
        let preview = withdraw(&locked(&directory)?, &DodReview { confirm: None })?;
        let confirm = confirmation(&preview)?;
        withdraw(&locked(&directory)?, &DodReview { confirm })?;
        assert!(read(&directory)?.delegation.is_none(), "{index}");
    }
    Ok(())
}

#[test]
fn each_duty_does_only_its_own_work() -> TestResult {
    let record = record()?;
    let seen = window(vec![row(
        2,
        Event::TerminalOpened,
        terminal("one", 1),
        Some(key("record")),
    )]);

    let (root, directory) = assigned(&[Duty::Correlate])?;
    permit(&directory, |_| {})?;
    assert!(next(&root, &directory, &record)?.is_none());
    assert_eq!(follow(&directory, &seen, &record)?, 1);
    assert_eq!(read(&directory)?.links.len(), 1);

    let (root, directory) = assigned(&[Duty::Diagnose])?;
    // The duty alone starts nothing without the permission of the owner.
    assert!(next(&root, &directory, &record)?.is_none());
    assert_eq!(follow(&directory, &seen, &record)?, 0);
    let file = file_name(&locked(&directory)?)?;
    assert!(!root.path().join(file).exists());
    permit(&directory, |_| {})?;
    assert!(next(&root, &directory, &record)?.is_some());
    assert!(read(&directory)?.links.is_empty());
    Ok(())
}

#[test]
fn a_damaged_file_is_never_an_empty_one() -> TestResult {
    let (root, directory) = assigned(&[Duty::Diagnose, Duty::Correlate])?;
    permit(&directory, |_| {})?;
    next(&root, &directory, &record()?)?.ok_or("order")?;
    let name = file_name(&locked(&directory)?)?;
    let good = json!(read(&directory)?);
    let changes: [fn(&mut Value); 7] = [
        |file| file["later"] = json!(1),
        |file| file["version"] = json!(2),
        |file| file["checks"] = vec![file["checks"][0].clone(); 2].into(),
        |file| file["seen"] = vec![file["seen"][0].clone(); 2].into(),
        |file| file["checks"][0]["target"]["sources"] = json!([0]),
        |file| file["starts"] = json!(vec![1; 25]),
        |file| file["delegation"]["max_secs"] = json!(91),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut bad = good.clone();
        change(&mut bad);
        files::save(&directory, &name, &bad)?;
        assert!(read(&directory).is_err(), "{index}");
        let locked = locked(&directory)?;
        assert_eq!(status(&locked), unknown());
        let mut view = json!({});
        attach(&mut view, &locked, Some(&record()?));
        for part in ["links", "checks", "check_proposals"] {
            assert_eq!(view[part], unknown(), "{part}");
        }
    }
    // The entries of another device count as none.
    let mut other = good.clone();
    other["owner"] = json!(key("other"));
    files::save(&directory, &name, &other)?;
    let empty = read(&directory)?;
    assert!(empty.delegation.is_none() && empty.checks.is_empty());
    assert_eq!(json!(empty.revision), good["revision"]);
    Ok(())
}

#[test]
fn one_revision_of_an_incident_gets_one_check() -> TestResult {
    let (root, directory) = assigned(&[Duty::Diagnose])?;
    permit(&directory, |_| {})?;
    let first = next(&root, &directory, &revised(1)?)?.ok_or("first")?;
    // Stored before anything could be sent.
    let entry = read(&directory)?.checks.remove(0);
    assert!(entry.id == first.id && entry.state == CheckState::Reserved);
    assert_eq!(entry.view(entry.until_unix - 1)["state"], "running");
    assert_eq!(entry.view(entry.until_unix)["state"], "outcome_unknown");
    // The result only counts its sources, so the entry names them.
    assert_eq!(entry.view(now())["permission_sources"], json!([1, 3]));
    assert_eq!(entry.view(now())["permission_revision"], 5);
    // Without an end it is not repeated either.
    assert!(next(&root, &directory, &revised(1)?)?.is_none());
    settle(&locked(&directory)?, &first, &checked(json!({"a":1})))?;
    let entry = read(&directory)?.checks.remove(0);
    assert!(entry.state == CheckState::Complete && entry.result == Some(json!({"a":1})));
    assert!(next(&root, &directory, &revised(1)?)?.is_none());
    // Only a later finding of the incident allows another one.
    assert!(next(&root, &directory, &revised(2)?)?.is_some());
    // An end is stored once.
    settle(&locked(&directory)?, &first, &Err(Refused::Unknown))?;
    assert!(read(&directory)?.checks[0].state == CheckState::Complete);
    Ok(())
}

#[test]
fn an_earlier_finding_and_a_limit_of_the_assignment_start_nothing() -> TestResult {
    let (root, directory) = assigned(&[Duty::Diagnose])?;
    permit(&directory, |row| row.since_unix = 51)?;
    assert!(next(&root, &directory, &record()?)?.is_none());
    permit(&directory, |row| row.since_unix = 50)?;
    assert!(next(&root, &directory, &record()?)?.is_some());
    // The least time between two runs is kept without a proposal.
    let page = page_of(&revised(2)?);
    let mut again = locked(&directory)?;
    let order = reserve(&mut again, &page, &mut |_, _| Ok(revised(2).ok()))?;
    assert!(order.is_none());
    assert!(read(&directory)?.proposals.is_empty());
    Ok(())
}

#[test]
fn an_old_finding_entered_again_starts_nothing() -> TestResult {
    let (root, directory) = assigned(&[Duty::Diagnose])?;
    permit(&directory, |_| {})?;
    let first = revised(2)?;
    assert!(next(&root, &directory, &first)?.is_some());

    // The page still shows a finding which the full incident had dropped. The
    // look at it enters it again and moves the revision.
    let old = |severity: &str| FindingRow {
        severity: severity.into(),
        sequence: Some(6),
        record_digest: Some(key("dropped").to_string()),
        ..finding()
    };
    let mut full = first.clone();
    full.facts.finding = 3;
    full.omitted_occurrences = 1;
    let mut shown = page_of(&first);
    shown.findings.insert(0, old("high"));
    let (order, asked, charged) = pass(&root, &directory, &shown, &full)?;
    assert!(order.is_none() && asked == 1 && !charged);
    let ledger = read(&directory)?;
    assert_eq!((ledger.checks.len(), ledger.starts.len()), (1, 1));
    assert!(ledger.settled(&full) && ledger.proposals.is_empty());
    // It is not even looked at again, whatever the revision does.
    full.facts.finding = 9;
    let (order, asked, _) = pass(&root, &directory, &shown, &full)?;
    assert!(order.is_none() && asked == 0);

    // A later finding still gets its one check, also behind an old one.
    let mut later = revised(3)?;
    later.facts.finding = 10;
    later.omitted_occurrences = 2;
    let mut shown = page_of(&later);
    shown.findings.insert(
        0,
        FindingRow {
            record_digest: Some(key("dropped too").to_string()),
            ..old("critical")
        },
    );
    let (order, asked, charged) = pass(&root, &directory, &shown, &later)?;
    assert!(order.is_some() && asked == 2 && charged);
    assert_eq!(read(&directory)?.checks.len(), 2);
    let (order, asked, _) = pass(&root, &directory, &shown, &later)?;
    assert!(order.is_none() && asked == 0);

    // What left the page needs no note any more.
    let mut ledger = read(&directory)?;
    ledger.cover(&page_of(&record()?), &[]);
    assert!(ledger.seen == [key("record")]);
    Ok(())
}

#[test]
fn an_unknown_sensor_takes_no_place_of_a_covered_one() -> TestResult {
    let (root, directory) = assigned_from(&["flows"], &[Duty::Diagnose])?;
    permit(&directory, |_| {})?;
    let record = record()?;
    let (order, asked, _) = pass(&root, &directory, &page_of(&record), &record)?;
    assert!(order.is_none() && asked == 0);
    let mut shown = page_of(&record);
    shown.findings[0].sensor = Some("flows".into());
    let (order, asked, _) = pass(&root, &directory, &shown, &record)?;
    assert!(order.is_some() && asked == 1);
    Ok(())
}

#[test]
fn a_dropped_mark_takes_its_findings_with_it() -> TestResult {
    let mut ledger = Ledger::empty(key("owner"));
    let mut record = record()?;
    for index in 0..=MAX_DONE as i64 {
        record.id = key(&index.to_string());
        ledger.mark(&record, 100 + index);
    }
    assert_eq!(ledger.done.len(), MAX_DONE);
    record.id = key("0");
    assert!(!ledger.settled(&record));
    // Its newest finding was observed at 100.
    assert_eq!(ledger.floor_unix, 101);
    record.id = key("1");
    assert!(ledger.settled(&record));
    record.facts.finding = 2;
    assert!(!ledger.settled(&record));
    Ok(())
}

#[test]
fn a_running_check_keeps_its_place() -> TestResult {
    let mut ledger = Ledger::empty(key("owner"));
    for index in 0..MAX_CHECKS as i64 {
        ledger.checks.push(CheckEntry {
            id: key(&index.to_string()),
            incident: key("incident"),
            finding: 1,
            target: CheckTarget {
                permission: NonZeroU64::MIN,
                sources: vec![1],
            },
            started_unix: 100 + index,
            until_unix: 200 + index,
            state: CheckState::Reserved,
            observed_unix: None,
            result: None,
            omitted: false,
        });
    }
    assert!(!ledger.make_room(199));
    assert_eq!(ledger.checks.len(), MAX_CHECKS);
    ledger.checks[3].state = CheckState::Complete;
    assert!(ledger.make_room(199));
    assert!(ledger.checks.iter().all(|row| row.id != key("3")));
    Ok(())
}

#[test]
fn large_results_give_way_and_are_named() -> TestResult {
    let (root, directory) = assigned(&[Duty::Diagnose])?;
    permit(&directory, |_| {})?;
    let order = next(&root, &directory, &record()?)?.ok_or("order")?;
    let large = json!({"text":"x".repeat(MAX_RESULT_BYTES)});
    settle(&locked(&directory)?, &order, &checked(large))?;
    let entry = read(&directory)?.checks.remove(0);
    assert!(entry.state == CheckState::Complete && entry.result.is_none());
    assert_eq!(entry.view(now())["result_not_kept"], true);

    let mut ledger = Ledger::empty(key("owner"));
    for index in 0..40 {
        ledger.checks.push(CheckEntry {
            id: key(&index.to_string()),
            started_unix: 100 + index,
            result: Some(json!("x".repeat(MAX_RESULT_BYTES - 2))),
            omitted: false,
            ..entry.clone()
        });
    }
    ledger.fit()?;
    assert!(serde_json::to_vec(&ledger)?.len() <= MAX_LEDGER_BYTES);
    assert!(ledger.checks[0].omitted && !ledger.checks[39].omitted);
    Ok(())
}

#[test]
fn a_withdrawal_during_the_check_drops_its_result() -> TestResult {
    let ends: [fn(&File) -> TestResult; 3] = [
        |directory| change(directory, |ledger| ledger.delegation = None),
        // The same words confirmed again are another permission.
        |directory| permit(directory, |row| row.since_unix = 2),
        |directory| grant(directory, &[Duty::Orient]),
    ];
    for (index, end) in ends.into_iter().enumerate() {
        let (root, directory) = assigned(&[Duty::Diagnose])?;
        permit(&directory, |_| {})?;
        let order = next(&root, &directory, &record()?)?.ok_or("order")?;
        end(&directory)?;
        let result = checked(json!({"next_check":RECORDING}));
        settle(&locked(&directory)?, &order, &result)?;
        let ledger = read(&directory)?;
        assert!(ledger.checks[0].state == CheckState::Withdrawn, "{index}");
        assert!(ledger.checks[0].result.is_none() && ledger.proposals.is_empty());
    }
    Ok(())
}

#[test]
fn every_outcome_is_named_and_never_retried() -> TestResult {
    let recording = || checked(json!({"next_check":RECORDING}));
    for (outcome, state, reason) in [
        (
            Err(Refused::NotAllowed),
            CheckState::NotAllowed,
            Some(Beyond::PermissionChanged),
        ),
        (
            Err(Refused::Budget),
            CheckState::Budget,
            Some(Beyond::BudgetUsed),
        ),
        (Err(Refused::Busy), CheckState::Busy, None),
        (Err(Refused::Unknown), CheckState::Unknown, None),
        (
            recording(),
            CheckState::Complete,
            Some(Beyond::RecordingNeeded),
        ),
        (checked(json!({})), CheckState::Complete, None),
    ] {
        for escalate in [true, false] {
            let (root, directory) = assigned(&[Duty::Diagnose])?;
            permit(&directory, |row| row.escalate = escalate)?;
            let order = next(&root, &directory, &record()?)?.ok_or("order")?;
            settle(&locked(&directory)?, &order, &outcome)?;
            let ledger = read(&directory)?;
            assert!(ledger.checks[0].state == state);
            let reasons: Vec<_> = ledger.proposals.iter().map(|row| row.reason).collect();
            let expected: Vec<_> = reason.filter(|_| escalate).into_iter().collect();
            assert!(reasons == expected);
            assert!(next(&root, &directory, &record()?)?.is_none());
        }
    }
    Ok(())
}

#[test]
fn a_used_budget_leaves_one_proposal_and_starts_nothing() -> TestResult {
    for escalate in [true, false] {
        let (root, directory) = assigned(&[Duty::Diagnose])?;
        permit(&directory, |row| {
            row.budget = 1;
            row.escalate = escalate;
        })?;
        assert!(next(&root, &directory, &revised(1)?)?.is_some());
        for _ in 0..2 {
            assert!(next(&root, &directory, &revised(2)?)?.is_none());
        }
        let ledger = read(&directory)?;
        assert_eq!(ledger.checks.len(), 1);
        assert_eq!(ledger.proposals.len(), usize::from(escalate));
        assert!(
            ledger
                .proposals
                .iter()
                .all(|row| row.reason == Beyond::BudgetUsed && row.finding == 2)
        );
    }
    Ok(())
}

#[test]
fn a_link_needs_the_finding_or_the_same_terminal_and_start() -> TestResult {
    let (_root, directory) = assigned(&[Duty::Correlate])?;
    let record = record()?;
    let mut seen = window(vec![
        row(1, Event::TerminalExited, terminal("one", 1), None),
        row(
            2,
            Event::TerminalOpened,
            terminal("one", 1),
            Some(key("record")),
        ),
        // Another generation, another terminal and an unrelated finding, all
        // at the same time.
        row(3, Event::TerminalExited, terminal("one", 2), None),
        row(4, Event::TerminalExited, terminal("two", 1), None),
        row(
            5,
            Event::TerminalOpened,
            terminal("two", 1),
            Some(key("unknown")),
        ),
        row(6, Event::TerminalAttached, terminal("one", 1), None),
        row(7, Event::TerminalLost, terminal("one", 1), None),
    ]);
    assert_eq!(follow(&directory, &seen, &record)?, 1);
    let ledger = read(&directory)?;
    let found: Vec<_> = ledger
        .links
        .iter()
        .map(|row| (row.sequence, row.certainty == Certainty::Exact))
        .collect();
    assert_eq!(found, [(2, true), (7, false)]);
    assert!(ledger.links.iter().all(|row| row.incident == record.id));

    // The same page adds nothing and asks for no finding again.
    assert_eq!(follow(&directory, &seen, &record)?, 0);
    assert_eq!(read(&directory)?.revision, ledger.revision);

    // The opening row may have left the window, but not the gateway.
    seen.dropped = 1;
    seen.rows = vec![row(9, Event::TerminalRevoked, terminal("one", 1), None)];
    follow(&directory, &seen, &record)?;
    let last = read(&directory)?.links.pop().ok_or("last")?;
    assert!(last.sequence == 9 && last.incomplete && last.certainty == Certainty::Uncertain);
    seen.host_epoch += 1;
    seen.rows[0].sequence = 10;
    follow(&directory, &seen, &record)?;
    assert_eq!(read(&directory)?.links.len(), 3);
    Ok(())
}

#[test]
fn a_chat_is_followed_only_from_its_own_work() -> TestResult {
    let (_root, directory) = assigned(&[Duty::Correlate])?;
    let session = |name: &str| Activity::Session { session: key(name) };
    let work = Activity::Work {
        session: key("chat"),
        work: key("work"),
    };
    let seen = window(vec![
        row(1, Event::ToolAdmitted, work, Some(key("record"))),
        row(2, Event::ToolAdmitted, session("chat"), None),
        row(3, Event::ToolRefused, session("other"), None),
        row(4, Event::ToolResultWithheld, session("chat"), None),
    ]);
    follow(&directory, &seen, &record()?)?;
    let links = read(&directory)?.links;
    let found: Vec<_> = links.iter().map(|row| row.sequence).collect();
    assert_eq!(found, [1, 4]);
    let view = json!(links.iter().map(LinkEntry::view).collect::<Vec<_>>());
    assert_eq!(view[0]["kind"], "work");
    assert_eq!(view[0]["certainty"], "exact");
    assert!(view[0].get("cause").is_none());
    assert_eq!(view[1]["kind"], "session");
    assert_eq!(view[1]["certainty"], "uncertain");
    assert_eq!(view[1]["cause"], "unconfirmed");
    Ok(())
}

#[test]
fn a_full_list_keeps_the_latest_links_without_new_writes() -> TestResult {
    let (_root, directory) = assigned(&[Duty::Correlate])?;
    let record = record()?;
    let rows = (1..=MAX_LINKS as u64 + 5)
        .map(|sequence| {
            row(
                sequence,
                Event::TerminalAttached,
                terminal(&sequence.to_string(), 1),
                Some(key("record")),
            )
        })
        .collect();
    let seen = window(rows);
    assert_eq!(follow(&directory, &seen, &record)?, 1);
    let ledger = read(&directory)?;
    assert_eq!(ledger.links.len(), MAX_LINKS);
    assert_eq!(ledger.links[0].sequence, 6);
    assert_eq!(follow(&directory, &seen, &record)?, 0);
    assert_eq!(read(&directory)?.revision, ledger.revision);
    Ok(())
}

#[test]
fn an_incident_shows_only_what_a_live_duty_covers() -> TestResult {
    let (root, directory) = assigned(&[Duty::Correlate, Duty::Diagnose])?;
    permit(&directory, |_| {})?;
    let record = record()?;
    let shown = |record: Option<&IncidentRecord>| -> TestResult<Value> {
        let mut view = json!({});
        attach(&mut view, &locked(&directory)?, record);
        Ok(view)
    };
    // Nobody can tell whether there was something to observe.
    assert_eq!(shown(Some(&record))?["links"], unknown());
    assert_eq!(shown(Some(&record))?["checks"], json!([]));
    assert_eq!(shown(None)?["checks"], unknown());

    let opened = row(
        2,
        Event::TerminalOpened,
        terminal("secret-alias", 1),
        Some(key("record")),
    );
    follow(&directory, &window(vec![opened]), &record)?;
    let order = next(&root, &directory, &record)?.ok_or("order")?;
    settle(&locked(&directory)?, &order, &Err(Refused::NotAllowed))?;
    let view = shown(Some(&record))?;
    assert_eq!(view["links"][0]["event"], "terminal_opened");
    assert_eq!(view["checks"][0]["state"], "not_allowed");
    assert_eq!(view["check_proposals"][0]["reason"], "permission_changed");
    let text = format!("{view}{}", show(&locked(&directory)?));
    for hidden in [
        key("secret-alias").to_string().as_str(),
        "host_epoch",
        "sequence",
        "generation",
        "activity",
    ] {
        assert!(!text.contains(hidden), "{hidden}");
    }

    // An incident which took over this one keeps its entries.
    let mut joined = record.clone();
    joined.id = key("joined");
    assert_eq!(shown(Some(&joined))?["checks"], json!([]));
    joined.absorbed.push(record.id);
    assert_eq!(shown(Some(&joined))?["checks"], view["checks"]);

    grant(&directory, &[Duty::Diagnose])?;
    let view = shown(Some(&record))?;
    assert!(view.get("links").is_none() && view.get("checks").is_some());
    grant(&directory, &[Duty::Orient])?;
    assert_eq!(shown(Some(&record))?, json!({}));
    Ok(())
}
