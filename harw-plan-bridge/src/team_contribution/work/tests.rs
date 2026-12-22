//! Model work against the real job store, with restarts between the steps.
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use harw_plan::{PlanId, RevisionId, TaskId};
use harw_protocol::uia::{
    AssistantCheckOutcome, AssistantContributionCheck, AssistantInstanceId, AssistantInstanceKey,
    AssistantInstanceRef, AssistantScope, CoordinatorRef,
};
use harw_session_store::JobListQuery;
use harw_types::{ApprovalActor, Clock, NodeId, TenantId};

use super::{
    super::{
        ApprovedArtifactReader, Ledger, TeamHandle, TeamPeer, check_grant, ledger_selector,
        reserved,
    },
    *,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Authority {
    issuer: TeamPeer,
    recipient: TeamPeer,
    /// Refuses new work, as a paused assistant does.
    paused: AtomicBool,
}

impl Clock for Authority {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

impl TeamAuthority for Authority {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if grant.issuer != self.issuer || grant.recipient != self.recipient {
            return Err(TeamError::Denied);
        }
        operation(self)
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.paused.load(Ordering::Relaxed) {
            return Err(TeamError::Denied);
        }
        self.with_running_peer(request, operation)
    }

    fn with_running_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if request.issuer != self.issuer || request.recipient != self.recipient {
            return Err(TeamError::Denied);
        }
        operation(self)
    }
}

struct NoReader;

impl ApprovedArtifactReader for NoReader {
    fn verify(&self, _: &ApprovedArtifact) -> TeamResult<ArtifactRead> {
        Err(TeamError::Evidence)
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    authority: Authority,
    grant: PeerReadGrant,
    request: ContributionRequest,
}

fn artifact(content: &[u8]) -> TestResult<ApprovedArtifact> {
    Ok(ApprovedArtifact {
        digest: ContentDigest::of(content),
        max_bytes: NonZeroU32::new(8).ok_or("test limit")?,
    })
}

impl Fixture {
    /// A stored review grant for two artifacts, 100 tokens and 60 seconds.
    fn new() -> TestResult<Self> {
        let scope = AssistantScope {
            issuer: NodeId::try_from_str("owner-authority")?,
            issuer_key_fingerprint: [1; 32],
            tenant: TenantId::from_str("tenant"),
            user_id: "operator".into(),
        };
        let peer = |name: &str| -> TestResult<TeamPeer> {
            Ok(TeamPeer {
                instance: AssistantInstanceRef {
                    key: AssistantInstanceKey {
                        scope: scope.clone(),
                        instance_id: AssistantInstanceId::try_from(name.to_owned())?,
                    },
                    coordinator: CoordinatorRef {
                        node: NodeId::try_from_str("coordinator")?,
                        key_fingerprint: [2; 32],
                        epoch: NonZeroU64::MIN,
                    },
                },
                config_revision: NonZeroU64::MIN,
            })
        };
        let grant = PeerReadGrant {
            team_id: "review".into(),
            project: "release-project".into(),
            plan_id: PlanId::parse("release")?,
            plan_revision: RevisionId::new(4),
            step: TaskId::new("review-release"),
            contribution_revision: NonZeroU64::MIN,
            occurrence: NonZeroU64::MIN,
            issuer: peer("first-assistant")?,
            recipient: peer("second-assistant")?,
            artifact: artifact(b"one")?,
            revision: NonZeroU64::MIN,
            expires_at: Timestamp::now().checked_add(SignedDuration::from_secs(600))?,
            team_bytes: NonZeroU64::new(100).ok_or("test budget")?,
            revoked: false,
            work: Some(WorkTerms {
                kind: AssistantContributionKind::Review,
                artifacts: vec![artifact(b"two")?],
                max_tokens: NonZeroU64::new(100).ok_or("test tokens")?,
                wall_secs: NonZeroU32::new(60).ok_or("test wall")?,
            }),
        };
        let fixture = Self {
            directory: tempfile::tempdir()?,
            authority: Authority {
                issuer: grant.issuer.clone(),
                recipient: grant.recipient.clone(),
                paused: AtomicBool::new(false),
            },
            request: request(&grant)?,
            grant,
        };
        fs::create_dir(fixture.root())?;
        fixture.approve()?;
        Ok(fixture)
    }

    fn approve(&self) -> TeamResult<()> {
        self.open()?
            .replace_grant(&self.authority, None, &self.grant)
    }

    fn root(&self) -> PathBuf {
        self.directory.path().join("evidence")
    }

    fn open(&self) -> TeamResult<TeamContributionStore> {
        TeamContributionStore::open(&self.directory.path().join("ledger"))
    }

    fn spec(&mut self) -> TestResult<&mut ContributionSpec> {
        Ok(self.request.work.as_deref_mut().ok_or("work")?)
    }

    fn submit(&self) -> TeamResult<ContributionReceipt> {
        self.open()?
            .submit_work(&self.authority, &self.root(), &self.request, None)
    }

    fn begin(&self) -> TeamResult<Option<StartedWork>> {
        self.open()?.begin_work(&self.authority, &self.request, || {
            Ok(ContentDigest::of(b"destination"))
        })
    }

    fn started(&self) -> TestResult<StartedWork> {
        self.submit()?;
        Ok(self.begin()?.ok_or("not started")?)
    }

    fn finish(
        &self,
        started: &StartedWork,
        result: Option<ContributionResult>,
        tokens: Option<u64>,
    ) -> TeamResult<ContributionReceipt> {
        self.open()?.finish_work(
            &self.authority,
            &self.request,
            started,
            WorkReport {
                result,
                tokens,
                wall_secs: 5,
            },
        )
    }

    fn cancel(&self) -> TeamResult<ContributionReceipt> {
        self.open()?.cancel_admitted(
            &self.authority,
            &self.grant,
            &self.request,
            ApprovalActor::Operator {
                id: "owner-device".into(),
            },
        )
    }

    fn rows(&self, now: Timestamp) -> TestResult<Vec<TeamContributionRow>> {
        let mut views = self
            .open()?
            .ledgers(&self.grant.issuer.instance.key.scope, now)?;
        assert_eq!(views.len(), 1);
        Ok(views.remove(0).contributions)
    }

    fn row(&self) -> TestResult<TeamContributionRow> {
        Ok(self.rows(Timestamp::now())?.pop().ok_or("missing row")?)
    }

    fn ledger(&self) -> TestResult<Ledger> {
        let selector = ledger_selector(&self.grant.issuer.instance.key.scope, &self.grant.team_id)?;
        Ok(self
            .open()?
            .read_ledger(&selector)?
            .ok_or("missing ledger")?)
    }

    fn revoke(&self) -> TestResult {
        let store = self.open()?;
        let owner = &self.grant.issuer.instance.key.scope;
        let id = store.ledgers(owner, Timestamp::now())?[0].grants[0].id;
        store.revoke_grant(
            &TeamHandle {
                owner,
                team_id: &self.grant.team_id,
                id,
                expected: self.grant.revision,
            },
            &|| true,
        )?;
        Ok(())
    }

    /// The same work again, as the next approved occurrence.
    fn next(&mut self, dependencies: Vec<WorkId>) -> TestResult {
        self.grant.occurrence = self.grant.occurrence.saturating_add(1);
        self.request = request(&self.grant)?;
        self.spec()?.dependencies = dependencies;
        self.approve()?;
        Ok(())
    }
}

fn request(grant: &PeerReadGrant) -> TestResult<ContributionRequest> {
    let terms = grant.work.as_ref().ok_or("terms")?;
    Ok(ContributionRequest::for_grant(
        grant,
        Some(Box::new(ContributionSpec {
            request_id: "request-1".into(),
            kind: terms.kind,
            return_schema: ReturnSchema::FindingsV1,
            brief: "Compare both release notes.".into(),
            criteria: vec!["Dates agree".into(), "Names agree".into()],
            dependencies: Vec::new(),
            artifacts: terms.artifacts.clone(),
            max_tokens: terms.max_tokens,
            wall_secs: terms.wall_secs,
            deadline: grant.expires_at,
        })),
    ))
}

fn check(criterion: &str) -> AssistantContributionCheck {
    AssistantContributionCheck {
        criterion: criterion.into(),
        outcome: AssistantCheckOutcome::Met,
        note: None,
    }
}

fn result() -> ContributionResult {
    ContributionResult {
        findings: vec!["Both name the same date.".into()],
        limitations: Vec::new(),
        open_questions: Vec::new(),
        checks: vec![check("Names agree"), check("Dates agree")],
    }
}

#[test]
fn records_without_work_keep_their_bytes_and_intent() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.grant.work = None;
    fixture.request.work = None;
    let grant = serde_json::to_string(&fixture.grant)?;
    let request = serde_json::to_string(&fixture.request)?;
    assert!(grant.ends_with(r#""revoked":false}"#));
    assert!(request.ends_with(r#""max_bytes":8}}"#));
    assert!(serde_json::from_str::<PeerReadGrant>(&grant)? == fixture.grant);
    assert!(serde_json::from_str::<ContributionRequest>(&request)? == fixture.request);

    let intent = intent_commitment(&fixture.request)?;
    let expected = format!(r#"["harw.team.verify-artifact/v1",{request}]"#);
    assert!(intent == ContentDigest::of(expected.as_bytes()));
    let stored = format!(
        r#"{{"version":1,"team_id":"review","owner":{},"project":"release-project","plan_id":"release","plan_revision":4,"team_bytes":100,"grants":[{grant}],"entries":[{{"request":{request},"intent":{},"reserved_bytes":8,"status":{{"state":"admitted"}}}}]}}"#,
        serde_json::to_string(&fixture.grant.issuer.instance.key.scope)?,
        serde_json::to_string(&intent)?,
    );
    let ledger: Ledger = serde_json::from_str(&stored)?;
    assert_eq!(serde_json::to_string(&ledger)?, stored);
    assert_eq!(reserved(&ledger.entries)?, 8);
    Ok(())
}

#[test]
fn model_work_is_one_ready_job_and_replays() -> TestResult {
    let mut fixture = Fixture::new()?;
    let first = fixture.submit()?;
    assert!(first.status == ContributionStatus::Admitted);
    assert_eq!(first.reserved_bytes, 16);
    let again = fixture.submit()?;
    assert_eq!(serde_json::to_value(&again)?, serde_json::to_value(&first)?);

    let store = fixture.open()?;
    let jobs = store.jobs().list(&JobListQuery::default())?.jobs;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job.state, JobState::Ready);
    assert_eq!(jobs[0].job.budget.max_tokens, Some(100));
    assert_eq!(jobs[0].job.budget.max_tool_calls, Some(0));
    assert_eq!(jobs[0].job.retry.max_attempts, 1);
    assert_eq!(store.work_job(&fixture.request)?, Some(jobs[0].clone()));
    let task = serde_json::to_string(&jobs[0].input)?;
    assert!(!task.contains("release notes") && !task.contains("assistant"));

    let row = fixture.row()?;
    assert!(row.id == contribution_handle(&fixture.grant)?);
    assert_eq!((row.tokens, row.wall_secs), (Some(0), Some(0)));
    assert_eq!(row.reserved_use(), (100, 60));

    fixture.spec()?.brief = "Something else.".into();
    assert!(matches!(fixture.submit(), Err(TeamError::Conflict)));
    Ok(())
}

#[test]
fn older_entry_points_and_wider_requests_are_refused() -> TestResult {
    let mut fixture = Fixture::new()?;
    let store = fixture.open()?;
    let root = fixture.root();
    assert!(matches!(
        store.execute(&fixture.authority, &NoReader, &fixture.request),
        Err(TeamError::Denied)
    ));
    assert!(matches!(
        store.submit(&fixture.authority, &root, &fixture.request),
        Err(TeamError::Denied)
    ));
    assert!(matches!(
        store.run_admitted(&fixture.authority, &NoReader, &fixture.request),
        Err(TeamError::Denied)
    ));

    let approved = fixture.request.clone();
    let changes: [fn(&mut ContributionRequest); 5] = [
        |request| request.work = None,
        |request| {
            if let Some(spec) = &mut request.work {
                spec.kind = AssistantContributionKind::Analysis;
            }
        },
        |request| {
            if let Some(spec) = &mut request.work {
                spec.max_tokens = spec.max_tokens.saturating_add(1);
            }
        },
        |request| {
            if let Some(spec) = &mut request.work {
                spec.artifacts.clear();
            }
        },
        |request| {
            if let Some(spec) = &mut request.work {
                spec.brief = " ".into();
            }
        },
    ];
    for change in changes {
        fixture.request = approved.clone();
        change(&mut fixture.request);
        assert!(matches!(fixture.submit(), Err(TeamError::Denied)));
    }
    assert!(fixture.rows(Timestamp::now())?.is_empty());

    let mut grant = fixture.grant.clone();
    grant.team_bytes = NonZeroU64::new(15).ok_or("small team")?;
    assert!(check_grant(&grant).is_err());
    grant = fixture.grant.clone();
    if let Some(terms) = &mut grant.work {
        terms.artifacts = vec![grant.artifact];
    }
    assert!(check_grant(&grant).is_err());
    Ok(())
}

#[test]
fn a_finished_result_is_listed_with_its_measured_use() -> TestResult {
    let fixture = Fixture::new()?;
    let started = fixture.started()?;
    let running = fixture.row()?;
    assert!(running.running && running.receipt.status == ContributionStatus::Pending);
    assert_eq!((running.tokens, running.wall_secs), (None, None));
    // A pause stops new work, not the attempt that is already running.
    fixture.authority.paused.store(true, Ordering::Relaxed);
    assert!(fixture.open()?.renew_work(&started)?);
    fixture
        .open()?
        .with_running_work(&fixture.authority, &fixture.request, &started, || Ok(()))?;
    let receipt = fixture.finish(&started, Some(result()), Some(40))?;
    assert!(matches!(
        receipt.status,
        ContributionStatus::Verified { .. }
    ));
    fixture.authority.paused.store(false, Ordering::Relaxed);

    let row = fixture.row()?;
    assert!(row.output.as_deref() == Some(&result()));
    assert_eq!((row.tokens, row.wall_secs), (Some(40), Some(5)));
    assert_eq!(row.reserved_use(), (40, 5));
    // The recipient has received both artifacts.
    assert_eq!(reserved(&fixture.ledger()?.entries)?, 16);
    assert!(fixture.begin()?.is_none());
    assert!(fixture.finish(&started, Some(result()), Some(1)).is_err());
    assert!(matches!(fixture.cancel(), Err(TeamError::AlreadyStarted)));
    Ok(())
}

#[test]
fn unknown_use_is_charged_but_not_reported_as_zero() -> TestResult {
    let mut fixture = Fixture::new()?;
    let started = fixture.started()?;
    fixture.finish(&started, Some(result()), None)?;
    let row = fixture.row()?;
    assert!(row.output.is_some());
    assert_eq!(row.tokens, None);
    assert_eq!(row.reserved_use(), (100, 5));
    let job = fixture
        .open()?
        .work_job(&fixture.request)?
        .ok_or("missing job")?;
    assert_eq!(job.job.usage.tokens, 100);

    // Measured zero, unknown and measured excess, all without a result.
    for (tokens, used) in [(Some(0), 0), (None, 100), (Some(140), 140)] {
        fixture.next(Vec::new())?;
        let started = fixture.started()?;
        let answer = (tokens == Some(140)).then(result);
        let receipt = fixture.finish(&started, answer, tokens)?;
        assert!(receipt.status == ContributionStatus::Failed);
        let job = fixture
            .open()?
            .work_job(&fixture.request)?
            .ok_or("missing job")?;
        assert_eq!(job.job.usage.tokens, used);
        assert_eq!(fixture.row()?.tokens, tokens);
    }
    Ok(())
}

#[test]
fn an_interrupted_attempt_is_never_started_again() -> TestResult {
    let fixture = Fixture::new()?;
    drop(fixture.started()?);
    let later = Timestamp::now().checked_add(SignedDuration::from_secs(WORK_LEASE_SECS + 1))?;
    let row = fixture.rows(later)?.pop().ok_or("missing row")?;
    assert!(row.receipt.status == ContributionStatus::Pending && !row.running);
    assert!(fixture.begin()?.is_none());
    assert!(fixture.submit()?.status == ContributionStatus::Pending);
    assert_eq!(reserved(&fixture.ledger()?.entries)?, 16);

    // A failure before the boundary leaves the work admitted.
    let mut other = Fixture::new()?;
    other.submit()?;
    let refused = other
        .open()?
        .begin_work(&other.authority, &other.request, || Err(TeamError::Denied));
    assert!(matches!(refused, Err(TeamError::Denied)));
    assert!(other.row()?.receipt.status == ContributionStatus::Admitted);
    // The deadline is part of the stored request and is past now.
    other.next(Vec::new())?;
    other.spec()?.deadline = Timestamp::now();
    assert!(matches!(other.submit(), Err(TeamError::Denied)));
    Ok(())
}

#[test]
fn cancellation_wins_before_and_during_the_call() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.submit()?;
    let unstarted = ContributionStatus::Cancelled { started: false };
    assert!(fixture.cancel()?.status == unstarted);
    assert!(fixture.begin()?.is_none());
    assert_eq!(fixture.row()?.reserved_use(), (0, 0));

    fixture.next(Vec::new())?;
    let started = fixture.started()?;
    assert!(fixture.cancel()?.status == ContributionStatus::Cancelled { started: true });
    let store = fixture.open()?;
    assert!(store.renew_work(&started).is_err());
    assert!(
        store
            .with_running_work(&fixture.authority, &fixture.request, &started, || Ok(()))
            .is_err()
    );
    assert!(fixture.finish(&started, Some(result()), Some(1)).is_err());
    assert!(store.fail_work(&started, Some(1), 1).is_err());
    let row = fixture.row()?;
    assert_eq!((row.tokens, row.wall_secs), (None, None));
    assert_eq!(row.reserved_use(), (100, 60));
    Ok(())
}

#[test]
fn a_revoked_grant_withholds_the_result_but_allows_a_proven_failure() -> TestResult {
    let fixture = Fixture::new()?;
    let started = fixture.started()?;
    fixture.revoke()?;
    assert!(matches!(
        fixture.finish(&started, Some(result()), Some(30)),
        Err(TeamError::Denied)
    ));
    fixture.open()?.fail_work(&started, Some(30), 5)?;
    let row = fixture.row()?;
    assert!(row.receipt.status == ContributionStatus::Failed);
    assert!(row.output.is_none());
    assert_eq!((row.tokens, row.wall_secs), (Some(30), Some(5)));
    Ok(())
}

#[test]
fn a_dependency_must_be_done_first() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.submit()?;
    let first = fixture.request.clone();
    let work = fixture
        .open()?
        .work_id(&first)?
        .ok_or("missing dependency")?;
    fixture.next(vec![WorkId::from_str("work-unknown")])?;
    assert!(matches!(fixture.submit(), Err(TeamError::Denied)));
    fixture.spec()?.dependencies = vec![work];
    fixture.submit()?;
    assert!(fixture.begin()?.is_none());
    assert!(fixture.row()?.open_dependencies);

    let second = std::mem::replace(&mut fixture.request, first);
    let started = fixture.begin()?.ok_or("first work")?;
    fixture.finish(&started, Some(result()), Some(1))?;
    fixture.request = second;
    assert!(!fixture.row()?.open_dependencies);
    assert!(fixture.begin()?.is_some());
    Ok(())
}

#[test]
fn the_team_limit_counts_open_and_unknown_work() -> TestResult {
    let mut fixture = Fixture::new()?;
    let limit = |max_tokens, wall_secs, deadline| TeamLimit {
        max_tokens,
        wall_secs,
        deadline,
    };
    fixture.submit()?;
    let end = fixture.grant.expires_at;
    fixture.next(Vec::new())?;
    let store = fixture.open()?;
    let root = fixture.root();
    let early = end.checked_sub(SignedDuration::from_secs(1))?;
    for small in [
        limit(199, 120, end),
        limit(200, 119, end),
        limit(200, 120, early),
    ] {
        assert!(matches!(
            store.submit_work(&fixture.authority, &root, &fixture.request, Some(&small)),
            Err(TeamError::Budget)
        ));
    }
    let exact = limit(200, 120, end);
    store.submit_work(&fixture.authority, &root, &fixture.request, Some(&exact))?;
    // A replay is not measured again.
    store.submit_work(&fixture.authority, &root, &fixture.request, Some(&exact))?;
    assert_eq!(fixture.rows(Timestamp::now())?.len(), 2);
    Ok(())
}

#[test]
fn only_a_complete_and_clean_result_is_accepted() -> TestResult {
    let mut fixture = Fixture::new()?;
    let spec = fixture.spec()?.clone();
    assert!(check_result(&spec, &result()));
    let changes: [fn(&mut ContributionResult); 9] = [
        |result| result.findings.clear(),
        |result| {
            result.checks.pop();
        },
        |result| result.checks.push(check("Prices agree")),
        |result| result.checks[1] = check("Names agree"),
        |result| result.findings = vec!["x".repeat(1025)],
        |result| result.findings = vec!["x".into(); 17],
        |result| result.limitations = vec!["\u{202e}hidden".into()],
        |result| result.open_questions = vec!["bell\u{7}".into()],
        |result| result.checks[0].note = Some(" ".into()),
    ];
    for change in changes {
        let mut changed = result();
        change(&mut changed);
        assert!(!check_result(&spec, &changed));
    }

    let started = fixture.started()?;
    let mut partial = result();
    partial.checks.pop();
    let receipt = fixture.finish(&started, Some(partial), Some(10))?;
    assert!(receipt.status == ContributionStatus::Failed);

    // The largest accepted result still fits the stored bound.
    let full = ContributionResult {
        findings: vec!["\"".repeat(1024); 16],
        limitations: vec!["\"".repeat(512); 8],
        open_questions: vec!["\"".repeat(512); 8],
        checks: (0..8)
            .map(|index| AssistantContributionCheck {
                note: Some("\"".repeat(256)),
                ..check(&format!("{index}{}", "\"".repeat(255)))
            })
            .collect(),
    };
    assert!(result_evidence(&full).is_ok());
    Ok(())
}
