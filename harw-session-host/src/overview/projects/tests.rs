use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use harw_protocol::channel::{JobAction, JobControl, JobEvents};
use serde_json::json;

use super::super::*;
use super::{split, wire_id};
use crate::overview::tests::fixture_job;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Ledgers whose state a test can switch.
#[derive(Default)]
struct Parts {
    ledgers: Mutex<Vec<(LedgerId, ProjectLedger)>>,
    /// Lock every project right after the next listing.
    lock_after_list: AtomicBool,
    lists: AtomicUsize,
    opens: AtomicUsize,
}

impl Parts {
    fn set(&self, id: &LedgerId, ledger: ProjectLedger) {
        let mut ledgers = self.ledgers.lock().unwrap_or_else(PoisonError::into_inner);
        ledgers.retain(|(known, _)| known != id);
        ledgers.push((id.clone(), ledger));
    }

    fn calls(&self) -> (usize, usize) {
        (
            self.lists.load(Ordering::SeqCst),
            self.opens.load(Ordering::SeqCst),
        )
    }
}

impl ProjectJobLedgers for Parts {
    fn list(&self) -> ProjectLedgerList {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let mut ledgers = self.ledgers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut listed = ProjectLedgerList::default();
        for (id, ledger) in ledgers.iter() {
            match ledger {
                ProjectLedger::Open(store) => listed.open.push((id.clone(), Arc::clone(store))),
                ProjectLedger::Unread => listed.unread = true,
                ProjectLedger::Empty | ProjectLedger::Unknown => {}
            }
        }
        if self.lock_after_list.load(Ordering::SeqCst) {
            for (_, ledger) in ledgers.iter_mut() {
                *ledger = ProjectLedger::Unread;
            }
        }
        listed
    }

    fn open(&self, id: &LedgerId) -> ProjectLedger {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let ledgers = self.ledgers.lock().unwrap_or_else(PoisonError::into_inner);
        ledgers
            .iter()
            .find(|(known, _)| known == id)
            .map_or(ProjectLedger::Unknown, |(_, ledger)| ledger.clone())
    }
}

struct Part {
    id: LedgerId,
    store: Arc<JobStore>,
}

/// The profile and two projects. Each of their ledgers holds a job `same`.
struct Fixture {
    root: tempfile::TempDir,
    tenant: TenantId,
    profile: Arc<JobStore>,
    garden: Part,
    orchard: Part,
    source: Arc<Parts>,
    overview: Overview,
}

fn fixture() -> TestResult<Fixture> {
    let root = tempfile::tempdir()?;
    let tenant = TenantId::from_str("fixture");
    let source = Arc::new(Parts::default());
    let part = |name: &str| {
        let part = Part {
            id: LedgerId::of_part(name),
            store: Arc::new(JobStore::new(&root.path().join(name))),
        };
        source.set(&part.id, ProjectLedger::Open(Arc::clone(&part.store)));
        part
    };
    let (garden, orchard) = (part("garden"), part("orchard"));
    let profile = Arc::new(JobStore::new(root.path()));
    for store in [&profile, &garden.store, &orchard.store] {
        store.admit(&fixture_job(
            &tenant,
            "same",
            JobKind::Worker,
            json!({"task": "review"}),
        )?)?;
    }
    let overview = Overview::new(Some(Arc::clone(&profile)), None)
        .with_project_jobs(Arc::clone(&source) as Arc<dyn ProjectJobLedgers>);
    Ok(Fixture {
        root,
        tenant,
        profile,
        garden,
        orchard,
        source,
        overview,
    })
}

impl Fixture {
    fn owner(&self) -> JobsView<'_> {
        self.overview.jobs_view(JobLedgers::WithProjects)
    }

    fn table(&self) -> Result<JobsSeen<JobTable>, HostError> {
        self.owner()
            .job_table(Some(&self.tenant), &JobsListParams::default(), audience())
    }

    /// The jobs `same` of the profile, the garden and the orchard.
    fn records(&self) -> TestResult<[StoredJob; 3]> {
        let id = WorkId::from_str("same");
        Ok([
            self.profile.get(&id)?,
            self.garden.store.get(&id)?,
            self.orchard.store.get(&id)?,
        ])
    }
}

impl Part {
    fn job(&self, id: &str) -> String {
        wire_id(Some(&self.id), &WorkId::from_str(id)).to_string()
    }

    fn cursor(&self, table: &JobTable) -> TestResult<JobCursor> {
        let id = self.job("same");
        let cursor = table
            .cursors
            .iter()
            .find(|cursor| cursor.work_id.as_str() == id);
        Ok(cursor.cloned().ok_or("the project job is not listed")?)
    }
}

fn audience() -> ContentDigest {
    ContentDigest::of(b"phone")
}

fn actor() -> ApprovalActor {
    ApprovalActor::Operator { id: "owner".into() }
}

fn control(expected: JobCursor, action: JobAction) -> JobControl {
    JobControl {
        expected,
        action,
        client_msg_id: "decision-1".into(),
    }
}

fn events(id: &str) -> JobEvents {
    JobEvents {
        work_id: WorkId::from_str(id),
        after: None,
    }
}

/// The errors of every operation on one job.
fn errors(view: &JobsView<'_>, tenant: &TenantId, expected: &JobCursor) -> Vec<Option<HostError>> {
    let tenant = Some(tenant);
    let id = expected.work_id.as_str();
    let decide = |action| {
        view.job_control(
            tenant,
            audience(),
            &actor(),
            &control(expected.clone(), action),
        )
        .err()
    };
    vec![
        view.jobs_get(tenant, id).err(),
        view.job_events(tenant, audience(), &events(id)).err(),
        view.jobs_cancel(tenant, &actor(), id).err(),
        view.jobs_retry(tenant, &actor(), id).err(),
        decide(JobAction::Cancel),
        decide(JobAction::Retry),
    ]
}

fn all_are(errors: &[Option<HostError>], expected: &HostError) -> bool {
    errors.iter().all(|error| error.as_ref() == Some(expected))
}

fn unread() -> HostError {
    HostError::Busy(PROJECT_WORK_UNREAD.into())
}

#[test]
fn equal_ids_of_three_ledgers_stay_apart_and_a_decision_hits_only_one() -> TestResult {
    let fx = fixture()?;
    let tenant = Some(&fx.tenant);
    let seen = fx.table()?;
    let table = &seen.answer;
    assert_eq!(seen.projects_unread, Some(false));
    assert!(!table.snapshot.truncated);
    let ids: BTreeSet<&str> = table
        .snapshot
        .jobs
        .iter()
        .map(|row| row.work_id.as_str())
        .collect();
    let (garden, orchard) = (fx.garden.job("same"), fx.orchard.job("same"));
    assert_eq!(
        ids,
        BTreeSet::from(["same", garden.as_str(), orchard.as_str()])
    );
    let sources: BTreeSet<ContentDigest> =
        table.cursors.iter().map(|cursor| cursor.source).collect();
    assert_eq!((table.cursors.len(), sources.len()), (3, 3));
    for (row, cursor) in table.snapshot.jobs.iter().zip(&table.cursors) {
        assert_eq!(row.work_id, cursor.work_id.as_str());
        let detail = fx.owner().jobs_get(tenant, &row.work_id)?;
        assert_eq!(detail.job, *row);
        let seen = fx
            .owner()
            .job_events(tenant, audience(), &events(&row.work_id))?;
        assert_eq!((&seen.cursor, &seen.detail.job), (cursor, row));
    }

    let before = fx.records()?;
    let decision = control(fx.garden.cursor(table)?, JobAction::Cancel);
    let receipt = fx
        .owner()
        .job_control(tenant, audience(), &actor(), &decision)?;
    assert!(receipt.ok && receipt.text.contains(&garden));
    let after = fx.records()?;
    assert_eq!(after[1].job.state, JobState::Cancelled);
    assert_eq!((&after[0], &after[2]), (&before[0], &before[2]));

    assert!(fx.owner().jobs_cancel(tenant, &actor(), &orchard)?.ok);
    assert_eq!(fx.records()?[2].job.state, JobState::Cancelled);
    let retried = fx.owner().jobs_retry(tenant, &actor(), &orchard)?;
    assert!(retried.ok && retried.text.contains(&orchard));
    let done = fx.records()?;
    assert_eq!(done[2].job.state, JobState::Ready);
    assert_eq!((&done[0], &done[1]), (&after[0], &after[1]));
    Ok(())
}

#[test]
fn a_cursor_moved_to_another_ledger_changes_nothing() -> TestResult {
    let fx = fixture()?;
    let before = fx.records()?;
    let observed = fx.garden.cursor(&fx.table()?.answer)?;
    for id in ["same".to_owned(), fx.orchard.job("same")] {
        let moved = JobCursor {
            work_id: WorkId::from_str(id),
            ..observed.clone()
        };
        let refused = fx.owner().job_control(
            Some(&fx.tenant),
            audience(),
            &actor(),
            &control(moved.clone(), JobAction::Cancel),
        );
        assert!(matches!(refused, Err(HostError::Busy(_))));
        let follow = JobEvents {
            work_id: moved.work_id.clone(),
            after: Some(moved),
        };
        assert_eq!(
            fx.owner()
                .job_events(Some(&fx.tenant), audience(), &follow)
                .err(),
            Some(HostError::Revoked)
        );
    }
    assert_eq!(fx.records()?, before);
    Ok(())
}

#[test]
fn without_the_right_every_answer_is_that_of_a_host_without_projects() -> TestResult {
    let fx = fixture()?;
    let tenant = Some(&fx.tenant);
    let plain = Overview::new(Some(Arc::clone(&fx.profile)), None);
    let qualified = fx.garden.cursor(&fx.table()?.answer)?;
    let calls = fx.source.calls();
    let params = JobsListParams::default();
    let table = plain.job_table(tenant, &params, audience())?;
    assert_eq!(table.snapshot.jobs.len(), 1);

    // The caller has no right, or the host knows no projects.
    for view in [
        fx.overview.jobs_view(JobLedgers::Profile),
        plain.jobs_view(JobLedgers::WithProjects),
    ] {
        let seen = view.job_table(tenant, &params, audience())?;
        assert_eq!(seen.answer, table);
        assert_eq!(seen.projects_unread, None);
        let seen = view.jobs_list(tenant, &params)?;
        assert_eq!(seen.answer, plain.jobs_list(tenant, &params)?);
        assert_eq!(seen.projects_unread, None);
        assert_eq!(
            view.jobs_get(tenant, "same")?,
            plain.jobs_get(tenant, "same")?
        );
        let request = events("same");
        assert_eq!(
            view.job_events(tenant, audience(), &request)?,
            plain.job_events(tenant, audience(), &request)?
        );
        let expected = errors(
            &plain.jobs_view(JobLedgers::Profile),
            &fx.tenant,
            &qualified,
        );
        assert!(expected.iter().all(Option::is_some));
        assert_eq!(errors(&view, &fx.tenant, &qualified), expected);
    }
    assert_eq!(fx.overview.job_table(tenant, &params, audience())?, table);
    assert_eq!(fx.source.calls(), calls);

    let other = fixture()?;
    let without = Overview::new(Some(Arc::clone(&other.profile)), None);
    let decision = control(
        table.cursors.first().cloned().ok_or("no cursor")?,
        JobAction::Cancel,
    );
    let before = fx.records()?;
    assert_eq!(
        fx.overview
            .job_control(tenant, audience(), &actor(), &decision)?,
        without.job_control(tenant, audience(), &actor(), &decision)?
    );
    let after = fx.records()?;
    assert_eq!(after[0].job.state, JobState::Cancelled);
    assert_eq!(after[1..], before[1..]);
    Ok(())
}

#[test]
fn a_closed_project_shows_no_job_and_never_another_one() -> TestResult {
    let fx = fixture()?;
    let before = fx.records()?;
    let observed = fx.garden.cursor(&fx.table()?.answer)?;
    let garden = fx.garden.job("same");
    let shown = |table: &JobTable| table.snapshot.jobs.iter().any(|row| row.work_id == garden);

    fx.source.set(&fx.garden.id, ProjectLedger::Unread);
    let seen = fx.table()?;
    assert_eq!(seen.projects_unread, Some(true));
    assert_eq!(seen.answer.snapshot.jobs.len(), 2);
    assert!(!shown(&seen.answer) && !seen.answer.snapshot.truncated);
    assert!(all_are(
        &errors(&fx.owner(), &fx.tenant, &observed),
        &unread()
    ));

    // No jobs is not the same as unread.
    fx.source.set(&fx.garden.id, ProjectLedger::Empty);
    let seen = fx.table()?;
    assert_eq!(seen.projects_unread, Some(false));
    assert!(!shown(&seen.answer));
    let missing = JobCursor {
        work_id: WorkId::from_str(format!("{}:same", LedgerId::of_part("nowhere").as_str())),
        ..observed.clone()
    };
    for cursor in [&observed, &missing] {
        assert!(all_are(
            &errors(&fx.owner(), &fx.tenant, cursor),
            &HostError::NotFound
        ));
    }
    assert_eq!(fx.records()?, before);
    Ok(())
}

#[test]
fn a_project_locked_while_it_is_read_is_left_out() -> TestResult {
    let fx = fixture()?;
    fx.source.lock_after_list.store(true, Ordering::SeqCst);
    let seen = fx.table()?;
    assert_eq!(seen.projects_unread, Some(true));
    assert_eq!(seen.answer.snapshot.jobs.len(), 1);
    assert_eq!(seen.answer.snapshot.jobs[0].work_id, "same");
    Ok(())
}

#[test]
fn a_broken_ledger_does_not_fail_the_table() -> TestResult {
    let fx = fixture()?;
    let folder = fx.root.path().join("broken");
    std::fs::create_dir(&folder)?;
    std::fs::write(folder.join("jobs"), b"not a directory")?;
    let broken = Part {
        id: LedgerId::of_part("broken"),
        store: Arc::new(JobStore::new(&folder)),
    };
    fx.source
        .set(&broken.id, ProjectLedger::Open(Arc::clone(&broken.store)));
    let seen = fx.table()?;
    assert_eq!(seen.projects_unread, Some(true));
    assert_eq!(seen.answer.snapshot.jobs.len(), 3);
    assert_eq!(
        fx.owner()
            .jobs_get(Some(&fx.tenant), &broken.job("same"))
            .err(),
        Some(unread())
    );
    Ok(())
}

#[test]
fn foreign_and_personal_jobs_of_a_project_stay_invisible() -> TestResult {
    let fx = fixture()?;
    let other = TenantId::from_str("other");
    let cycle = JobKind::Custom("intent_cycle".into());
    for (tenant, id, kind, input) in [
        (&other, "foreign", JobKind::Worker, json!({})),
        (
            &fx.tenant,
            "personal",
            cycle,
            json!({"personal_execution": null}),
        ),
    ] {
        fx.garden
            .store
            .admit(&fixture_job(tenant, id, kind, input)?)?;
    }
    let seen = fx.table()?;
    assert_eq!(seen.answer.snapshot.jobs.len(), 3);
    assert_eq!(seen.projects_unread, Some(false));
    let observed = fx.garden.cursor(&seen.answer)?;
    for id in ["foreign", "personal"] {
        let hidden = JobCursor {
            work_id: WorkId::from_str(fx.garden.job(id)),
            ..observed.clone()
        };
        assert!(all_are(
            &errors(&fx.owner(), &fx.tenant, &hidden),
            &HostError::NotFound
        ));
    }
    Ok(())
}

#[test]
fn one_event_opens_one_ledger_and_lists_none() -> TestResult {
    let fx = fixture()?;
    for (id, opened) in [(fx.garden.job("same"), 1), ("same".to_owned(), 0)] {
        let (lists, opens) = fx.source.calls();
        fx.owner()
            .job_events(Some(&fx.tenant), audience(), &events(&id))?;
        assert_eq!(fx.source.calls(), (lists, opens + opened));
    }
    Ok(())
}

#[test]
fn a_listing_reads_a_bounded_number_of_records_and_ledgers() -> TestResult {
    let fx = fixture()?;
    let share = MAX_PROJECT_SCAN / MAX_PROJECT_LEDGERS;
    for number in 0..share {
        fx.garden.store.admit(&fixture_job(
            &fx.tenant,
            &format!("job-{number}"),
            JobKind::Worker,
            json!({}),
        )?)?;
    }
    // Together with the garden and the orchard one more than is read.
    for number in 1..MAX_PROJECT_LEDGERS {
        let name = format!("part-{number}");
        let store = Arc::new(JobStore::new(&fx.root.path().join(&name)));
        fx.source
            .set(&LedgerId::of_part(&name), ProjectLedger::Open(store));
    }
    let seen = fx.table()?;
    assert_eq!(seen.projects_unread, Some(true));
    assert!(seen.answer.snapshot.truncated);
    let garden = fx.garden.job("");
    let read = seen
        .answer
        .snapshot
        .jobs
        .iter()
        .filter(|row| row.work_id.starts_with(&garden))
        .count();
    assert_eq!(read, share);
    Ok(())
}

#[test]
fn a_refusal_never_names_the_directory_of_a_part() -> TestResult {
    let fx = fixture()?;
    let error = SessionStoreError::PersistTargetExists {
        path: fx.garden.store.root().display().to_string(),
    };
    let record = fx.garden.store.get(&WorkId::from_str("same"))?;
    let mut found = Found {
        ledger: Some(fx.garden.id.clone()),
        store: Arc::clone(&fx.garden.store),
        record,
    };
    assert_eq!(found.refused(&error).text, DETAILS_WITHHELD);
    let plain = SessionStoreError::InvalidJobCancellationReason;
    assert_eq!(found.refused(&plain).text, plain.to_string());
    found.ledger = None;
    assert_eq!(found.refused(&error), refused(&error.to_string()));
    Ok(())
}

#[test]
fn a_listed_id_fits_every_client_and_only_an_exact_one_names_a_ledger() -> TestResult {
    let ledger = LedgerId::of_part(&"a".repeat(64));
    let tag = ledger.as_str();
    assert_eq!(tag.len(), 32);
    assert_ne!(ledger, LedgerId::of_part(&"b".repeat(64)));
    let stored = WorkId::from_str(format!("work-driver-{}", ContentDigest::of(b"job")));
    assert_eq!(wire_id(None, &stored), stored);
    let listed = wire_id(Some(&ledger), &stored).to_string();
    // The bounds of a target id on the phone.
    assert!(listed.len() <= 128);
    assert!(
        listed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    );
    let (named, id) = split(&listed).ok_or("the listed id names no ledger")?;
    assert_eq!((&named, id), (&ledger, stored.as_str()));

    for wrong in [
        String::new(),
        "same".to_owned(),
        tag.to_owned(),
        format!("{tag}:"),
        format!("{}:same", &tag[1..]),
        format!("{tag}0:same"),
        format!("{}:same", "A".repeat(32)),
        format!("{}:same", "g".repeat(32)),
        format!("{tag}:same:more"),
        format!("{tag}:../same"),
    ] {
        assert!(split(&wrong).is_none(), "{wrong}");
    }
    Ok(())
}
