use std::{
    fs::{self, File},
    os::unix::fs::PermissionsExt as _,
};

use tempfile::TempDir;

use super::{
    plan::{
        MAX_ENTRIES, MAX_FORMER, RecoveryStep, StepEntry, StepState, blockers, recovered, reopened,
    },
    target::{Sample, protection, read_beneath},
    *,
};
use crate::{
    cli::DodAssistantAction as Action,
    personal_uia_defense::{
        state::{fixture, required},
        tests as defense, withdrawal,
    },
    personal_uia_provision::open_private,
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const BOOT: &str = "00000000-0000-4000-8000-000000000001";
const SCOPE: &str = "/sys/fs/cgroup/system.slice/app.service";

fn key(name: &str) -> ContentDigest {
    ContentDigest::of(name.as_bytes())
}

fn hex(sign: char) -> String {
    format!("sha256:{}", sign.to_string().repeat(64))
}

fn remote() -> TestResult<(TempDir, File)> {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = open_private(root.path())?;
    Ok((root, directory))
}

/// One incident of the rule `exec` with these observations of `old`.
fn record(observed: &[i64]) -> TestResult<IncidentRecord> {
    let occurrences: Vec<_> = observed
        .iter()
        .enumerate()
        .map(|(index, at)| {
            json!({
                "finding_id":"919e0f2a-e61c-4330-b937-2ff06d707dce",
                "position":{"instance":BOOT, "sequence":index + 1},
                "record_digest":key("record"), "rule":"exec", "severity":"high",
                "observed_unix":at, "target":key("old"),
            })
        })
        .collect();
    let first = observed.first().ok_or("observation")?;
    Ok(serde_json::from_value(json!({
        "version":1, "id":key("incident"), "owner":key("owner"), "node":"node", "epoch":BOOT,
        "grouping":{"state":"unknown"}, "revision":1,
        "facts":{"finding":1, "record":1, "target":1},
        "opened_unix":first, "updated_unix":first, "occurrences":occurrences,
        "evidence":[
            {"source":"preserved_snapshot", "digest":key("snapshot"), "incomplete":false},
            {"source":"finding_record", "digest":key("record"), "incomplete":false},
        ],
    }))?)
}

fn package(name: &str) -> StepKind {
    StepKind::Package {
        name: name.into(),
        version: "1.2".into(),
        digest: hex('a'),
    }
}

fn backup(taken_unix: i64) -> StepKind {
    StepKind::RestoreData {
        backup: "nightly".into(),
        scope: "/srv/app".into(),
        taken_unix,
        digest: hex('b'),
    }
}

fn start() -> StepKind {
    StepKind::FreshStart {
        target: SCOPE.into(),
    }
}

const REST: [DodRecoveryOmission; 3] = [
    DodRecoveryOmission::Configuration,
    DodRecoveryOmission::Data,
    DodRecoveryOmission::Credentials,
];

fn revise(
    old: Option<&RecoveryPlan>,
    kinds: Vec<StepKind>,
    newest: i64,
    at: i64,
) -> Result<RecoveryPlan> {
    RecoveryPlan::revise(
        old,
        key("incident"),
        kinds,
        REST.to_vec(),
        newest,
        at,
        key("member"),
    )
}

fn add(plan: &RecoveryPlan, kind: &StepKind, event: StepEvent, at: i64) -> Result<RecoveryPlan> {
    let next = plan.with(key("incident"), kind.id()?, event, at, key("member"))?;
    assert!(next.valid(key("incident")));
    Ok(next)
}

fn approved(before: Option<Baseline>) -> StepEvent {
    StepEvent::Approved { before }
}

fn reported(outcome: DodRecoveryOutcome, target: Option<ContentDigest>) -> StepEvent {
    StepEvent::Recorded {
        outcome,
        executor: DodRecoveryExecutor::Operator,
        evidence: None,
        target,
    }
}

fn state(plan: &RecoveryPlan, kind: &StepKind) -> Result<StepState> {
    Ok(plan.step(kind.id()?)?.state(plan.revision))
}

/// A package at 110 and a fresh start at 130 with the target `new`.
fn finished() -> Result<RecoveryPlan> {
    let plan = revise(None, vec![start(), package("app")], 50, 100)?;
    let plan = add(&plan, &package("app"), approved(None), 105)?;
    let done = DodRecoveryOutcome::Done;
    let plan = add(&plan, &package("app"), reported(done, None), 110)?;
    let before = Baseline::Present { target: key("old") };
    let plan = add(&plan, &start(), approved(Some(before)), 120)?;
    add(&plan, &start(), reported(done, Some(key("new"))), 130)
}

fn verified() -> Result<RecoveryPlan> {
    let mut plan = finished()?;
    plan.verification = Some(Verification {
        at: 200,
        actor: key("member"),
        revision: plan.revision,
        target: key("new"),
        snapshot_unix: 199,
    });
    assert!(plan.valid(key("incident")));
    Ok(plan)
}

fn snapshot(findings: Value) -> TestResult<Snapshot> {
    Ok(serde_json::from_value(json!({
        "as_of_unix":200, "source":"system", "installed":true, "warden":"enabled",
        "health":"readable", "health_written_unix":190, "health_stale":false,
        "sensors":[{"id":"exec", "state":"bound", "last_ok_unix":null, "readings":1,
                    "errors":0, "reason":null}],
        "expected_sensors":["exec"], "probes":null, "findings_state":"readable",
        "findings_complete":true, "findings":findings,
    }))?)
}

fn finding(severity: &str, observed_unix: i64, target: Option<ContentDigest>) -> Value {
    let cgroup = target.map(|target| json!({"kernel_id":7, "target_digest":target}));
    json!({
        "id":"919e0f2a-e61c-4330-b937-2ff06d707dce", "rule":"exec", "severity":severity,
        "observed_unix":observed_unix, "summary":"", "instance":null, "sequence":null,
        "attribution":{"uid":null, "process":null, "cgroup":cgroup},
    })
}

fn healthy(target: &str) -> Option<Reading> {
    Some(Reading::Present(Sample {
        target: key(target),
        running: Some(true),
        frozen: Some(false),
    }))
}

#[test]
fn missing_references_stay_blockers_and_are_never_invented() -> TestResult {
    use Blocker as B;
    let record = record(&[50])?;
    let all = [
        B::KnownGoodMissing,
        B::ConfigurationMissing,
        B::BackupMissing,
        B::CredentialsMissing,
        B::TargetMissing,
    ];
    assert_eq!(blockers(None, &record), all);
    for (subject, own) in REST.into_iter().zip(&all[1..4]) {
        let plan = RecoveryPlan::revise(
            None,
            record.id,
            Vec::new(),
            vec![subject],
            50,
            100,
            key("member"),
        )?;
        let rest: Vec<_> = all.iter().copied().filter(|row| row != own).collect();
        assert_eq!(blockers(Some(&plan), &record), rest);
    }
    let mut plan = revise(None, vec![package("app"), start(), backup(49)], 50, 100)?;
    // Given and not needed at the same time is no valid plan.
    assert!(!plan.valid(record.id));
    plan.not_needed
        .retain(|row| *row != DodRecoveryOmission::Data);
    assert!(plan.valid(record.id) && blockers(Some(&plan), &record).is_empty());
    for taken in [50, 51] {
        let plan = revise(None, vec![package("app"), start(), backup(taken)], 50, 100)?;
        assert_eq!(blockers(Some(&plan), &record), [B::BackupNotBeforeIncident]);
    }
    Ok(())
}

#[test]
fn references_are_exact_and_never_contradict() {
    let given = |package: &[&str]| DodRecoveryReferences {
        package: package.iter().map(|text| (*text).to_owned()).collect(),
        ..DodRecoveryReferences::default()
    };
    let digest = hex('a');
    let good = given(&["app", "1.2", &digest]);
    assert!(accepted(&good, 100).is_ok_and(|kinds| kinds.len() == 1));
    let upper = digest.to_uppercase();
    for bad in [
        given(&[]),
        given(&["app", "1.2"]),
        given(&["app", "1.2", "abcdef"]),
        given(&["app", "1.2", &upper]),
        given(&["a\"pp", "1.2", &digest]),
        given(&["app", "", &digest]),
        given(&["app", "1.2", &digest, "app", "1.2", &digest]),
        DodRecoveryReferences {
            target: Some("/system.slice/app.service".into()),
            ..good.clone()
        },
        DodRecoveryReferences {
            target: Some("/sys/fs/cgroup/../etc".into()),
            ..good.clone()
        },
        DodRecoveryReferences {
            credential: vec!["database".into()],
            not_needed: vec![DodRecoveryOmission::Credentials],
            ..good.clone()
        },
        DodRecoveryReferences {
            not_needed: vec![DodRecoveryOmission::Data; 2],
            ..good.clone()
        },
    ] {
        assert!(accepted(&bad, 100).is_err(), "{bad:?}");
    }
    let taken = |at: &str| DodRecoveryReferences {
        backup: ["nightly", "/srv", at, digest.as_str()]
            .map(str::to_owned)
            .to_vec(),
        ..DodRecoveryReferences::default()
    };
    assert!(accepted(&taken("1970-01-01T00:01:39Z"), 100).is_ok());
    for bad in ["1970-01-01T00:01:40Z", "yesterday", "1960-01-01T00:00:00Z"] {
        assert!(accepted(&taken(bad), 100).is_err(), "{bad}");
    }
}

#[test]
fn an_unclear_outcome_is_settled_and_never_approved_again() -> TestResult {
    use DodRecoveryOutcome::{Done, Failed, Running, Uncertain};
    let kind = package("app");
    let open = revise(None, vec![kind.clone()], 50, 100)?;
    assert_eq!(state(&open, &kind)?, StepState::Open);
    assert!(add(&open, &kind, reported(Done, None), 101).is_err());
    let given = add(&open, &kind, approved(None), 101)?;
    assert!(add(&given, &kind, approved(None), 102).is_err());
    // Only a fresh start has a target before and after.
    let target = Some(key("new"));
    assert!(add(&given, &kind, reported(Done, target), 102).is_err());

    for (outcome, again, next) in [
        (Running, false, &[Done, Failed, Uncertain][..]),
        (Uncertain, false, &[Done, Failed]),
        (Failed, true, &[]),
        (Done, false, &[]),
    ] {
        let plan = add(&given, &kind, reported(outcome, None), 102)?;
        assert_eq!(state(&plan, &kind)?, StepState::from(outcome));
        assert_eq!(add(&plan, &kind, approved(None), 103).is_ok(), again);
        for later in [Running, Done, Failed, Uncertain] {
            let accepted = add(&plan, &kind, reported(later, None), 103).is_ok();
            assert_eq!(accepted, next.contains(&later), "{outcome:?} {later:?}");
        }
    }

    // A forged history does not pass the same rule.
    let mut forged = given.clone();
    forged.steps[0].log.remove(0);
    forged.steps[0].log.push(StepEntry {
        event: reported(Done, None),
        at: 102,
        actor: key("member"),
        revision: 1,
    });
    assert!(!forged.valid(key("incident")));
    Ok(())
}

#[test]
fn a_new_revision_voids_approvals_and_keeps_what_is_open() -> TestResult {
    use DodRecoveryOutcome::{Done, Failed, Uncertain};
    let (app, lib) = (package("app"), package("lib"));
    let first = revise(None, vec![app.clone(), lib.clone()], 50, 100)?;
    let first = add(&first, &app, approved(None), 101)?;
    let first = add(&first, &lib, approved(None), 101)?;
    let first = add(&first, &lib, reported(Uncertain, None), 102)?;
    let next = revise(Some(&first), vec![lib.clone(), app.clone()], 50, 110)?;
    assert!(next.valid(key("incident")));
    assert_eq!((next.revision, next.previous), (2, Some(digest(&first)?)));
    assert_eq!(state(&next, &app)?, StepState::Open);
    assert_eq!(state(&next, &lib)?, StepState::Uncertain);
    assert!(add(&next, &app, reported(Done, None), 111).is_err());
    assert!(revise(Some(&first), vec![app.clone()], 50, 110).is_err());
    let settled = add(&next, &lib, reported(Failed, None), 111)?;
    assert!(revise(Some(&settled), vec![app.clone()], 50, 112).is_ok());

    // What was done before the newest finding has to be done again, and a
    // fresh start always.
    let plan = finished()?;
    let kinds = vec![app.clone(), start()];
    let kept = revise(Some(&plan), kinds.clone(), 50, 140)?;
    assert_eq!(state(&kept, &app)?, StepState::Done);
    assert_eq!(state(&kept, &start())?, StepState::Open);
    let moved = revise(Some(&plan), kinds.clone(), 110, 140)?;
    assert_eq!(state(&moved, &app)?, StepState::Open);
    let again = revise(Some(&verified()?), kinds, 50, 240)?;
    assert_eq!(state(&again, &app)?, StepState::Open);
    assert!(again.verification.is_none() && again.valid(key("incident")));
    Ok(())
}

#[test]
fn an_old_target_never_counts_as_a_fresh_start() -> TestResult {
    let record = record(&[50])?;
    let present = |name: &str| healthy(name).ok_or("reading");
    let plan = revise(None, vec![package("app"), start()], 50, 100)?;
    assert!(fresh_target(&plan, &record, Reading::Absent).is_err());
    // Named by the incident itself.
    assert!(fresh_target(&plan, &record, present("old")?).is_err());
    assert!(fresh_target(&plan, &record, present("before")?).is_ok());
    let before = Baseline::Present {
        target: key("before"),
    };
    let plan = add(&plan, &start(), approved(Some(before)), 101)?;
    assert!(fresh_target(&plan, &record, present("before")?).is_err());
    assert!(fresh_target(&plan, &record, present("new")?).is_ok());

    let next = revise(Some(&finished()?), vec![package("app"), start()], 50, 140)?;
    assert!(next.former == [key("old"), key("new")]);
    assert!(fresh_target(&next, &record, present("new")?).is_err());

    // A shortened history keeps the identities it loses.
    let mut plan = revise(None, vec![start()], 50, 100)?;
    for round in 0..MAX_ENTRIES {
        let before = Baseline::Present {
            target: key(&round.to_string()),
        };
        plan = add(&plan, &start(), approved(Some(before)), 101)?;
        plan = add(
            &plan,
            &start(),
            reported(DodRecoveryOutcome::Failed, None),
            102,
        )?;
    }
    assert_eq!(plan.steps[0].omitted as usize, MAX_ENTRIES);
    assert!((0..MAX_ENTRIES).all(|round| plan.knows(key(&round.to_string()))));
    Ok(())
}

#[test]
fn only_the_fresh_start_waits_for_everything_else() -> TestResult {
    let record = record(&[50])?;
    let app = package("app");
    let plan = revise(None, vec![app.clone(), start()], 50, 100)?;
    assert!(plan.proposed(&record) == [app.id()?]);
    let plan = add(&plan, &app, approved(None), 101)?;
    assert!(plan.proposed(&record).is_empty());
    let done = reported(DodRecoveryOutcome::Done, None);
    let plan = add(&plan, &app, done, 102)?;
    assert!(plan.proposed(&record) == [start().id()?]);
    let mut blocked = plan.clone();
    blocked.not_needed.clear();
    assert!(blocked.proposed(&record).is_empty());
    Ok(())
}

#[test]
fn only_a_confirmed_check_recovers_and_a_new_finding_reopens() -> TestResult {
    let quiet = record(&[50])?;
    assert!(!recovered(&finished()?, &quiet));
    let plan = verified()?;
    assert!(recovered(&plan, &quiet) && !reopened(&plan, &quiet));
    assert_eq!(shown(Some(&plan), 0, &quiet)["state"], json!("recovered"));

    let again = record(&[50, 130])?;
    assert!(reopened(&plan, &again) && !recovered(&plan, &again));
    let view = shown(Some(&plan), 0, &again);
    assert_eq!(
        (&view["state"], &view["recovered"]),
        (&json!("reopened"), &json!(false))
    );
    let mut on_target = record(&[50])?;
    on_target.occurrences[0].target = Some(key("new"));
    assert!(!recovered(&plan, &on_target));

    let mut other = plan.clone();
    if let Some(seen) = &mut other.verification {
        seen.target = key("old");
    }
    assert!(!other.valid(key("incident")));
    let mut early = plan;
    early.steps[1].log.pop();
    assert!(!early.valid(key("incident")));
    Ok(())
}

#[test]
fn an_unknown_or_early_reading_is_never_healthy() -> TestResult {
    let record = record(&[50])?;
    let page = snapshot(json!([]))?;
    let plan = finished()?;
    let check = |reading, at| unmet(&plan, &record, reading, &page, at).0;
    assert!(check(healthy("new"), 190).is_empty());
    assert_eq!(check(healthy("new"), 189), [Unmet::TooEarly]);
    assert_eq!(check(None, 200), [Unmet::TargetUnreadable]);
    assert_eq!(check(Some(Reading::Absent), 200), [Unmet::TargetAbsent]);
    assert_eq!(check(healthy("other"), 200), [Unmet::TargetChanged]);
    let unknown = Reading::Present(Sample {
        target: key("new"),
        running: None,
        frozen: None,
    });
    assert_eq!(
        check(Some(unknown), 200),
        [Unmet::NotRunning, Unmet::Frozen]
    );
    let open = revise(None, vec![package("app"), start()], 50, 100)?;
    let (reasons, _) = unmet(&open, &record, healthy("new"), &page, 200);
    assert_eq!(reasons, [Unmet::StepsOpen]);
    Ok(())
}

#[test]
fn protection_needs_fresh_complete_and_assignable_observations() -> TestResult {
    let target = key("new");
    let check = |page: &Snapshot| protection(page, target, 130);
    assert_eq!(check(&snapshot(json!([]))?), (Vec::new(), 0));
    for (row, expected, unassigned) in [
        (
            finding("low", 131, Some(target)),
            &[Unmet::FindingOnTarget][..],
            0,
        ),
        (finding("high", 131, Some(key("other"))), &[], 0),
        (finding("high", 131, None), &[Unmet::FindingsUnclear], 0),
        (finding("strange", 130, None), &[Unmet::FindingsUnclear], 0),
        (finding("medium", 131, None), &[], 1),
        (finding("critical", 129, None), &[], 0),
    ] {
        let (unmet, count) = check(&snapshot(json!([row]))?);
        assert_eq!((unmet.as_slice(), count), (expected, unassigned), "{row}");
    }
    for written in [None, Some(130)] {
        let mut page = snapshot(json!([]))?;
        page.health_written_unix = written;
        assert_eq!(check(&page).0, [Unmet::HealthNotNewer]);
    }
    let mut page = snapshot(json!([]))?;
    page.expected_sensors = None;
    assert_eq!(check(&page).0, [Unmet::SensorsIncomplete]);
    // A shortened page has to reach back before the start.
    for (rows, covered) in [
        (json!([]), false),
        (json!([finding("low", 130, Some(key("other")))]), false),
        (json!([finding("low", 129, Some(key("other")))]), true),
    ] {
        let mut page = snapshot(rows)?;
        page.findings_complete = false;
        assert_eq!(check(&page).0.is_empty(), covered);
    }
    Ok(())
}

#[test]
fn a_target_is_read_by_its_identity_and_exact_state() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = File::open(temp.path())?;
    let read = || read_beneath(&root, BOOT, SCOPE);
    assert_eq!(read()?, Reading::Absent);
    let slice = temp.path().join("system.slice");
    let path = slice.join("app.service");
    fs::create_dir_all(&path)?;
    let sample = || -> TestResult<Sample> {
        match read()? {
            Reading::Present(sample) => Ok(sample),
            Reading::Absent => Err("absent".into()),
        }
    };
    for (events, running, frozen) in [
        ("populated 1\nfrozen 0\n", Some(true), Some(false)),
        ("populated 0\nfrozen 1\n", Some(false), Some(true)),
        ("populated 1\npopulated 1\nfrozen yes\n", None, None),
        ("frozen 0\n", None, Some(false)),
    ] {
        fs::write(path.join("cgroup.events"), events)?;
        let seen = sample()?;
        assert_eq!((seen.running, seen.frozen), (running, frozen), "{events}");
    }
    fs::write(path.join("cgroup.events"), "frozen 0\n".repeat(600))?;
    assert_eq!(sample()?.frozen, None);
    fs::remove_file(path.join("cgroup.events"))?;
    let first = sample()?;
    assert_eq!((first.running, first.frozen), (None, None));
    assert!(read_beneath(&root, "boot", SCOPE).is_err());

    // The old directory still exists, so the new one has another inode.
    fs::rename(&path, slice.join("old.service"))?;
    fs::create_dir(&path)?;
    assert_ne!(sample()?.target, first.target);
    fs::remove_dir(&path)?;
    std::os::unix::fs::symlink("old.service", &path)?;
    assert!(read().is_err());
    fs::remove_file(&path)?;
    fs::write(&path, "")?;
    assert!(read().is_err());
    Ok(())
}

fn files(root: &TempDir) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(root.path())? {
        let name = entry?.file_name().into_string().map_err(|_| "name")?;
        if name.starts_with("dod-recovery-") {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// The stored assignment of `principal` as a command finds it.
fn locked(directory: &File) -> TestResult<Locked<'_>> {
    let principal = defense::principal()?;
    let name = principal.slot()?;
    let current = crate::personal_uia_defense::state::read(directory, &name)?;
    Ok(Locked::at(
        directory,
        principal,
        current,
        name,
        "exec".into(),
    ))
}

#[test]
fn a_preview_stores_nothing_and_a_confirmation_works_once() -> TestResult {
    let (root, directory) = remote()?;
    let principal = defense::principal()?;
    fixture::put(&directory, &principal, None, now() + 3600)?;
    let record = record(&[50])?;
    let run = |at: i64, confirm: Option<String>| -> TestResult<Value> {
        let locked = locked(&directory)?;
        let found = store::find(&locked, &record)?;
        let next = revise(found.plan.as_ref(), vec![package("app"), start()], 50, at)?;
        Ok(change(
            &locked,
            &record,
            &found,
            &next,
            "recovery_plan",
            &DodReview { confirm },
            json!({"steps":1}),
        )?)
    };
    let preview = run(100, None)?;
    assert_eq!(preview["state"], json!("preview"));
    assert!(files(&root)?.is_empty());
    let confirm = preview["confirm"].as_str().ok_or("confirm")?.to_owned();
    assert!(run(101, Some("other".into())).is_err());
    assert_eq!(
        view(&locked(&directory)?, Some(&record))["state"],
        json!("no_plan")
    );

    // A later clock does not change the confirmation.
    let saved = run(101, Some(confirm.clone()))?;
    assert_eq!(saved["state"], json!("recovery_saved"));
    assert_eq!(saved["details"]["executed"], json!(false));
    assert_eq!(saved["recovery"]["state"], json!("planned"));
    assert_eq!(saved["recovery"]["recovered"], json!(false));
    assert!(run(102, Some(confirm)).is_err());
    assert_eq!(files(&root)?.len(), 2);
    for name in files(&root)? {
        let mode = fs::metadata(root.path().join(name))?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let found = store::find(&locked(&directory)?, &record)?;
    assert!(
        found
            .plan
            .is_some_and(|plan| plan.created_at == 101 && plan.revision == 1)
    );
    Ok(())
}

#[test]
fn a_changed_or_damaged_plan_is_refused_and_never_missing() -> TestResult {
    let (root, directory) = remote()?;
    let locked = locked(&directory)?;
    let record = record(&[50])?;
    let first = revise(None, vec![package("app")], 50, 100)?;
    Writer::hold(&locked, &record, None)?.save(&first)?;
    assert!(store::find(&locked, &record)?.plan.as_ref() == Some(&first));
    assert!(Writer::hold(&locked, &record, None).is_err());
    let next = add(&first, &package("app"), approved(None), 101)?;
    let writer = Writer::hold(&locked, &record, Some(&first))?;
    assert!(Writer::hold(&locked, &record, Some(&first)).is_err());
    writer.save(&next)?;
    drop(writer);
    assert!(Writer::hold(&locked, &record, Some(&first)).is_err());

    // A joined incident keeps its plan under the new identity.
    let mut joined = record.clone();
    joined.id = key("joined");
    joined.absorbed = vec![key("incident")];
    let found = store::find(&locked, &joined)?;
    assert!(found.plan.as_ref() == Some(&next) && found.joined == 0);
    let done = reported(DodRecoveryOutcome::Done, None);
    let moved = next.with(joined.id, package("app").id()?, done, 102, key("member"))?;
    Writer::hold(&locked, &joined, Some(&next))?.save(&moved)?;
    let found = store::find(&locked, &joined)?;
    assert!(found.plan.as_ref() == Some(&moved) && found.joined == 1);

    let name = files(&root)?
        .into_iter()
        .find(|name| name.contains(&key("incident").to_string()))
        .ok_or("file")?;
    fs::write(root.path().join(name), b"{}")?;
    assert!(store::find(&locked, &record).is_err());
    let unknown = view(&locked, Some(&record));
    assert_eq!(
        (&unknown["state"], &unknown["recovered"]),
        (&json!("unknown"), &Value::Null)
    );
    assert_eq!(view(&locked, None)["state"], json!("unknown"));
    Ok(())
}

#[test]
fn a_refused_confirmation_removes_no_settled_plan() -> TestResult {
    let (root, directory) = remote()?;
    fixture::put(&directory, &defense::principal()?, None, now() + 3600)?;
    let locked = locked(&directory)?;
    let mut record = record(&[50])?;
    for index in 0..store::MAX_PLANS {
        let mut plan = verified()?;
        record.id = key(&index.to_string());
        plan.incident = record.id;
        Writer::hold(&locked, &record, None)?.save(&plan)?;
    }
    let full = files(&root)?;
    assert_eq!(full.len(), store::MAX_PLANS + 1);

    record.id = key("incident");
    let found = store::find(&locked, &record)?;
    let next = revise(None, vec![package("app")], 50, 100)?;
    let refused = change(
        &locked,
        &record,
        &found,
        &next,
        "recovery_plan",
        &DodReview {
            confirm: Some("other".into()),
        },
        json!({"steps":1}),
    );
    assert!(refused.is_err());
    assert_eq!(files(&root)?, full);
    // Only the save itself makes room, the lock file stays.
    Writer::hold(&locked, &record, None)?.save(&next)?;
    assert_eq!(files(&root)?.len(), 2);
    assert!(store::find(&locked, &record)?.plan.as_ref() == Some(&next));
    Ok(())
}

#[test]
fn a_full_plan_still_fits_into_its_file() -> TestResult {
    let long = |sign: char, length: usize| sign.to_string().repeat(length);
    let entry = StepEntry {
        event: StepEvent::Recorded {
            outcome: DodRecoveryOutcome::Uncertain,
            executor: DodRecoveryExecutor::Operator,
            evidence: Some(key("evidence")),
            target: Some(key("target")),
        },
        at: i64::MAX,
        actor: key("member"),
        revision: u64::MAX,
    };
    let kind = StepKind::RestoreData {
        backup: long('n', 128),
        scope: long('s', 200),
        taken_unix: i64::MAX,
        digest: format!("sha512:{}", long('a', 128)),
    };
    assert!(kind.valid());
    let step = RecoveryStep {
        id: kind.id()?,
        kind,
        log: vec![entry; MAX_ENTRIES],
        omitted: u32::MAX,
    };
    let mut plan = verified()?;
    plan.previous = Some(key("previous"));
    plan.revision = u64::MAX;
    plan.steps = vec![step; MAX_STEPS];
    plan.former = vec![key("former"); MAX_FORMER];
    assert!(serde_json::to_vec(&plan)?.len() < 64 << 10);
    Ok(())
}

#[test]
fn a_recovery_command_needs_the_recover_duty() -> TestResult {
    let review = DodReview { confirm: None };
    let action = Action::Recovery {
        action: DodRecoveryAction::Verify {
            incident: "X".into(),
            review,
        },
    };
    assert!(required(&action)? == Some(Duty::Recover));
    assert!(!withdrawal(&action));

    let (_root, directory) = remote()?;
    let principal = defense::principal()?;
    let record = record(&[50])?;
    let end = now() + 3600;
    let allowed = |duty: Duty, sources: &[&str], rule: &str| -> TestResult<bool> {
        let mut terms = fixture::terms(&["exec"], &[])?;
        terms.scope.sources = sources.iter().map(|row| (*row).to_owned()).collect();
        let state = fixture::assigned(&principal, Some(terms), end)?.granted(
            &principal,
            &[duty],
            end,
            now(),
        )?;
        let assignment = state.current(&principal)?.clone();
        let entitled = assignment.authorize(&principal, &action, now()).is_ok();
        let mut locked = locked(&directory)?;
        locked.rule = rule.into();
        assert!(entitled == (duty == Duty::Recover));
        Ok(entitled && permitted(&assignment, &locked, &record).is_ok())
    };
    assert!(allowed(Duty::Recover, &[], "exec")?);
    assert!(!allowed(Duty::Custody, &[], "exec")?);
    // The stored incident names no sensor and only its own rules.
    assert!(!allowed(Duty::Recover, &["journal"], "exec")?);
    assert!(!allowed(Duty::Recover, &[], "egress-flow")?);
    Ok(())
}

#[test]
fn only_preserved_evidence_of_the_incident_is_accepted() -> TestResult {
    let record = record(&[50])?;
    assert!(preserved(&record, &key("snapshot").to_string()).is_ok());
    for refused in [
        key("record").to_string(),
        key("other").to_string(),
        key("snapshot").to_string().to_uppercase(),
    ] {
        assert!(preserved(&record, &refused).is_err());
    }
    Ok(())
}
