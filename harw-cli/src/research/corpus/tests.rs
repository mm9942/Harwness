//! Invented records only. Never open a JobStore, chat or filesystem.
use super::*;
use super::super::evidence::{Dispatch, Origin, TurnPin};
use harw_authority::{Permission, PermissionSet};
use harw_registry_defaults::profile::RegistryProfile;
use harw_job_runtime::{Budget, Job, JobCompletion, JobKind, JobOutcome, JobScope, JobState,
    RetryPolicy, StoredJob, WorkId};
use harw_protocol::{TurnEvent, items::{ToolCallResult, ToolPlacement}};
use harw_session_store::JobLifecycleEvent;
use harw_tools::{Effect, FunctionToolSpec, ToolName, ToolSpec};
use harw_types::{ApprovalActor, TenantId, ToolCallId, TurnId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};

fn id(byte: u8) -> Ref { Ref([byte; 16]) }

fn partition() -> Partition {
    Partition { tenant: id(1), workspace: id(2), dataset: id(3), family: Family::Route,
        purpose: Purpose::Evaluation, private_lab: [4; 32] }
}

fn user() -> Subject { Subject { account: id(5), profile: id(6) } }

fn auth(scope: Partition, step: Step) -> Access {
    let rights = Rights { collect: true, review: true, evaluate: true, train: false, stage_local: true };
    Access {
        rule: TenantRule { scope, revision: 1, until: 500, rights },
        user: Consent { scope, subject: user(), revision: 2, generation: 1, until: 400, rights },
        actor: if step == Step::Review { id(9) } else { id(5) },
        visit: id(7), visit_until: 350, now: 100, approved_step: step,
    }
}

fn provenance() -> Provenance {
    Provenance { receipt: id(10), group: id(11), lang: Language::De, policy_revision: 1, consent_revision: 2,
        consent_generation: 1, job_revision: 4, lease_epoch: 2,
        turn_revision: 1, source_revision: 1, license: [12; 32], registry: [13; 32],
        model_artifacts: [14; 32], transform: [15; 32], decision: [16; 32] }
}

fn approval() -> Approval { Approval { receipt: id(17), policy_revision: 3 } }

struct Mock {
    source: Provenance,
    access: Access,
    permitted: Option<Head>,
}

impl Mock {
    fn new(step: Step) -> Self {
        Self { source: provenance(), access: auth(partition(), step), permitted: None }
    }
}

impl Authority for Mock {
    fn current(&self, scope: Partition, who: Subject, source: Ref,
        reviewed: Option<Approval>, step: Step) -> Result<(Access, Provenance)>
    {
        require(scope == partition() && who == user() && source == self.source.receipt
            && reviewed == if step == Step::Review { None } else { Some(approval()) })?;
        Ok((self.access, self.source))
    }

    fn verify_review(&self, scope: Partition, pin: Digest, actor: Ref, visit: Ref,
        a: Approval) -> Result<()>
    {
        require(scope == partition() && pin != [0; 32] && actor == id(9)
            && visit == id(7) && a == approval())
    }

    fn allow_stage(&self, scope: Partition, head: Head, operation: Ref, bytes: usize) -> Result<()> {
        require(scope == partition() && Some(head) == self.permitted && operation == id(20)
            && (1..=MAX_BYTES).contains(&bytes))
    }

    fn allow_revoke(&self, scope: Partition, who: Subject, through: u64) -> Result<()> {
        require(scope == partition() && who == user() && through == 1)
    }
}

fn fixture<T>(scope: Partition, f: impl FnOnce(Evidence<'_>) -> Result<T>) -> Result<T> {
    let at = Timestamp::UNIX_EPOCH;
    let work = WorkId::from_str("synthetic-worker");
    let authority = JobScope::new(TenantId::from_str("fixture"), WorkspaceId::from_str("demo"),
        ApprovalActor::Operator { id: "fixture".into() });
    let mut job = Job::new(work.clone(), JobKind::Custom("plan-node".into()), Budget::unbounded(),
        RetryPolicy { max_attempts: 2, base_delay: SignedDuration::from_secs(1), factor: 2.0,
            max_delay: SignedDuration::from_secs(2), jitter: 0.0 }, at);
    job.state = JobState::Completed;
    let stored = StoredJob {
        job, scope: authority.clone(), submitted_at: at, not_before: at, lease: None,
        lease_epoch: 2, revision: 4, cancellation: None, trace: None,
        input: serde_json::json!("SYNTHETIC_INPUT"),
        completion: Some(JobCompletion { completed_at: at,
            outcome: JobOutcome::Succeeded { result: serde_json::json!("SYNTHETIC_OUTPUT") } }),
    };
    let notice = JobLifecycleEvent { work_id: work.clone(), state: JobState::Completed, revision: 4 };
    let turn = TurnId::try_from_str("turn-2").map_err(|_| Stop::Invalid)?;
    let call = ToolCallId::try_from_str("call-2").map_err(|_| Stop::Invalid)?;
    let request = TurnEvent::ToolCallRequested { turn_id: turn.clone(), call_id: call.clone(),
        tool_name: "fs.search".into(), arguments: serde_json::json!({"query":"SYNTHETIC_QUERY"}) };
    let result = TurnEvent::ToolCallCompleted { turn_id: turn.clone(), call_id: call.clone(),
        result: ToolCallResult::success(serde_json::json!("SYNTHETIC_RESULT")),
        duration_ms: 10, placement: Some(ToolPlacement::Sandbox) };
    let terminal = TurnEvent::TurnCompleted { turn_id: turn.clone(), usage: None };
    let spec = ToolSpec::Function(FunctionToolSpec { name: ToolName::new("fs.search"),
        description: String::new(), parameters: Default::default(), strict: true });
    let pin = TurnPin { scope, subject: user(), visit: id(7), work: &work, job_scope: &authority,
        turn: &turn, call: &call, origin: Origin::OwnedBenchmark, source: provenance(),
        task: Goal::FindEvidence };
    let granted = PermissionSet::from_policy([Permission::ReadWorkspace]);
    let dispatch = Dispatch { work: &work, turn: &turn, call: &call, epoch: 2,
        decision: [16; 32], registry: [13; 32], spec: &spec, effect: Effect::Observe,
        profile: RegistryProfile::ReadOnlyExplore, granted: &granted,
        placement: &ToolPlacement::Sandbox, shown: Some(3) };
    f(Evidence { pin, dispatch, notice: &notice, stored: &stored, request: &request,
        result: &result, terminal: &terminal })
}

fn pending() -> Result<Corpus> {
    let scope = partition();
    fixture(scope, |facts| {
        let mut c = Corpus::new(scope);
        let preview = c.preview(&auth(scope, Step::Preview), &facts, Choice::Status {})?;
        assert!(preview.language() == Language::De);
        assert!(matches!(preview.label(), Label::RouteCorrection { .. }));
        c.capture(preview, &auth(scope, Step::Capture), &facts, Choice::Status {}, id(18))?;
        Ok(c)
    })
}

fn reviewed() -> Result<Corpus> {
    let mut c = pending()?;
    let owner = Mock::new(Step::Review);
    let view = c.inspect(&owner, id(18))?;
    c.decide(&owner, view, Some(approval()))?;
    Ok(c)
}

fn frozen() -> Result<(Corpus, Head, Mock)> {
    let mut c = reviewed()?;
    let head = c.freeze(&Mock::new(Step::Freeze), c.version(), None, vec![id(18)])?;
    let mut owner = Mock::new(Step::Stage);
    owner.permitted = Some(head);
    Ok((c, head, owner))
}

#[test]
fn unknown_or_text_fields_fail_closed() {
    for s in [r#"{"choice":"rank","position":2,"note":"example"}"#,
        r#"{"choice":"search","body":"example"}"#, r#"{"choice":"train"}"#] {
        assert!(serde_json::from_str::<Choice>(s).is_err());
    }
}

#[test]
fn default_off_and_both_grants_required() -> Result<()> {
    let scope = partition();
    fixture(scope, |facts| {
        let c = Corpus::default();
        let mut a = auth(scope, Step::Preview);
        assert!(c.preview(&a, &facts, Choice::Status {}).is_err());
        let c = Corpus::new(scope);
        a.rule.rights.collect = false;
        assert!(c.preview(&a, &facts, Choice::Status {}).is_err());
        a.rule.rights.collect = true;
        a.user.rights.collect = false;
        assert!(c.preview(&a, &facts, Choice::Status {}).is_err());
        a.user.rights.collect = true;
        a.user.scope.tenant = id(88);
        assert!(c.preview(&a, &facts, Choice::Status {}).is_err());
        assert_eq!(c.version(), 0);
        Ok(())
    })
}

#[test]
fn evaluation_cannot_be_upgraded_to_training() {
    let scope = Partition { purpose: Purpose::Training, ..partition() };
    let mut a = auth(scope, Step::Preview);
    assert!(a.check(scope, user(), Step::Preview).is_err());
    a.rule.rights.train = true;
    assert!(a.check(scope, user(), Step::Preview).is_err());
    a.user.rights.train = true;
    assert!(a.check(scope, user(), Step::Preview).is_ok());
}

#[test]
fn excluded_origins_never_reach_preview() -> Result<()> {
    fixture(partition(), |mut e| {
        for origin in [Origin::Memory, Origin::Book, Origin::Translation, Origin::Voice,
            Origin::Secret, Origin::Unknown] {
            e.pin.origin = origin;
            assert!(Corpus::new(partition()).preview(&auth(partition(), Step::Preview),
                &e, Choice::Status {}).is_err());
        }
        Ok(())
    })
}

#[test]
fn stale_job_and_wrong_effect_or_call_are_denied() -> Result<()> {
    fixture(partition(), |mut e| {
        let a = auth(partition(), Step::Preview);
        let denied = |facts: &Evidence<'_>| facts.project(partition(), &a, Choice::Status {}).is_err();
        e.dispatch.epoch += 1;
        assert!(denied(&e));
        e.dispatch.epoch -= 1;
        e.dispatch.effect = Effect::Execute;
        assert!(denied(&e));
        e.dispatch.effect = Effect::Observe;
        e.pin.source.job_revision += 1;
        assert!(denied(&e));
        e.pin.source.job_revision -= 1;
        let other = ToolCallId::try_from_str("call-3").map_err(|_| Stop::Invalid)?;
        let altered = Evidence { dispatch: Dispatch { call: &other, ..e.dispatch }, ..e };
        assert!(denied(&altered));
        Ok(())
    })
}

#[test]
fn abort_or_unplaced_success_does_not_count() -> Result<()> {
    fixture(partition(), |e| {
        let a = auth(partition(), Step::Preview);
        let failed = TurnEvent::TurnAborted { turn_id: e.pin.turn.clone() };
        let success = e.terminal;
        let bad = Evidence { terminal: &failed, ..e };
        assert!(bad.project(partition(), &a, Choice::Status {}).is_err());
        let result = TurnEvent::ToolCallCompleted { turn_id: bad.pin.turn.clone(),
            call_id: bad.pin.call.clone(), result: ToolCallResult::success(serde_json::Value::Null),
            duration_ms: 1, placement: None };
        let unknown = Evidence { result: &result, terminal: success, ..bad };
        assert!(unknown.project(partition(), &a, Choice::Status {}).is_err());
        Ok(())
    })
}

#[test]
fn projection_checks_displayed_rank_and_task() -> Result<()> {
    let scope = Partition { family: Family::Retrieval, ..partition() };
    fixture(scope, |mut e| {
        let a = auth(scope, Step::Preview);
        for position in [0, 4] {
            assert!(e.project(scope, &a, Choice::Rank { position }).is_err());
        }
        assert!(e.project(scope, &a, Choice::Rank { position: 2 }).is_ok());
        assert!(e.project(scope, &a, Choice::NoneRelevant {}).is_ok());
        e.pin.task = Goal::CheckProgress;
        assert!(e.project(scope, &a, Choice::NoneRelevant {}).is_err());
        Ok(())
    })
}

#[test]
fn changed_choice_reconnect_expiry_and_duplicate_are_rejected() -> Result<()> {
    let s = partition();
    fixture(s, |e| {
        let mut c = Corpus::new(s);
        let p = c.preview(&auth(s, Step::Preview), &e, Choice::Status {})?;
        let mut a = auth(s, Step::Capture);
        assert!(c.capture(p, &a, &e, Choice::Abstain {}, id(18)).is_err());
        a.visit = id(77);
        assert!(c.capture(p, &a, &e, Choice::Status {}, id(18)).is_err());
        a.visit = id(7);
        a.now = 220;
        assert!(c.capture(p, &a, &e, Choice::Status {}, id(18)).is_err());
        a.now = 101;
        c.capture(p, &a, &e, Choice::Status {}, id(18))?;
        let again = c.preview(&auth(s, Step::Preview), &e, Choice::Status {})?;
        assert_eq!(c.capture(again, &a, &e, Choice::Status {}, id(19)), Err(Stop::Duplicate));
        Ok(())
    })
}

#[test]
fn reject_erases_pending_and_self_review_is_impossible() -> Result<()> {
    let mut c = pending()?;
    let mut owner = Mock::new(Step::Review);
    owner.access.actor = user().account;
    assert!(c.inspect(&owner, id(18)).is_err());
    owner.access.actor = id(9);
    let view = c.inspect(&owner, id(18))?;
    assert!(c.freeze(&Mock::new(Step::Freeze), c.version(), None, vec![id(18)]).is_err());
    c.decide(&owner, view, None)?;
    assert!(c.rows.is_empty() && c.owners.is_empty());
    assert!(c.decide(&owner, view, Some(approval())).is_err());
    Ok(())
}

#[test]
fn manifest_is_versioned_and_source_bound() -> Result<()> {
    let (mut c, head, owner) = frozen()?;
    let mut gate = Mock::new(Step::Freeze);
    assert!(c.freeze(&gate, 0, Some(head), vec![id(18)]).is_err());
    assert!(c.freeze(&gate, c.version(), None, vec![id(18)]).is_err());
    assert!(c.freeze(&gate, c.version(), Some(head), vec![id(18), id(18)]).is_err());
    gate.source.license = [88; 32];
    assert!(c.freeze(&gate, c.version(), Some(head), vec![id(18)]).is_err());
    gate.source = provenance();
    let next = c.freeze(&gate, c.version(), c.head(), vec![id(18)])?;
    assert_eq!(next.revision, 2);
    assert_ne!(next.digest, head.digest);
    assert!(c.stage(&owner, c.version(), head, id(20)).is_err());
    Ok(())
}

#[test]
fn stable_group_split_and_eval_separation() -> Result<()> {
    for n in 1..=100 {
        let group = id(n);
        let first = split(group, Purpose::Training)?;
        assert!(first == split(group, Purpose::Training)? && first != Split::Evaluation);
        assert!(split(group, Purpose::Evaluation)? == Split::Evaluation);
    }
    Ok(())
}

#[test]
fn local_staging_emits_exact_closed_schema_and_rechecks_rights() -> Result<()> {
    let (mut c, head, mut owner) = frozen()?;
    owner.access.rule.rights.stage_local = false;
    assert!(c.stage(&owner, c.version(), head, id(20)).is_err());
    owner.access.rule.rights.stage_local = true;
    assert!(c.stage(&owner, c.version(), head, id(21)).is_err());
    let payload = c.stage(&owner, c.version(), head, id(20))?;
    let bytes = c.local_jsonl(&owner, id(20))?;
    assert_eq!(*blake3::hash(bytes).as_bytes(), payload);
    assert_eq!(bytes, concat!(
        r#"{"schema":"harw.research.label.v1","split":"evaluation","lang":"de","label":{"kind":"route_correction","#,
        r#""task":"find_evidence","observed":"search","preferred":"status"}}"#, "\n"
    ).as_bytes());
    assert_eq!(c.stage(&owner, c.version(), head, id(20)), Err(Stop::Duplicate));
    owner.access.user.revision += 1;
    assert!(c.local_jsonl(&owner, id(20)).is_err());
    Ok(())
}

#[test]
fn withdrawal_invalidates_existing_and_future_access() -> Result<()> {
    let (mut c, head, owner) = frozen()?;
    c.stage(&owner, c.version(), head, id(20))?;
    c.revoke(&owner, user(), 1)?;
    assert!(c.staged.is_empty() && c.rows.is_empty() && c.owners.is_empty());
    assert!(c.pending_erasure.contains(&head.digest));
    assert!(c.local_jsonl(&owner, id(20)).is_err());
    assert!(c.stage(&owner, c.version(), head, id(20)).is_err());
    fixture(partition(), |e| {
        let mut a = auth(partition(), Step::Preview);
        assert!(c.preview(&a, &e, Choice::Status {}).is_err());
        a.user.generation = 2;
        assert!(c.preview(&a, &e, Choice::Status {}).is_err());
        Ok(())
    })
}

#[test]
fn confirmed_owned_decision_requires_matching_source_receipt() -> Result<()> {
    fixture(partition(), |mut e| {
        let c = Corpus::new(partition());
        e.pin.origin = Origin::OwnedDecision;
        let mut a = auth(partition(), Step::Preview);
        assert!(c.preview(&a, &e, Choice::Status {}).is_ok());
        a.user.revision += 1;
        assert!(c.preview(&a, &e, Choice::Status {}).is_err());
        Ok(())
    })
}

#[test]
fn terminal_record_must_succeed_without_a_lease() -> Result<()> {
    fixture(partition(), |e| {
        let mut inconsistent = e.stored.clone();
        let mut other = inconsistent.clone();
        other.job.kind = JobKind::Worker;
        inconsistent.completion = None;
        let bad = Evidence { stored: &inconsistent, ..e };
        let a = auth(partition(), Step::Preview);
        assert!(bad.project(partition(), &a, Choice::Status {}).is_err());
        let bad_kind = Evidence { stored: &other, ..bad };
        assert!(bad_kind.project(partition(), &a, Choice::Status {}).is_err());
        Ok(())
    })
}

#[test]
fn no_permission_means_no_projection_in_any_language() -> Result<()> {
    fixture(partition(), |mut e| {
        let a = auth(partition(), Step::Preview);
        let empty = PermissionSet::from_policy([]);
        for lang in [Language::De, Language::En, Language::Es] {
            e.pin.source.lang = lang;
            let preview = Corpus::new(partition()).preview(&a, &e, Choice::Status {})?;
            assert!(preview.language() == lang);
        }
        let denied = Evidence { dispatch: Dispatch { granted: &empty, ..e.dispatch }, ..e };
        assert!(denied.project(partition(), &a, Choice::Status {}).is_err());
        Ok(())
    })
}
