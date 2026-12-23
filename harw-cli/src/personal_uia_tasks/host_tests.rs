//! Admits work of a real conversation message against an enrolled device, the
//! canonical transcript and the durable JobStore. No test starts a worker.

use std::{cell::RefCell, collections::HashSet};

use harw_plan::{FileGoalStore, GoalStore as _};
use harw_session_host::uia_catalog::ThreadKey;

use super::*;
use crate::{
    chat_work_driver::{MESSAGE_GOALS, message_goal_root},
    personal_uia_tasks::{
        Admission, MessageSource, Right, TaskReceipt, TaskSpec, TaskState, admit_with, receipt,
        unfinished,
    },
    personal_uia_threads::store_test_threads,
};

const REQUEST: &str = "work-1";
const WORK: &str = "Compare the two offers and write a short summary.";

fn granted(run: &mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError> {
    run()
}

fn revoked(_: &mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError> {
    Err(HostError::Revoked)
}

/// Claims success without running the callback.
fn silent(_: &mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError> {
    Ok(())
}

struct Host {
    root: tempfile::TempDir,
    owner: OwnerFixture,
    target: Arc<Target>,
    workspace: PathBuf,
    jobs: JobStore,
    message: ItemId,
    started: RefCell<Vec<WorkId>>,
}

impl Host {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let owner = owner_fixture(root.path())?;
        let config = owner.profile.join("config.toml");
        let defaults = fs::read_to_string(&config)?;
        fs::write(
            &config,
            format!("{defaults}\n[tools.plan]\nenabled = true\npersist = true\n"),
        )?;
        let epoch = NonZeroU64::new(RecordStore::new(&owner.remote.join("host")).next_epoch()?)
            .ok_or("fixture epoch")?;
        let target = open(&owner, ORIGIN)?;
        let turn = write_completed_turn(
            &owner.remote.join(STORE),
            &owner.record,
            instance(&owner.record, epoch),
            target.member(),
        )?;
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace)?;
        let workspace = workspace.canonicalize()?;
        harw_home::trust::trust_project(&owner.home, &workspace)?;
        Ok(Self {
            jobs: JobStore::new(&owner.profile),
            root,
            owner,
            target,
            workspace,
            message: turn.user_message,
            started: RefCell::default(),
        })
    }

    fn source(&self) -> MessageSource {
        MessageSource {
            message: self.message.clone(),
            digest: ContentDigest::of(OBJECTIVE.as_bytes()),
            thread: None,
        }
    }

    fn spec(&self) -> TaskSpec {
        TaskSpec {
            objective: WORK.to_owned(),
            workspace: self.workspace.clone(),
        }
    }

    fn call(
        &self,
        target: &Arc<Target>,
        source: &MessageSource,
        spec: &TaskSpec,
        id: &str,
        right: Right<'_>,
    ) -> Result<Admission, HostError> {
        admit_with(
            target,
            source,
            spec,
            id,
            right,
            &|_: &Arc<Target>, _: &Path, work: &WorkId| {
                self.started.borrow_mut().push(work.clone());
            },
        )
    }

    fn admit(&self, id: &str) -> TestResult<TaskReceipt> {
        match self.call(&self.target, &self.source(), &self.spec(), id, &granted)? {
            Admission::Receipt(receipt) => Ok(receipt),
            Admission::Conflict => Err("unexpected conflict".into()),
        }
    }

    fn job_count(&self) -> TestResult<usize> {
        Ok(self.jobs.list(&JobListQuery::default())?.jobs.len())
    }

    fn untouched(&self) -> bool {
        let instance = self.target.instance_dir();
        !self.jobs.root().join(MESSAGE_GOALS).exists()
            && !instance.join("work-requests").exists()
            && !instance.join("work-origins").exists()
    }

    /// Every record after the private goal, in the order of its write.
    fn records(&self, id: &str, work: &WorkId) -> [PathBuf; 6] {
        let instance = self.target.instance_dir();
        let request = ContentDigest::of(id.as_bytes());
        let link = ContentDigest::of(work.as_str().as_bytes());
        let job = format!("{}.json", work.as_str());
        let jobs = self.jobs.root();
        [
            instance.join(format!("work-requests/request-{request}.json")),
            instance.join(format!("work-origins/job-{link}.json")),
            jobs.join(harw_session_store::job_store::WORK_DRIVER_PERSONAL_ROUTES)
                .join(&job),
            jobs.join(harw_session_store::job_store::WORK_DRIVER_LAUNCHES)
                .join(&job),
            jobs.join("records").join(&job),
            instance.join(format!("work-requests/admitted-{request}.json")),
        ]
    }
}

fn open(owner: &OwnerFixture, device: &str) -> TestResult<Arc<Target>> {
    let device = DeviceId::try_from_str(device)?;
    Ok(Arc::new(owner.authhub.block_on(Target::open(
        &owner.home,
        &device,
        Some(INSTANCE),
    ))?))
}

#[test]
fn one_request_is_one_job_and_other_content_is_a_conflict() -> TestResult {
    let host = Host::new()?;
    assert!(receipt(&host.target, REQUEST)?.is_none());
    let first = host.admit(REQUEST)?;
    let job = host.jobs.get(&first.work)?;
    assert_eq!(first.state, TaskState::Admitted);
    assert_eq!(first.revision, Some(job.revision));
    assert!(!first.replay);
    let replay = TaskReceipt {
        replay: true,
        ..first.clone()
    };
    assert_eq!(host.admit(REQUEST)?, replay);
    assert_eq!(receipt(&host.target, REQUEST)?, Some(replay));
    assert_eq!(host.job_count()?, 1);
    // The job is still ready, so the replay tries its start again.
    assert_eq!(
        *host.started.borrow(),
        [first.work.clone(), first.work.clone()]
    );
    for path in host.records(REQUEST, &first.work) {
        assert!(path.is_file());
    }

    // The goal is private. Neither the goal space of the project nor the last
    // local work session was replaced.
    let goal_id = job.input["goal_id"].as_str().ok_or("goal of the job")?;
    let root = message_goal_root(&host.jobs, goal_id).ok_or("private goal")?;
    assert_eq!(
        FileGoalStore::open_existing(&root)?.current()?.statement,
        WORK
    );
    let project = harw_home::project::discover_project(&host.workspace, &[])?;
    let project_goals = harw_home::project::ProjectHome::at(&project).goals_dir();
    assert!(!project_goals.exists());
    let origins = host.target.instance_dir().join("work-origins");
    assert!(!origins.join("latest.json").exists());
    // Retirement lists work only while it knows every name in this directory.
    let mut names = Vec::new();
    for entry in fs::read_dir(&origins)? {
        names.push(entry?.file_name().into_string().map_err(|_| "name")?);
    }
    assert_eq!(names.len(), 2);
    for prefix in ["job-", "session-"] {
        assert!(names.iter().any(|name| name.starts_with(prefix)));
    }

    let mut source = host.source();
    source.digest = ContentDigest::of(b"another text");
    let mut objective = host.spec();
    objective.objective.push('!');
    let mut workspace = host.spec();
    workspace.workspace = host.root.path().join("elsewhere");
    let second = open(&host.owner, OTHER_DEVICE)?;
    for (target, source, spec) in [
        (&host.target, source, host.spec()),
        (&host.target, host.source(), objective),
        (&host.target, host.source(), workspace),
        (&second, host.source(), host.spec()),
    ] {
        assert!(matches!(
            host.call(target, &source, &spec, REQUEST, &granted)?,
            Admission::Conflict
        ));
    }
    assert!(receipt(&second, REQUEST)?.is_none());
    assert_eq!(host.job_count()?, 1);
    assert_eq!(host.started.borrow().len(), 2);
    Ok(())
}

#[test]
fn an_unproven_message_or_right_is_refused_before_any_write() -> TestResult {
    let host = Host::new()?;
    let refused = |source: MessageSource| {
        host.call(&host.target, &source, &host.spec(), REQUEST, &granted)
            .err()
            .ok_or("the message was accepted")
    };
    let mut digest = host.source();
    digest.digest = ContentDigest::of(b"another text");
    assert!(matches!(refused(digest)?, HostError::NotFound));
    let mut unknown = host.source();
    unknown.message =
        harw_protocol::uia::personal_author_item_id(ContentDigest::of(b"never sent"))?;
    assert!(matches!(refused(unknown)?, HostError::NotFound));
    let mut assistant = host.source();
    assistant.message = ItemId::try_from_str("fixture-final-reply")?;
    assert!(matches!(refused(assistant)?, HostError::Protocol(_)));
    let mut thread = host.source();
    thread.thread = Some("side".into());
    assert!(matches!(refused(thread)?, HostError::NotFound));

    let rights: [Right<'_>; 2] = [&revoked, &silent];
    for right in rights {
        assert!(matches!(
            host.call(&host.target, &host.source(), &host.spec(), REQUEST, right),
            Err(HostError::Revoked)
        ));
    }
    assert!(host.untouched());
    assert_eq!(host.job_count()?, 0);
    assert!(host.started.borrow().is_empty());
    Ok(())
}

#[test]
fn a_listed_and_open_conversation_starts_its_own_work() -> TestResult {
    let host = Host::new()?;
    let record = &host.owner.record;
    let threads = store_test_threads(
        &open_private(&host.target.instance_dir())?,
        &record.instance,
        &[("open", false), ("archived", true), ("empty", false)],
    )?;
    // The same message ID stands in the main conversation and in two others.
    for thread in &threads[..2] {
        let mut place = record.clone();
        place.canonical_session = ThreadKey::of(record, thread)?.session();
        let turn = write_completed_turn(
            &host.owner.remote.join(STORE),
            &place,
            instance(record, NonZeroU64::MIN),
            host.target.member(),
        )?;
        assert_eq!(turn.user_message, host.message);
    }
    let admit = |index: usize, id: &str| {
        let source = MessageSource {
            thread: Some(threads[index].as_str().to_owned()),
            ..host.source()
        };
        host.call(&host.target, &source, &host.spec(), id, &granted)
    };
    for refused in [1, 2] {
        assert!(matches!(
            admit(refused, "refused"),
            Err(HostError::NotFound)
        ));
    }
    assert!(host.untouched());

    let Admission::Receipt(named) = admit(0, REQUEST)? else {
        return Err("unexpected conflict".into());
    };
    // One request ID never stands for two conversations.
    let main = host.call(
        &host.target,
        &host.source(),
        &host.spec(),
        REQUEST,
        &granted,
    )?;
    assert!(matches!(main, Admission::Conflict));
    assert_ne!(host.admit("work-2")?.work, named.work);
    assert_eq!(host.job_count()?, 2);

    // The conversation left the list, and the earlier receipt still answers.
    let directory = open_private(&host.target.instance_dir())?;
    store_test_threads(&directory, &record.instance, &[("other", false)])?;
    let Admission::Receipt(again) = admit(0, REQUEST)? else {
        return Err("unexpected conflict".into());
    };
    assert!(again.replay && again.work == named.work);
    Ok(())
}

#[test]
fn an_old_receipt_outlives_a_pause_and_a_lost_workspace_trust() -> TestResult {
    let host = Host::new()?;
    let first = host.admit(REQUEST)?;
    let new = || {
        host.call(
            &host.target,
            &host.source(),
            &host.spec(),
            "work-2",
            &granted,
        )
    };

    pause_work(&host.target, true)?;
    assert!(matches!(new(), Err(HostError::Denied(_))));
    assert_eq!(host.admit(REQUEST)?.work, first.work);
    pause_work(&host.target, false)?;

    assert!(harw_home::trust::untrust_project(
        &host.owner.home,
        &host.workspace
    )?);
    assert!(matches!(new(), Err(HostError::Denied(_))));
    let replay = host.admit(REQUEST)?;
    assert!(replay.replay && replay.work == first.work);
    assert!(receipt(&host.target, "work-2")?.is_none());
    assert_eq!(host.job_count()?, 1);
    Ok(())
}

#[test]
fn an_interrupted_request_ends_in_the_same_single_job() -> TestResult {
    let host = Host::new()?;
    for kept in 0..=6_usize {
        let id = format!("interrupted-{kept}");
        let first = host.admit(&id)?;
        let records = host.records(&id, &first.work);
        for path in &records[kept..] {
            fs::remove_file(path)?;
        }
        let again = host.admit(&id)?;
        assert_eq!(again.work, first.work, "{kept}");
        assert_eq!(again.state, TaskState::Admitted, "{kept}");
        assert_eq!(again.replay, kept > 0, "{kept}");
        if kept > 0 {
            assert_eq!(again.recorded_at, first.recorded_at, "{kept}");
        }
        assert!(records.iter().all(|path| path.is_file()), "{kept}");
        assert_eq!(host.job_count()?, kept + 1);
    }
    Ok(())
}

#[test]
fn a_marker_without_its_job_is_never_admitted_again() -> TestResult {
    let host = Host::new()?;
    let first = host.admit(REQUEST)?;
    let [.., job, marker] = host.records(REQUEST, &first.work);
    fs::remove_file(job)?;
    assert!(marker.is_file());
    host.started.borrow_mut().clear();
    let unknown = TaskReceipt {
        state: TaskState::Unconfirmed,
        revision: None,
        replay: true,
        ..first
    };
    assert_eq!(host.admit(REQUEST)?, unknown);
    assert_eq!(receipt(&host.target, REQUEST)?, Some(unknown));
    assert_eq!(host.job_count()?, 0);
    assert!(host.started.borrow().is_empty());
    assert!(unfinished(&host.target)?.is_empty());
    Ok(())
}

#[test]
fn a_restart_finds_unfinished_work_and_completes_its_marker() -> TestResult {
    let host = Host::new()?;
    let first = host.admit(REQUEST)?;
    let second = host.admit("work-2")?;
    assert_ne!(first.work, second.work);
    let [.., marker] = host.records(REQUEST, &first.work);
    fs::remove_file(&marker)?;
    let open = unfinished(&host.target)?;
    assert_eq!(open.len(), 1);
    assert_eq!(
        open.get(&host.workspace),
        Some(&HashSet::from([first.work, second.work]))
    );
    assert!(marker.is_file());
    assert_eq!(host.job_count()?, 2);
    Ok(())
}
